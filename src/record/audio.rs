//! Captura de audio con WASAPI:
//! - "Juego": solo el proceso del juego (process loopback, incluye su árbol de procesos).
//! - "Escritorio": todo lo demás (process loopback excluyendo el juego), o todo el sistema si no hay juego detectado.
//! - "Micrófono": el dispositivo elegido o el predeterminado de Windows.
//!
//! Se captura en el formato del dispositivo (float, con sus canales) y Clippy lo baja a estéreo:
//! la conversión de Windows de 5.1/7.1 a estéreo atenúa el sonido 10 dB o más.
//! Cada canal queda como PCM 48 kHz estéreo solo hasta que se mezcla (`track`, un cuarto de segundo detrás del
//! presente): lo que guarda el buffer del clip ya es AAC.
//!
//! Cada captura lee sus paquetes en un hilo propio apenas llegan (cada 10 ms). La captura por proceso guarda
//! muy poco audio: leída desde el hilo de video, a 30 fps (cada 33 ms) Windows tiraba paquetes sin avisar y
//! el clip salía entrecortado.

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use windows::core::{implement, Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetEvent, SetThreadPriority, WaitForMultipleObjects, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::Foundation::WAIT_OBJECT_0;

use crate::mf::{frames_at, RATE};

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Source {
    /// Todo lo que suena en el dispositivo de salida por defecto.
    System,
    /// Solo este proceso (y sus hijos).
    Only(u32),
    /// Todo menos este proceso (y sus hijos).
    AllBut(u32),
    /// Micrófono (id del dispositivo; vacío = el predeterminado de Windows).
    Mic(String),
}

impl Source {
    /// La captura es de un programa (o de todos menos uno), no de un dispositivo.
    pub fn by_process(&self) -> bool {
        matches!(self, Source::Only(_) | Source::AllBut(_))
    }
}

/// Una captura abierta. Su hilo lee los paquetes y `poll` los pasa al buffer desde el hilo de grabación.
pub struct Audio {
    pub source: Source,
    pub device_id: String,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Lo que comparten la captura y su hilo.
struct Shared {
    /// Paquetes leídos que todavía no pasaron al buffer, y el error si la lectura se cortó.
    read: Mutex<(Vec<Packet>, Option<anyhow::Error>)>,
    /// Despierta al hilo para que cierre (sin esperar a su próxima vuelta).
    stop: Event,
}

/// Un evento de Windows, cerrado al soltarlo.
struct Event(HANDLE);

// Un HANDLE de evento se puede usar desde cualquier hilo.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Un paquete de WASAPI ya en estéreo (None = silencio), con su marca QPC (0 si no trae).
struct Packet {
    qpc: i64,
    frames: usize,
    stereo: Option<Vec<i16>>,
}

/// El cliente de WASAPI. Se abre en el hilo de grabación (multihilo de COM, igual que el de la captura)
/// y después lo usa solo el hilo de su captura.
struct Client {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    event: HANDLE,
    device_id: String,
    /// Cuánto de cada canal capturado va a la izquierda y a la derecha.
    downmix: Vec<(f32, f32)>,
}

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// Canales y máscara de altavoces del formato de mezcla de un cliente (estéreo si no se sabe).
unsafe fn mix_layout(client: &IAudioClient) -> (u16, u32) {
    let Ok(f) = client.GetMixFormat() else { return (2, 0x3) };
    let ch = (*f).nChannels.max(1);
    let mask = if (*f).wFormatTag == WAVE_FORMAT_EXTENSIBLE { (*(f as *const WAVEFORMATEXTENSIBLE)).dwChannelMask } else { 0 };
    CoTaskMemFree(Some(f as *const _));
    (ch, mask)
}

/// Cuánto de cada canal va a cada lado del estéreo. Adelante izquierda y derecha pasan enteros
/// (así un juego en estéreo se graba al mismo volumen que se escucha). Centro y envolventes suman
/// menos: muchas salidas 5.1/7.1 copian el estéreo a esos canales y sumarlos enteros lo subiría.
/// El subwoofer no se suma (solo repite graves).
fn downmix(channels: u16, mask: u32) -> Vec<(f32, f32)> {
    const H: f32 = 0.35;
    if channels == 1 {
        return vec![(1.0, 1.0)];
    }
    // Sin máscara: el orden estándar (adelante izq., der., centro, sub, atrás izq., der., ...).
    let mask = if mask == 0 { (1u32 << channels) - 1 } else { mask };
    (0..32)
        .filter(|b| mask & (1 << b) != 0)
        .take(channels as usize)
        .map(|b| match 1u32 << b {
            0x1 => (1.0, 0.0),
            0x2 => (0.0, 1.0),
            0x4 => (0.5, 0.5),
            0x10 | 0x40 | 0x200 => (H, 0.0),
            0x20 | 0x80 | 0x400 => (0.0, H),
            0x100 => (H, H),
            _ => (0.0, 0.0),
        })
        .chain(std::iter::repeat((0.0, 0.0)))
        .take(channels as usize)
        .collect()
}

/// Lo capturado se guarda a la mitad: así lo que suena a la vez en un canal (música fuerte más Discord) puede pasarse del
/// máximo sin recortarse. Lo deshace `AudioBuf::mix_into`.
const HEADROOM: f32 = 0.5;

impl Audio {
    /// Abre la captura y le deja la lectura a un hilo propio.
    pub fn open(source: Source) -> Result<Self> {
        let client = unsafe { Client::open(&source)? };
        let device_id = client.device_id.clone();
        let stop = Event(unsafe { CreateEventW(None, false, false, PCWSTR::null())? });
        let shared = Arc::new(Shared { read: Mutex::default(), stop });
        let s = shared.clone();
        let thread = std::thread::Builder::new().name("audio".into()).spawn(move || unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            // Solo espera eventos y baja cada paquete a estéreo: la prioridad no le suma CPU, solo
            // hace que llegue a tiempo aunque el juego ocupe el procesador.
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            let mut got = Vec::new();
            loop {
                // Con tope: la captura por proceso no avisa nada mientras el juego está callado.
                if WaitForMultipleObjects(&[client.event, s.stop.0], false, 100).0 == WAIT_OBJECT_0.0 + 1 {
                    break;
                }
                let r = client.read(&mut got);
                let mut read = s.read.lock().unwrap();
                read.0.append(&mut got);
                if let Err(e) = r {
                    read.1 = Some(e);
                    break;
                }
            }
            drop(client);
            if com {
                CoUninitialize();
            }
        })?;
        Ok(Self { source, device_id, shared, thread: Some(thread) })
    }

    /// Pasa al buffer los paquetes que leyó el hilo, ubicados en la línea de tiempo según su marca QPC.
    pub fn poll(&mut self, buf: &mut AudioBuf, t0: i64) -> Result<()> {
        let (got, err) = {
            let mut read = self.shared.read.lock().unwrap();
            (std::mem::take(&mut read.0), read.1.take())
        };
        for p in got {
            let pos = if p.qpc != 0 { frames_at(p.qpc - t0) } else { buf.end() };
            buf.push_at(pos, p.stereo.as_deref(), p.frames);
        }
        err.map_or(Ok(()), Err)
    }
}

impl Drop for Audio {
    /// Despierta al hilo y espera a que cierre el cliente: así no quedan hilos ni handles de WASAPI vivos después de
    /// cerrar la grabadora o de cambiar de fuente. Tarda lo que tarda `IAudioClient::Stop` (no la vuelta de 100 ms).
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.shared.stop.0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// Los objetos de WASAPI son de COM multihilo: se pueden pasar de un hilo MTA a otro.
unsafe impl Send for Client {}

impl Client {
    unsafe fn open(source: &Source) -> Result<Self> {
        let mic = matches!(source, Source::Mic(_));
        let (client, device_id) = match source {
            Source::System => {
                let dev = default_device()?;
                let id = device_id(&dev);
                (dev.Activate::<IAudioClient>(CLSCTX_ALL, None)?, id)
            }
            Source::Only(pid) => (activate_process(*pid, true)?, String::new()),
            Source::AllBut(pid) => (activate_process(*pid, false)?, String::new()),
            Source::Mic(id) => {
                let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let dev = if id.is_empty() {
                    en.GetDefaultAudioEndpoint(eCapture, eConsole)?
                } else {
                    en.GetDevice(&windows::core::HSTRING::from(id.as_str()))?
                };
                (dev.Activate::<IAudioClient>(CLSCTX_ALL, None)?, device_id(&dev))
            }
        };
        let loopback = if mic { 0 } else { AUDCLNT_STREAMFLAGS_LOOPBACK };
        let event = CreateEventW(None, false, false, PCWSTR::null())?;
        // Los canales del dispositivo (la captura por proceso no tiene formato propio: usa el de la
        // salida por defecto). Windows solo cambia la frecuencia a 48 kHz; los canales los baja Clippy.
        let (channels, mask) = match source {
            Source::Only(_) | Source::AllBut(_) => mix_layout(&default_device()?.Activate::<IAudioClient>(CLSCTX_ALL, None)?),
            _ => mix_layout(&client),
        };
        let format = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                nChannels: channels,
                nSamplesPerSec: RATE as u32,
                nAvgBytesPerSec: RATE as u32 * channels as u32 * 4,
                nBlockAlign: channels * 4,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
            dwChannelMask: if mask == 0 { (1u32 << channels) - 1 } else { mask },
            SubFormat: SUBTYPE_IEEE_FLOAT,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            loopback
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2_000_000,
            0,
            &format.Format,
            None,
        )?;
        client.SetEventHandle(event)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok(Self { client, cap, event, device_id, downmix: downmix(channels, mask) })
    }

    /// Suma a `got` los paquetes disponibles, ya en estéreo.
    unsafe fn read(&self, got: &mut Vec<Packet>) -> Result<()> {
        while self.cap.GetNextPacketSize()? != 0 {
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            self.cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            let stereo = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !data.is_null()).then(|| {
                let ch = self.downmix.len();
                let src = std::slice::from_raw_parts(data as *const f32, frames as usize * ch);
                let mut out = Vec::with_capacity(frames as usize * 2);
                for f in src.chunks_exact(ch) {
                    let (mut l, mut r) = (0.0f32, 0.0f32);
                    for (x, (gl, gr)) in f.iter().zip(&self.downmix) {
                        l += x * gl;
                        r += x * gr;
                    }
                    // El `as` recorta lo que no entra.
                    out.push((l * HEADROOM * 32767.0).round() as i16);
                    out.push((r * HEADROOM * 32767.0).round() as i16);
                }
                out
            });
            self.cap.ReleaseBuffer(frames)?;
            got.push(Packet { qpc: qpc as i64, frames: frames as usize, stereo });
        }
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: Option<&IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

/// PROPVARIANT con VT_BLOB (diseño de memoria x64) apuntando a los parámetros de activación.
#[repr(C)]
struct BlobVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    size: u32,
    _pad: u32,
    data: *const u8,
}

unsafe fn activate_process(pid: u32, include: bool) -> Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if include {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    let blob = BlobVariant {
        vt: 65, // VT_BLOB
        r1: 0,
        r2: 0,
        r3: 0,
        size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        _pad: 0,
        data: &params as *const _ as *const u8,
    };
    let (tx, rx) = mpsc::sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
    let op = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&blob as *const BlobVariant as *const windows::core::PROPVARIANT),
        &handler,
    )?;
    // Esto corre en el hilo de video: si Windows no contesta enseguida, se sigue sin este audio
    // (se reintenta en unos segundos) en vez de congelar la grabación.
    rx.recv_timeout(Duration::from_secs(1)).map_err(|_| anyhow!("per-process audio capture didn't respond"))?;
    let mut hr = windows::core::HRESULT(0);
    let mut unk = None;
    op.GetActivateResult(&mut hr, &mut unk)?;
    hr.ok()?;
    Ok(unk.ok_or_else(|| anyhow!("sin cliente de audio"))?.cast()?)
}

