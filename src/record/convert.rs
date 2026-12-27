//! Conversión BGRA -> NV12 con el procesador de video de la GPU (sin shaders ni CPU).
//! También endereza monitores verticales, estira la resolución estirada, encaja un monitor de otra forma sin deformarlo y pone
//! la cámara encima.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::rc::Rc;

use anyhow::Result;
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::camera::Layer;
use super::capture::Frame;
use crate::log::log;

/// Más que las texturas entre las que se turna la captura.
const MAX_INPUTS: usize = 8;

/// Lo que tienen en común las imágenes que convierte un `Converter`.
#[derive(PartialEq)]
struct Source {
    size: (u32, u32),
    format: DXGI_FORMAT,
    rotation: DXGI_MODE_ROTATION,
    shape: (u32, u32),
}

impl Source {
    fn of(f: &Frame) -> Self {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { f.tex.GetDesc(&mut d) };
        Self { size: (d.Width, d.Height), format: d.Format, rotation: f.rotation, shape: f.shape }
    }
}

/// Imágenes distintas que pueden esperar en la fila. Si la GPU va más atrasada (un juego al 100 %), ese cuadro repite la
/// última en vez de sumar otra. El resto del pool queda para las que el encoder sigue leyendo.
const IN_FLIGHT: usize = 3;

/// Cuadros que pueden esperar en la fila (medio segundo a 60): los que repiten una imagen no ocupan otro lugar del pool.
const MAX_QUEUE: usize = 30;

/// De qué salió una conversión: la versión de la pantalla (`Capture::version`) y, con la cámara, cuándo llegó su imagen y
/// dónde va. Si no cambió nada, convertir de nuevo daría lo mismo.
type Stamp = (u64, Option<(i64, RECT)>);

/// Una imagen convertida del pool, con lo que avisa cuándo la GPU terminó de escribirla.
struct Slot {
    tex: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    done: Done,
    /// La imagen que se convierte, hasta que la GPU termina de leerla (None: ya terminó).
    reading: Option<Rc<()>>,
}

/// Con qué se sabe que la GPU terminó una conversión.
enum Done {
    /// La señal de `Converter::fence` llegó a este número.
    Fence(u64),
    Query(ID3D11Query),
}

pub struct Converter {
    /// Cómo son las imágenes que convierte (si cambia, hace falta otro `Converter`).
    src: Source,
    en: ID3D11VideoProcessorEnumerator,
    vdev: ID3D11VideoDevice,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vctx: ID3D11VideoContext,
    vp: ID3D11VideoProcessor,
    inputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    /// Crece a medida que hace falta, hasta `pool_size`: con la placa libre alcanzan dos o tres imágenes.
    pool: Vec<Slot>,
    pool_size: usize,
    /// La última conversión: de qué salió y en qué lugar del pool quedó.
    last: Option<(Stamp, usize)>,
    /// La placa puede poner una imagen encima de otra al convertir.
    pub layers: bool,
    /// Tamaño del video (para crear el cuadro negro).
    size: (u32, u32),
    /// Cuadro negro del modo "Solo juegos": se crea la primera vez que hace falta.
    black: Option<ID3D11Texture2D>,
    /// Cuadros en orden para el encoder: (lugar del pool, o None si es el negro; tiempo).
    queue: VecDeque<(Option<usize>, i64)>,
    /// Los que ya se le pasaron al encoder y de los que todavía no salió su paquete: los puede estar leyendo.
    encoding: VecDeque<(Option<usize>, i64)>,
    /// La señal que avisa qué conversiones terminaron, y cuántas se mandaron. Sin ella (Windows 10 anterior a la 1703) va una
    /// consulta por conversión. Con la pantalla quieta NVIDIA no contesta la consulta hasta que se le manda otra cosa.
    fence: Option<(ID3D11Fence, ID3D11DeviceContext4)>,
    count: u64,
}

/// Un cuadro listo para el encoder.
pub struct Ready {
    pub tex: ID3D11Texture2D,
    pub pts: i64,
    /// Es una imagen convertida (no el cuadro negro).
    pub converted: bool,
}

