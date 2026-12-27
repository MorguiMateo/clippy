//! La cámara, para mostrarla en una esquina del video. Se lee en un hilo propio con Media Foundation y cada imagen se sube a
//! la placa, que la achica y la pone sobre la pantalla en la misma pasada que convierte el video (convert.rs). Mientras no se
//! usa está cerrada. Se elige el formato más liviano que alcance: si la cámara lo da sin comprimir, el procesador solo lo
//! copia; si no, lo descomprime.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::{E_ACCESSDENIED, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

use super::clock::now_100ns;
use super::dma::Handover;
use super::recorder::{Event, Notify};
use crate::config;
use crate::log::log;
use crate::mf::Mf;

/// Si la grabadora no pide la cámara en este lapso (terminó, se colgó), se cierra (100 ns).
const UNUSED: i64 = 20_000_000;
/// Cada cuánto se prueba abrirla de nuevo si no anda.
const RETRY: Duration = Duration::from_secs(5);
/// Alturas entre las que se elige lo que se le pide a la cámara. Es un escalón y no el alto justo: así no se la vuelve a abrir
/// por cada cambio chico de tamaño.
const HEIGHTS: [u32; 4] = [360, 480, 720, 1080];
/// Menos cuadros por segundo que esto se ve a los saltos.
const MIN_FPS: f64 = 24.0;
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Las cámaras conectadas: (id, nombre). No las prende.
pub fn cameras() -> Vec<(String, String)> {
    let _mf = Mf::init();
    let text = |a: &IMFActivate, key: &GUID| unsafe {
        let (mut p, mut len) = (PWSTR::null(), 0);
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast()));
        s
    };
    let found = devices().unwrap_or_else(|e| {
        log(&format!("no se pudieron buscar las cámaras: {e}"));
        Vec::new()
    });
    found
        .iter()
        .filter_map(|a| {
            let id = text(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)?;
            Some((id, text(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_else(|| "Camera".into())))
        })
        .collect()
}