unsafe fn default_device() -> Result<IMMDevice> {
    let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    Ok(en.GetDefaultAudioEndpoint(eRender, eConsole)?)
}

unsafe fn device_id(dev: &IMMDevice) -> String {
    match dev.GetId() {
        Ok(p) => {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        }
        Err(_) => String::new(),
    }
}

/// Micrófonos conectados: (id, nombre).
pub fn capture_devices() -> Vec<(String, String)> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::STGM_READ;
    let mut v = Vec::new();
    unsafe {
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return v };
        let Ok(col) = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else { return v };
        for i in 0..col.GetCount().unwrap_or(0) {
            let Ok(dev) = col.Item(i) else { continue };
            let id = device_id(&dev);
            let name = dev
                .OpenPropertyStore(STGM_READ)
                .and_then(|ps| ps.GetValue(&PKEY_Device_FriendlyName))
                .map(|p| p.to_string())
                .unwrap_or_else(|_| "Microphone".into());
            v.push((id, name));
        }
    }
    v
}

/// El dispositivo de salida por defecto, para ver cada tanto si el usuario cambió de auriculares (sin crear el
/// enumerador de Windows en cada consulta).
pub struct DefaultOutput(Option<IMMDeviceEnumerator>);

impl DefaultOutput {
    pub fn new() -> Self {
        Self(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() })
    }

    /// Id del dispositivo de ahora (vacío si no se sabe).
    pub fn id(&self) -> String {
        let Some(en) = &self.0 else { return String::new() };
        unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole).map(|d| device_id(&d)).unwrap_or_default() }
    }
}