impl Converter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        frame: &Frame,
        w: u32,
        h: u32,
        fps: u32,
        pool_size: usize,
    ) -> Result<Self> {
        unsafe {
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = context.cast()?;
            let src = &frame.tex;
            let mut sd = D3D11_TEXTURE2D_DESC::default();
            src.GetDesc(&mut sd);

            let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
            let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: sd.Width,
                InputHeight: sd.Height,
                OutputFrameRate: rate,
                OutputWidth: w,
                OutputHeight: h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let en = vdev.CreateVideoProcessorEnumerator(&cd)?;
            let vp = vdev.CreateVideoProcessor(&en, 0)?;
            let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
            let layers = en.GetVideoProcessorCaps(&mut caps).is_ok() && caps.MaxInputStreams >= 2;

            // Colores correctos: RGB completo -> YUV BT.709 rango limitado.
            if let Ok(v1) = vctx.cast::<ID3D11VideoContext1>() {
                v1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                v1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            }
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);

            // Monitor vertical: la imagen llega acostada (DXGI_MODE_ROTATION va de 1 a 4, la del
            // procesador de 0 a 3, en el mismo orden).
            let quarter = frame.rotation.0 - 1;
            if quarter > 0 {
                vctx.VideoProcessorSetStreamRotation(&vp, 0, true, D3D11_VIDEO_PROCESSOR_ROTATION(quarter));
            }
            // Encajar con la forma con la que se ve en el monitor: estirada si Windows la estira (resolución
            // estirada); un monitor con otra forma queda con bandas negras.
            let (sw, sh) = frame.shape;
            let scale = (w as f64 / sw as f64).min(h as f64 / sh as f64);
            let dw = (sw as f64 * scale).round() as i32 & !1;
            let dh = (sh as f64 * scale).round() as i32 & !1;
            let (x, y) = (((w as i32 - dw) / 2) & !1, ((h as i32 - dh) / 2) & !1);
            let dest = RECT { left: x, top: y, right: x + dw, bottom: y + dh };
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dest));
            let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } } };
            vctx.VideoProcessorSetOutputBackgroundColor(&vp, false, &black);

            Ok(Self {
                src: Source::of(frame),
                en,
                vdev,
                device: device.clone(),
                context: context.clone(),
                vctx,
                vp,
                inputs: Vec::new(),
                pool: Vec::new(),
                pool_size,
                last: None,
                layers,
                size: (w, h),
                black: None,
                queue: VecDeque::new(),
                encoding: VecDeque::new(),
                fence: fence(device, context),
                count: 0,
            })
        }
    }

    pub fn is_for(&self, frame: &Frame) -> bool {
        self.src == Source::of(frame)
    }

    /// La vista de `tex` para convertirla. Las imágenes se turnan entre pocas texturas: se crea una vez para cada una.
    fn input(&mut self, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        if let Some((_, v)) = self.inputs.iter().find(|(t, _)| t == tex) {
            return Ok(v.clone());
        }
        let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut v = None;
        unsafe { self.vdev.CreateVideoProcessorInputView(tex, &self.en, &d, Some(&mut v))? };
        let v = v.ok_or_else(|| anyhow::anyhow!("sin vista de la captura"))?;
        // Al reabrir la captura las texturas son otras: no se guardan las viejas.
        if self.inputs.len() >= MAX_INPUTS {
            self.inputs.clear();
        }
        self.inputs.push((tex.clone(), v.clone()));
        Ok(v)
    }

    /// Pone en la fila el cuadro negro (modo "Solo juegos" sin el juego en pantalla).
    pub fn black(&mut self, pts: i64) -> Result<()> {
        if self.queue.len() >= MAX_QUEUE {
            return Ok(());
        }
        if self.black.is_none() {
            self.black = Some(self.black_texture()?);
        }
        self.queue.push_back((None, pts));
        Ok(())
    }

    /// Cuadro negro en NV12 (Y=16, UV=128).
    fn black_texture(&self) -> Result<ID3D11Texture2D> {
        let (w, h) = self.size;
        let (bw, bh) = (w as usize, h as usize);
        let mut px = vec![16u8; bw * bh];
        px.resize(bw * bh * 3 / 2, 128);
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as *const _, SysMemPitch: w, SysMemSlicePitch: 0 };
        let bd = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut black = None;
        unsafe { self.device.CreateTexture2D(&bd, Some(&init), Some(&mut black))? };
        black.ok_or_else(|| anyhow::anyhow!("sin cuadro negro"))
    }

    /// Una imagen más para el pool.
    fn slot(&self) -> Result<Slot> {
        let (w, h) = self.size;
        let mut td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let (mut tex, mut view) = (None, None);
        unsafe {
            if self.device.CreateTexture2D(&td, None, Some(&mut tex)).is_err() {
                td.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                self.device.CreateTexture2D(&td, None, Some(&mut tex))?;
            }
            let tex = tex.ok_or_else(|| anyhow::anyhow!("sin textura NV12"))?;
            self.vdev.CreateVideoProcessorOutputView(&tex, &self.en, &ovd, Some(&mut view))?;
            let done = if self.fence.is_some() {
                Done::Fence(0)
            } else {
                let mut q = None;
                self.device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q))?;
                Done::Query(q.ok_or_else(|| anyhow::anyhow!("sin consulta"))?)
            };
            Ok(Slot { tex, view: view.ok_or_else(|| anyhow::anyhow!("sin vista NV12"))?, done, reading: None })
        }
    }

    /// Un lugar del pool que no usa nadie: ni la fila, ni el encoder, ni la última imagen (se puede volver a mandar). None si
    /// están todos ocupados.
    fn free_slot(&mut self) -> Result<Option<usize>> {
        let last = self.last.map(|(_, i)| i);
        let used = |i: usize| last == Some(i) || self.queue.iter().chain(&self.encoding).any(|&(s, _)| s == Some(i));
        if let Some(i) = (0..self.pool.len()).find(|&i| !used(i)) {
            return Ok(Some(i));
        }
        if self.pool.len() >= self.pool_size {
            return Ok(None);
        }
        let s = self.slot()?;
        self.pool.push(s);
        Ok(Some(self.pool.len() - 1))
    }

    /// Salió del encoder el paquete del cuadro `pts`: ya no lee esa imagen ni las anteriores (salen en orden).
    pub fn encoded(&mut self, pts: i64) {
        while self.encoding.front().is_some_and(|&(_, p)| p <= pts) {
            self.encoding.pop_front();
        }
    }

    /// Manda a convertir la imagen actual a una textura del pool, sin esperar a la GPU: `ready` la entrega cuando
    /// termina. Si la placa va atrasada (`IN_FLIGHT` sin terminar), ese cuadro repite la última imagen.
    /// Si no cambió nada desde la última conversión (`version`, la cámara), vuelve a mandar esa sin convertirla: el escritorio
    /// quieto o un juego a menos cuadros por segundo que el video no ocupan a la placa en cada cuadro.
    /// `over`: la cámara y en qué parte del video va.
    pub fn convert(&mut self, frame: &Frame, pts: i64, version: u64, over: Option<(&Layer, RECT)>) -> Result<()> {
        if self.queue.len() >= MAX_QUEUE {
            return Ok(());
        }
        // La imagen de la última conversión sigue intacta: no se convierte otra encima. Con la placa atrasada o el pool ocupado
        // también se manda de nuevo, y la imagen de ahora se convierte en cuanto haya lugar.
        let over = over.filter(|_| self.layers);
        let stamp = (version, over.map(|(l, place)| (l.at, place)));
        let same = self.last.is_some_and(|(s, _)| s == stamp);
        let free = if same || self.full() { None } else { self.free_slot()? };
        let Some(i) = free else {
            if let Some((_, last)) = self.last {
                self.queue.push_back((Some(last), pts));
            }
            return Ok(());
        };
        let input = self.input(&frame.tex)?;
        let camera = over.and_then(|(l, place)| self.layer(l, place));
        self.count += 1;
        let slot = &mut self.pool[i];
        unsafe {
            // La segunda va encima de la primera.
            let n = 1 + camera.is_some() as usize;
            let mut streams = [Some(input), camera].map(|view| D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            });
            let r = self.vctx.VideoProcessorBlt(&self.vp, &slot.view, 0, &streams[..n]);
            for s in &mut streams {
                ManuallyDrop::drop(&mut s.pInputSurface);
            }
            r?;
            slot.reading = Some(frame.lease.clone());
            match (&self.fence, &mut slot.done) {
                (Some((f, c)), Done::Fence(n)) => {
                    *n = self.count;
                    c.Signal(f, self.count)?;
                }
                (_, Done::Query(q)) => self.context.End(&*q),
                _ => {}
            }
            // Que la GPU la empiece ya, no cuando se pregunte si terminó.
            self.context.Flush();
        }
        self.queue.push_back((Some(i), pts));
        self.last = Some((stamp, i));
        Ok(())
    }

    /// Prepara la cámara para ponerla en `place`. Si la placa no puede, el video sigue sin ella.
    fn layer(&mut self, l: &Layer, place: RECT) -> Option<ID3D11VideoProcessorInputView> {
        let view = match self.input(&l.tex) {
            Ok(v) => v,
            Err(e) => {
                log(&format!("la placa no puede poner la cámara en el video: {e}"));
                self.layers = false;
                return None;
            }
        };
        unsafe {
            if let Ok(v1) = self.vctx.cast::<ID3D11VideoContext1>() {
                v1.VideoProcessorSetStreamColorSpace1(&self.vp, 1, l.color);
            }
            self.vctx.VideoProcessorSetStreamFrameFormat(&self.vp, 1, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            self.vctx.VideoProcessorSetStreamAutoProcessingMode(&self.vp, 1, false);
            self.vctx.VideoProcessorSetStreamSourceRect(&self.vp, 1, true, Some(&l.visible));
            self.vctx.VideoProcessorSetStreamDestRect(&self.vp, 1, true, Some(&place));
        }
        Some(view)
    }

    /// El cuadro más viejo de la fila, si ya está escrito. Nunca entrega una imagen a medio convertir: hay encoders
    /// (sospecha con AMD) que la leen sin esperar a la conversión y graban cuadros vacíos (verdes).
    pub fn ready(&mut self) -> Result<Option<Ready>> {
        let Some(&(slot, pts)) = self.queue.front() else { return Ok(None) };
        // El negro se crea antes de ponerlo en la fila.
        let Some(i) = slot else { return Ok(self.black.clone().map(|tex| Ready { tex, pts, converted: false })) };
        Ok(self.written(i)?.then(|| Ready { tex: self.pool[i].tex.clone(), pts, converted: true }))
    }

    /// La GPU ya terminó la conversión del lugar `i` del pool.
    fn written(&mut self, i: usize) -> Result<bool> {
        let s = &mut self.pool[i];
        if s.reading.is_none() {
            return Ok(true);
        }
        let done = match (&s.done, &self.fence) {
            (Done::Fence(n), Some((f, _))) => unsafe { f.GetCompletedValue() >= *n },
            (Done::Query(q), _) => {
                let mut done = BOOL(0);
                unsafe { self.context.GetData(q, Some(&mut done as *mut BOOL as *mut _), size_of::<BOOL>() as u32, 0)? };
                done.as_bool()
            }
            _ => true,
        };
        if done {
            s.reading = None;
        }
        Ok(done)
    }

    /// La última conversión sigue sin terminar.
    pub fn converting(&mut self) -> Result<bool> {
        match self.last {
            Some((_, i)) => Ok(!self.written(i)?),
            None => Ok(false),
        }
    }

    /// Cuadros en la fila (mandados a convertir y todavía sin pasar al encoder).
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Ya hay `IN_FLIGHT` imágenes en la fila (la GPU no terminó de convertirlas o el encoder no las pidió): el próximo
    /// `convert` repite la última. Los cuadros que repiten una imagen están seguidos y cuentan una vez.
    pub fn full(&self) -> bool {
        let mut images = 0;
        let mut prev = None;
        for &(slot, _) in &self.queue {
            images += (slot.is_some() && slot != prev) as usize;
            prev = slot;
        }
        images >= IN_FLIGHT
    }

    /// Saca de la fila el cuadro que entregó `ready`: ya lo tiene el encoder.
    pub fn pop(&mut self) {
        self.encoding.extend(self.queue.pop_front());
    }

    /// Brillo promedio de la imagen capturada y de la convertida, para el log: muestra en qué paso se
    /// pierde la imagen si un clip sale negro o verde (verde = NV12 en ceros, sin escribir).
    pub fn probe(&self, captured: &ID3D11Texture2D, converted: &ID3D11Texture2D) -> String {
        let src = self.read(captured, 16, |d, m| {
            if d.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                return format!("formato {:?}", d.Format);
            }
            let [b, g, r] = mean(d.Width / 16, d.Height, |x, y, c| m.at(y, x * 16 * 4 + c));
            format!("RGB medio ({r}, {g}, {b})")
        });
        let nv12 = self.read(converted, 16, |d, m| {
            let [y] = mean(d.Width / 16, d.Height, |x, y, _| m.at(y, x * 16));
            // En NV12 el plano de color (U y V intercalados) va después de las filas de Y.
            let [u, v] = mean(d.Width / 32, d.Height / 2, |x, y, c| m.at(d.Height + y, x * 32 + c));
            format!("Y {y}, U {u}, V {v}")
        });
        format!("control de imagen: captura {src}; convertida {nv12}")
    }

    /// Copia a la CPU `bands` franjas de dos filas de `tex`, repartidas de arriba a abajo, y se las pasa juntas a `f`. No la
    /// imagen entera: el controlador se queda con esa memoria (12 MB a 1080p) hasta que se cierra Clippy.
    fn read(&self, tex: &ID3D11Texture2D, bands: u32, f: impl Fn(&D3D11_TEXTURE2D_DESC, &Mapped) -> String) -> String {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            let step = (d.Height / bands) & !1;
            d.Height = bands * 2;
            let mut sd = d;
            sd.MipLevels = 1;
            sd.ArraySize = 1;
            sd.Usage = D3D11_USAGE_STAGING;
            sd.BindFlags = 0;
            sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            sd.MiscFlags = 0;
            let mut staging = None;
            if let Err(e) = self.device.CreateTexture2D(&sd, None, Some(&mut staging)) {
                return format!("no se pudo leer ({e})");
            }
            let staging = staging.unwrap();
            for i in 0..bands {
                let y = i * step;
                let band = D3D11_BOX { left: 0, top: y, front: 0, right: d.Width & !1, bottom: y + 2, back: 1 };
                self.context.CopySubresourceRegion(&staging, 0, 0, i * 2, 0, tex, 0, Some(&band));
            }
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if let Err(e) = self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m)) {
                return format!("no se pudo leer ({e})");
            }
            let s = f(&d, &Mapped { data: m.pData as *const u8, pitch: m.RowPitch as usize });
            self.context.Unmap(&staging, 0);
            s
        }
    }
}

/// None si Windows o el controlador no las tienen.
fn fence(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Option<(ID3D11Fence, ID3D11DeviceContext4)> {
    let d: ID3D11Device5 = device.cast().ok()?;
    let mut f = None;
    unsafe { d.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut f).ok()? };
    Some((f?, context.cast().ok()?))
}

struct Mapped {
    data: *const u8,
    pitch: usize,
}

impl Mapped {
    fn at(&self, row: u32, byte: u32) -> u8 {
        unsafe { *self.data.add(row as usize * self.pitch + byte as usize) }
    }
}

/// Promedio de `N` canales en una grilla de `w` x `h` puntos.
fn mean<const N: usize>(w: u32, h: u32, px: impl Fn(u32, u32, u32) -> u8) -> [u64; N] {
    let mut sum = [0u64; N];
    for y in 0..h {
        for x in 0..w {
            for (c, s) in sum.iter_mut().enumerate() {
                *s += px(x, y, c as u32) as u64;
            }
        }
    }
    sum.map(|s| s / (w as u64 * h as u64).max(1))
}