fn devices() -> Result<Vec<IMFActivate>> {
    unsafe {
        let a = attributes(1)?;
        a.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
        let (mut list, mut n) = (std::ptr::null_mut(), 0);
        MFEnumDeviceSources(&a, &mut list, &mut n)?;
        let found = (0..n as usize).filter_map(|i| std::ptr::read(list.add(i))).collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}

unsafe fn attributes(n: u32) -> Result<IMFAttributes> {
    let mut a = None;
    MFCreateAttributes(&mut a, n)?;
    a.ok_or_else(|| anyhow!("sin atributos"))
}

/// Cómo son las imágenes que entrega la cámara.
#[derive(Clone, Copy, PartialEq)]
struct Format {
    kind: DXGI_FORMAT,
    size: (u32, u32),
    /// Bytes de una fila, si la imagen no lo dice.
    stride: u32,
    /// La parte que se muestra: los descompresores rellenan los bordes.
    visible: RECT,
    color: DXGI_COLOR_SPACE_TYPE,
}

impl Format {
    /// Bytes de una imagen con filas de `pitch`.
    fn bytes(&self, pitch: usize) -> usize {
        let rows = self.size.1 as usize;
        pitch * if self.kind == DXGI_FORMAT_NV12 { rows + rows / 2 } else { rows }
    }
}

/// La última imagen que dio la cámara, todavía en la memoria.
struct Picture {
    buffer: IMFMediaBuffer,
    format: Format,
}

/// Lo que comparten la grabadora y el hilo de la cámara.
struct Link {
    /// Cuándo la pidió la grabadora por última vez (0: ya no la quiere).
    asked: AtomicI64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    picture: Option<Handover<Picture>>,
    /// Entrega imágenes: hay que seguir mostrando la última.
    on: bool,
    /// Por qué no anda, para la pantalla.
    error: Option<String>,
}

impl Link {
    fn wanted(&self) -> bool {
        now_100ns() - self.asked.load(Ordering::Relaxed) < UNUSED
    }
}

/// La cámara que usa la grabadora. Sigue abierta aunque se vuelva a empezar la captura.
pub struct Camera {
    /// La que está abierta: con qué id y altura se la pidió.
    open: Option<(String, u32, Arc<Link>)>,
    /// La placa no la puede poner sobre el video.
    unsupported: bool,
    /// El problema que ya se avisó.
    told: Option<String>,
    notify: Notify,
}

impl Camera {
    pub fn new(notify: Notify) -> Self {
        Self { open: None, unsupported: false, told: None, notify }
    }

    /// Una vez por vuelta. `want`: el id de la cámara (vacío: la primera) y el alto con que se va a ver; None la cierra. Deja en
    /// `layer` su última imagen, o None si no hay.
    pub fn turn(&mut self, want: Option<(&str, u32)>, device: &ID3D11Device, context: &ID3D11DeviceContext, layer: &mut Option<Layer>) {
        let Some((id, height)) = want else {
            *layer = None;
            self.close();
            return self.tell(None);
        };
        if self.unsupported {
            *layer = None;
            self.close();
            return self.tell(Some("Your graphics card can't put the camera on top of the video.".into()));
        }
        let height = HEIGHTS.into_iter().find(|&h| h >= height).unwrap_or(HEIGHTS[HEIGHTS.len() - 1]);
        // Si el hilo terminó (la grabadora tardó en volver a empezar), solo queda esta punta.
        if !self.open.as_ref().is_some_and(|(i, h, l)| (i.as_str(), *h) == (id, height) && Arc::strong_count(l) > 1) {
            self.close();
            let link = Arc::new(Link { asked: AtomicI64::new(now_100ns()), state: Mutex::default() });
            let (theirs, name) = (link.clone(), id.to_string());
            std::thread::spawn(move || run(&name, height, &theirs));
            self.open = Some((id.to_string(), height, link));
        }
        let Some((_, _, link)) = &self.open else { return };
        link.asked.store(now_100ns(), Ordering::Relaxed);
        let mut state = link.state.lock().unwrap();
        let (picture, on, error) = (state.picture.take(), state.on, state.error.clone());
        // La imagen se sube sin frenar al hilo de la cámara.
        drop(state);
        if let Some(p) = picture {
            if let Err(e) = Layer::show(layer, device, context, &p.take()) {
                log(&format!("no se pudo pasar la imagen de la cámara a la placa: {e}"));
                *layer = None;
            }
        } else if !on {
            *layer = None;
        }
        self.tell(error);
    }

    /// La placa no la puede poner sobre el video: no se la vuelve a abrir.
    pub fn unsupported(&mut self) {
        self.unsupported = true;
    }

    /// Avisa por qué no se ve la cámara, o que se ve de nuevo (None), una vez por cambio.
    fn tell(&mut self, error: Option<String>) {
        if self.told != error {
            self.told = error;
            (self.notify)(Event::Camera(self.told.clone()));
        }
    }

    fn close(&mut self) {
        if let Some((_, _, link)) = self.open.take() {
            link.asked.store(0, Ordering::Relaxed);
        }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.close();
        self.tell(None);
    }
}

/// La imagen de la cámara en la placa.
pub struct Layer {
    pub tex: ID3D11Texture2D,
    pub color: DXGI_COLOR_SPACE_TYPE,
    /// La parte de la textura que se muestra.
    pub visible: RECT,
    /// Cuándo llegó: distinto para cada imagen.
    pub at: i64,
    format: Format,
}

impl Layer {
    /// Pone `picture` en `slot`, reusando la textura si es igual a la de antes.
    fn show(slot: &mut Option<Layer>, device: &ID3D11Device, context: &ID3D11DeviceContext, picture: &Picture) -> Result<()> {
        let f = picture.format;
        let layer = match slot {
            Some(l) if l.format == f => l,
            _ => slot.insert(Layer { tex: texture(device, &f)?, color: f.color, visible: f.visible, at: 0, format: f }),
        };
        layer.at = now_100ns();
        let put = |data: *const u8, pitch: usize| unsafe {
            context.UpdateSubresource(&layer.tex, 0, None, data.cast(), pitch as u32, f.bytes(pitch) as u32);
        };
        unsafe {
            if let Ok(b) = picture.buffer.cast::<IMF2DBuffer2>() {
                let (mut data, mut pitch, mut start, mut len) = (std::ptr::null_mut(), 0, std::ptr::null_mut(), 0);
                b.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut data, &mut pitch, &mut start, &mut len)?;
                let fits = pitch > 0 && data as usize + f.bytes(pitch as usize) <= start as usize + len as usize;
                if fits {
                    put(data, pitch as usize);
                }
                b.Unlock2D()?;
                if !fits {
                    bail!("imagen con otra forma ({pitch} bytes por fila, {len} en total)");
                }
            } else {
                let (mut data, mut len) = (std::ptr::null_mut(), 0);
                picture.buffer.Lock(&mut data, None, Some(&mut len))?;
                let fits = f.bytes(f.stride as usize) <= len as usize;
                if fits {
                    put(data, f.stride as usize);
                }
                picture.buffer.Unlock()?;
                if !fits {
                    bail!("imagen incompleta ({len} bytes)");
                }
            }
        }
        Ok(())
    }

    /// La cámara y en qué parte de un video de `size` va.
    pub fn over(&self, cam: &config::Camera, size: (u32, u32)) -> (&Layer, RECT) {
        let v = self.visible;
        let (x, y, w, h) = cam.place(size, ((v.right - v.left) as u32, (v.bottom - v.top) as u32));
        (self, RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 })
    }
}