/// Frames de cada paquete de una captura por proceso.
const PACKET: i64 = RATE / 100;

/// Corrimientos que se prueban: de a un paquete, los primeros `SHIFTS / 2` para atrás.
const SHIFTS: usize = 8;

/// Cada vez que un programa empieza o deja de sonar, Windows entrega la captura que lo incluye en silencio por 31 ms.
const HOLE: i64 = 4 * PACKET;

/// Cuánto corrida está la captura de un programa (`one`) respecto de la de todo (`all`), que también lo incluye, para poder
/// restarlo de ahí y que quede el resto.
///
/// Windows reparte a las dos el mismo sonido, bit por bit y en los mismos paquetes, pero la marca de cada captura depende del
/// momento en que se abrió, y cuando cualquier programa empieza o deja de sonar la de `all` se corta un momento (`HOLE`),
/// salta y a veces pierde un paquete. Así que el corrimiento vale por tramos, de un salto al siguiente. En cada uno los
/// paquetes empiezan en el mismo lugar: quedan unos pocos corrimientos posibles, y el verdadero es con el que más se parecen.
#[derive(Default)]
pub struct Align {
    spans: VecDeque<Span>,
    /// Los últimos tramos seguidos de cada captura que ya se tuvieron en cuenta.
    runs: (Option<i64>, Option<i64>),
    /// Hasta dónde se comparó, en `one`.
    seen: i64,
}