fn texture(device: &ID3D11Device, f: &Format) -> Result<ID3D11Texture2D> {
    let d = D3D11_TEXTURE2D_DESC {
        Width: f.size.0,
        Height: f.size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: f.kind,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        ..Default::default()
    };
    let mut t = None;
    unsafe { device.CreateTexture2D(&d, None, Some(&mut t))? };
    t.ok_or_else(|| anyhow!("sin textura de la cámara"))
}

/// El hilo de la cámara: la lee mientras la grabadora la pida y, si falla, prueba de nuevo.
fn run(id: &str, height: u32, link: &Link) {
    let _mf = Mf::init();
    let mut last = None;
    while link.wanted() {
        let Err(e) = read(id, height, link) else { break };
        let why = reason(&e);
        if last.as_ref() != Some(&why) {
            log(&format!("cámara: {e:?} (se reintenta cada {} s)", RETRY.as_secs()));
            last = Some(why.clone());
        }
        *link.state.lock().unwrap() = State { error: Some(why), ..Default::default() };
        let retry_at = now_100ns() + RETRY.as_nanos() as i64 / 100;
        while link.wanted() && now_100ns() < retry_at {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    log("cámara: cerrada");
}

/// Lee la cámara hasta que la grabadora no la quiera más.
fn read(id: &str, height: u32, link: &Link) -> Result<()> {
    unsafe {
        let r = reader(id)?;
        let mut format = choose(&r, height)?;
        #[cfg(feature = "devtools")]
        let begun = now_100ns();
        while link.wanted() {
            let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
            r.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
            if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0 {
                return Err(windows::core::Error::from(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED).into());
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                format = current(&r)?;
            }
            // Un archivo se lee tan rápido como se pueda: la cámara simulada va a su velocidad.
            #[cfg(feature = "devtools")]
            if test_camera().is_some() {
                std::thread::sleep(Duration::from_nanos((begun + time - now_100ns()).max(0) as u64 * 100));
            }
            let Some(sample): Option<IMFSample> = sample else { continue };
            let buffer = if sample.GetBufferCount()? == 1 { sample.GetBufferByIndex(0)? } else { sample.ConvertToContiguousBuffer()? };
            *link.state.lock().unwrap() = State { picture: Some(Handover(Picture { buffer, format })), on: true, error: None };
        }
    }
    Ok(())
}

/// Prueba (CLIPPY_TEST_CAMERA=<video>): ese archivo hace de cámara. Cuando termina es como si se hubiera desenchufado.
#[cfg(feature = "devtools")]
fn test_camera() -> Option<std::ffi::OsString> {
    std::env::var_os("CLIPPY_TEST_CAMERA")
}

/// Abre la cámara `id` (vacío: la primera).
unsafe fn reader(id: &str) -> Result<IMFSourceReader> {
    let a = attributes(2)?;
    // Si la cámara da un formato raro, se convierte. No se piden los descompresores de la placa: el de NVIDIA para estas
    // cámaras (MJPEG) falla con la primera imagen, y el de Windows gasta muy poco con imágenes de este tamaño.
    a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
    a.SetUINT32(&MF_LOW_LATENCY, 1)?;
    #[cfg(feature = "devtools")]
    if let Some(f) = test_camera() {
        return Ok(MFCreateSourceReaderFromURL(&windows::core::HSTRING::from(f.as_os_str()), &a)?);
    }
    let source: IMFMediaSource = if id.is_empty() {
        let first = devices()?.into_iter().next().ok_or_else(|| windows::core::Error::from(MF_E_NOT_FOUND))?;
        first.ActivateObject()?
    } else {
        let d = attributes(2)?;
        d.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
        d.SetString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, &windows::core::HSTRING::from(id))?;
        MFCreateDeviceSource(&d)?
    };
    MFCreateSourceReaderFromMediaSource(&source, &a).map_err(|e| {
        let _ = source.Shutdown();
        e.into()
    })
}

/// Le pide a la cámara el formato que menos trabajo da de los que alcanzan para verse a `height`.
unsafe fn choose(r: &IMFSourceReader, height: u32) -> Result<Format> {
    let mut best = None;
    for t in (0..).map_while(|i| r.GetNativeMediaType(VIDEO, i).ok()) {
        let (w, h) = pair(&t, &MF_MT_FRAME_SIZE);
        let (n, d) = pair(&t, &MF_MT_FRAME_RATE);
        let (fps, raw) = (n as f64 / d.max(1) as f64, is_raw(&t));
        // Primero que se vea bien, después que no haya que descomprimirlo; panorámico (en 4:3 muchas cámaras recortan los costados)
        // y lo más chico posible.
        let cost = (fps < MIN_FPS, h < height, !raw, w * 10 < h * 15, w * h, fps.round() as u32);
        if w > 0 && h > 0 && best.as_ref().is_none_or(|(c, _)| cost < *c) {
            best = Some((cost, t));
        }
    }
    let (cost, native) = best.ok_or_else(|| windows::core::Error::from(MF_E_INVALIDMEDIATYPE))?;
    let raw = !cost.2;
    r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    r.SetStreamSelection(VIDEO, true)?;
    if raw {
        r.SetCurrentMediaType(VIDEO, None, &native)?;
    } else {
        r.cast::<IMFSourceReaderEx>()?.SetNativeMediaType(VIDEO, &native)?;
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        r.SetCurrentMediaType(VIDEO, None, &t)?;
    }
    let f = current(r)?;
    let (w, h) = f.size;
    log(&format!("cámara: {w}x{h} a {} fps, {}", cost.5, if raw { "sin comprimir" } else { "comprimida" }));
    Ok(f)
}

/// La placa la puede leer como la da la cámara.
unsafe fn is_raw(t: &IMFMediaType) -> bool {
    t.GetGUID(&MF_MT_SUBTYPE).is_ok_and(|s| s == MFVideoFormat_NV12 || s == MFVideoFormat_YUY2)
}

/// El formato con el que salen ahora las imágenes.
unsafe fn current(r: &IMFSourceReader) -> Result<Format> {
    let t = r.GetCurrentMediaType(VIDEO)?;
    let (w, h) = pair(&t, &MF_MT_FRAME_SIZE);
    let yuy2 = t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_YUY2;
    let mut area = MFVideoArea::default();
    let bytes = std::slice::from_raw_parts_mut((&mut area as *mut MFVideoArea).cast::<u8>(), size_of::<MFVideoArea>());
    let visible = match t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) {
        Ok(()) => {
            let (x, y) = (area.OffsetX.value as i32, area.OffsetY.value as i32);
            RECT { left: x, top: y, right: x + area.Area.cx, bottom: y + area.Area.cy }
        }
        Err(_) => RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 },
    };
    // Las cámaras usan los colores de la televisión común (BT.601) si no dicen otra cosa.
    let hd = t.GetUINT32(&MF_MT_YUV_MATRIX).is_ok_and(|m| m == MFVideoTransferMatrix_BT709.0 as u32);
    let full = t.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).is_ok_and(|n| n == MFNominalRange_0_255.0 as u32);
    let color = match (hd, full) {
        (true, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
        (true, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        (false, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        (false, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
    };
    let kind = if yuy2 { DXGI_FORMAT_YUY2 } else { DXGI_FORMAT_NV12 };
    let row = if yuy2 { w * 2 } else { w };
    let stride = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok().filter(|&s| s >= row && (s as i32) > 0).unwrap_or(row);
    Ok(Format { kind, size: (w, h), stride, visible, color })
}

/// Un par de números guardado en un atributo (ancho y alto, o una fracción).
unsafe fn pair(t: &IMFMediaType, key: &GUID) -> (u32, u32) {
    let v = t.GetUINT64(key).unwrap_or(0);
    ((v >> 32) as u32, v as u32)
}

/// Por qué no anda, para la pantalla.
fn reason(e: &anyhow::Error) -> String {
    let code = e.downcast_ref::<windows::core::Error>().map(|e| e.code());
    match code {
        Some(MF_E_NOT_FOUND) => "There's no camera connected.",
        Some(E_ACCESSDENIED) => "Windows is blocking the camera. Turn on camera access for desktop apps in Windows Settings > Privacy & security > Camera.",
        Some(MF_E_HW_MFT_FAILED_START_STREAMING | MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED) => "Another app is using the camera.",
        Some(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED) => "The camera was disconnected.",
        _ => "The camera couldn't be opened. Check that it's connected and that no other app is using it.",
    }
    .into()
}