/// Dónde empieza un tramo: el frame de la captura que saltó.
#[derive(Clone, Copy)]
enum Edge {
    All(i64),
    One(i64),
}

impl Edge {
    /// Ese lugar en `all`, con el corrimiento `shift`.
    fn in_all(self, shift: i64) -> i64 {
        match self {
            Edge::All(at) => at,
            Edge::One(at) => at + shift,
        }
    }
}

struct Span {
    from: Edge,
    /// Los frames de `all` en silencio con los que empieza: ahí no está lo que suena en `one`, no hay nada que restar.
    hole: i64,
    /// El corrimiento más chico de los que se prueban.
    base: i64,
    /// El del tramo anterior: mientras no haya con qué comparar, el que quede más cerca.
    near: i64,
    /// Parecido con cada corrimiento: lo último pesa más.
    like: [f32; SHIFTS],
}

impl Span {
    /// Lo que suena en `one` en el frame `f` está en `all` en `f + shift()`.
    fn shift(&self) -> i64 {
        let at = |k: usize| self.base + k as i64 * PACKET;
        let near = (0..SHIFTS).min_by_key(|&k| (at(k) - self.near).abs()).unwrap_or(0);
        let best = (0..SHIFTS).max_by(|&a, &b| self.like[a].total_cmp(&self.like[b])).unwrap_or(near);
        // Un tono parejo se parece a sí mismo en varios lugares: solo se cambia si el otro es claramente mejor.
        at(if self.like[best] > self.like[near] * 1.02 { best } else { near })
    }
}

impl Align {
    /// Compara lo que llegó desde la última vez.
    pub fn update(&mut self, all: &AudioBuf, one: &AudioBuf) {
        let reach = SHIFTS as i64 / 2 * PACKET;
        let end = (all.end() - reach).min(one.end()) - PACKET;
        // Un salto de `all` se mira cuando ya llegó todo su corte.
        let mut edges: Vec<(Run, bool)> = all.runs.iter().filter(|r| Some(r.at) > self.runs.0 && r.at + HOLE <= all.end()).map(|r| (*r, true)).collect();
        edges.extend(one.runs.iter().filter(|r| Some(r.at) > self.runs.1).map(|r| (*r, false)));
        edges.sort_by_key(|e| e.0.at);
        for (Run { cut, at }, of_all) in edges {
            let (from, hole) = if of_all {
                self.runs.0 = Some(at);
                (Edge::All(cut), at - cut + all.quiet(at, HOLE))
            } else {
                self.runs.1 = Some(at);
                (Edge::One(at), 0)
            };
            let near = self.spans.back().map_or(0, Span::shift);
            let base = (self.runs.0.unwrap_or(0) - self.runs.1.unwrap_or(0)).rem_euclid(PACKET) - reach;
            self.spans.push_back(Span { from, hole, base, near, like: [0.0; SHIFTS] });
        }
        if end - self.seen > RATE {
            self.seen = end - PACKET;
        }
        while self.seen + PACKET <= end {
            let at = self.seen;
            self.seen += PACKET;
            let x = steps(one, at, PACKET);
            if x.iter().all(|v| *v == 0.0) {
                continue;
            }
            // Lo que sonó durante el corte (y un paquete más, que se puede haber perdido) no cuenta.
            let starts = |s: &Span| match s.from {
                Edge::All(p) => p + s.hole - s.near + PACKET,
                Edge::One(p) => p,
            };
            let Some(s) = self.spans.iter_mut().rev().find(|s| starts(s) <= at) else { continue };
            let around = steps(all, at + s.base, (SHIFTS as i64) * PACKET);
            for (k, like) in s.like.iter_mut().enumerate() {
                let y = &around[k * PACKET as usize * 2..];
                *like = *like * 0.99 + x.iter().zip(y).map(|(a, b)| a * b).sum::<f32>();
            }
        }
    }

    /// Los tramos de `from..to` (frames de `all`) y el corrimiento de cada uno.
    pub fn spans(&self, from: i64, to: i64) -> impl Iterator<Item = (i64, i64, i64)> + '_ {
        self.spans.iter().enumerate().filter_map(move |(i, s)| {
            let shift = s.shift();
            let end = self.spans.get(i + 1).map_or(to, |n| n.from.in_all(shift));
            let (a, b) = ((s.from.in_all(shift) + s.hole).max(from), end.min(to));
            (a < b).then_some((a, b, shift))
        })
    }

    /// Olvida los tramos que terminan antes de `frame`.
    pub fn trim_before(&mut self, frame: i64) {
        while self.spans.get(1).is_some_and(|n| n.from.in_all(n.near) < frame) {
            self.spans.pop_front();
        }
    }
}

/// Lo que cambia el sonido de una muestra a la siguiente en `n` frames desde `at`, de -1 a 1: comparar eso, y no el
/// sonido, evita que un grave largo se parezca a sí mismo en cualquier lugar.
fn steps(buf: &AudioBuf, at: i64, n: i64) -> Vec<f32> {
    let mut v = vec![0.0; (n as usize + 1) * 2];
    buf.mix_into(&mut v, at - 1, 1.0 / 32768.0);
    (2..v.len()).map(|i| v[i] - v[i - 2]).collect()
}

/// Frames por bloque de sonido: se cierran de a un segundo.
const BLOCK: usize = RATE as usize;

/// Un tramo del buffer: silencio (solo cuánto dura) o sonido (PCM estéreo intercalado, que no se modifica más).
enum Block {
    Silence(usize),
    Sound(Arc<[i16]>),
}

impl Block {
    fn frames(&self) -> usize {
        match self {
            Block::Silence(n) => *n,
            Block::Sound(s) => s.len() / 2,
        }
    }
}

/// Un tramo de paquetes seguidos en el buffer.
#[derive(Clone, Copy)]
struct Run {
    /// Hasta dónde llegaba lo anterior.
    cut: i64,
    /// Dónde empieza su primer paquete.
    at: i64,
}

/// Buffer de audio de un canal (PCM estéreo de 48 kHz) en bloques, hasta que se mezcla: el silencio no ocupa memoria y
/// descartar lo viejo suelta bloques enteros. Las posiciones son frames desde t0.
#[derive(Default)]
pub struct AudioBuf {
    /// Dónde empieza lo guardado.
    start: i64,
    /// Bloques cerrados, con el frame donde empieza cada uno.
    blocks: VecDeque<(i64, Block)>,
    /// El sonido que todavía no completa un bloque: va a continuación del último.
    tail: Vec<i16>,
    /// Dónde empieza cada tramo de paquetes seguidos: ahí la marca no fue la que tocaba (la captura se cortó, saltó o se
    /// abrió otra).
    runs: VecDeque<Run>,
    /// La marca que le toca al próximo paquete.
    next: i64,
}

impl AudioBuf {
    /// Dónde termina el último bloque cerrado (y empieza `tail`).
    fn closed_end(&self) -> i64 {
        self.blocks.back().map_or(self.start, |(at, b)| at + b.frames() as i64)
    }

    pub fn end(&self) -> i64 {
        self.closed_end() + (self.tail.len() / 2) as i64
    }

    /// Cierra `tail` como bloque de sonido.
    fn close(&mut self) {
        if !self.tail.is_empty() {
            let at = self.closed_end();
            self.blocks.push_back((at, Block::Sound(std::mem::take(&mut self.tail).into())));
        }
    }

    fn silence(&mut self, frames: usize) {
        if frames == 0 {
            return;
        }
        self.close();
        match self.blocks.back_mut() {
            Some((_, Block::Silence(n))) => *n += frames,
            _ => {
                let at = self.closed_end();
                self.blocks.push_back((at, Block::Silence(frames)));
            }
        }
    }

    fn sound(&mut self, samples: &[i16]) {
        if self.tail.is_empty() {
            self.tail.reserve_exact(BLOCK * 2);
        }
        self.tail.extend_from_slice(samples);
        if self.tail.len() >= BLOCK * 2 {
            self.close();
        }
    }

    /// Agrega un paquete que empieza en `pos`. Un hueco de hasta un `PACKET` es de la marca, no del sonido: el paquete va a
    /// continuación del anterior.
    fn push_at(&mut self, pos: i64, samples: Option<&[i16]>, frames: usize) {
        if self.blocks.is_empty() && self.tail.is_empty() {
            self.start = pos;
        }
        let cut = self.end();
        let mut skip = 0usize;
        if pos > cut + PACKET {
            // Hueco (no sonaba nada): silencio para mantener la sincronía.
            self.silence((pos - cut) as usize);
        } else if pos < cut - 2 * PACKET {
            // Vamos adelantados: descartar la parte superpuesta.
            skip = ((cut - pos) as usize).min(frames);
        }
        if (pos - self.next).abs() > 1 || self.runs.is_empty() {
            self.runs.push_back(Run { cut, at: self.end() - skip as i64 });
        }
        self.next = pos + frames as i64;
        match samples {
            Some(s) => self.sound(&s[skip * 2..]),
            None => self.silence(frames - skip),
        }
    }

    /// El pico del tramo, de 32767 (más si se pasa).
    pub fn peak(&self, from: i64, to: i64) -> f32 {
        let mut v = vec![0.0; (to - from) as usize * 2];
        self.mix_into(&mut v, from, 1.0);
        v.iter().fold(0.0, |m, x| m.max(x.abs()))
    }

    /// Cuántos frames de los primeros `max` desde `from` están en silencio.
    fn quiet(&self, from: i64, max: i64) -> i64 {
        let mut v = vec![0.0; max as usize * 2];
        self.mix_into(&mut v, from, 1.0);
        v.iter().position(|x| *x != 0.0).map_or(max, |i| i as i64 / 2)
    }

    /// Descarta los bloques que terminan antes de `frame` (el que lo contiene queda entero).
    pub fn trim_before(&mut self, frame: i64) {
        while let Some((at, b)) = self.blocks.front() {
            let end = at + b.frames() as i64;
            if end > frame {
                break;
            }
            self.start = end;
            self.blocks.pop_front();
        }
        // Queda el tramo de lo que sigue guardado.
        while self.runs.get(1).is_some_and(|r| r.at <= frame) {
            self.runs.pop_front();
        }
    }

    /// Suma en `out` (estéreo intercalado, que empieza en el frame `from`) lo grabado en ese tramo,
    /// al volumen `gain` (1 = como sonaba). El silencio no suma nada.
    #[inline(never)] // se llama por tramo: copiarlo en cada llamada agranda el exe sin ganar nada
    pub fn mix_into(&self, out: &mut [f32], from: i64, gain: f32) {
        let gain = gain / HEADROOM;
        let to = from + (out.len() / 2) as i64;
        let first = self.blocks.partition_point(|(at, b)| at + b.frames() as i64 <= from);
        let sound = self.blocks.range(first..).filter_map(|(at, b)| match b {
            Block::Sound(s) => Some((*at, &s[..])),
            Block::Silence(_) => None,
        });
        for (at, data) in sound.chain([(self.closed_end(), &self.tail[..])]) {
            if at >= to {
                break;
            }
            let (a, b) = (at.max(from), (at + (data.len() / 2) as i64).min(to));
            if a >= b {
                continue;
            }
            let src = &data[((a - at) * 2) as usize..((b - at) * 2) as usize];
            let dst = &mut out[((a - from) * 2) as usize..((b - from) * 2) as usize];
            for (o, &x) in dst.iter_mut().zip(src) {
                *o += x as f32 * gain;
            }
        }
    }

    /// Memoria que ocupa el sonido guardado (bytes), para medir el rendimiento.
    #[cfg(feature = "devtools")]
    pub fn bytes(&self) -> usize {
        let sound: usize = self.blocks.iter().map(|(_, b)| if let Block::Sound(s) = b { s.len() } else { 0 }).sum();
        (sound + self.tail.capacity()) * 2
    }

    /// Frames guardados y el pico (para la prueba de micrófonos).
    #[cfg(feature = "devtools")]
    pub fn stats(&self) -> (i64, u16) {
        let sound = self.blocks.iter().filter_map(|(_, b)| match b {
            Block::Sound(s) => Some(&s[..]),
            Block::Silence(_) => None,
        });
        let peak = sound.chain([&self.tail[..]]).flatten().map(|x| x.unsigned_abs()).max().unwrap_or(0);
        (self.end() - self.start, peak)
    }
}
