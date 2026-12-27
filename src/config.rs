//! Configuración persistente (%APPDATA%\Clippy\config.json).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::log::app_dir;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::UI::Shell::{FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

/// Qué imagen se graba. En config.json se guarda como "pantalla" / "juegos".
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(from = "String", into = "&'static str")]
pub enum CaptureMode {
    /// Todo el monitor del juego (sin juego, el de la ventana activa).
    #[default]
    Screen,
    /// Solo el juego en pantalla completa mientras se ve (si no, negro).
    GamesOnly,
}

impl From<String> for CaptureMode {
    fn from(s: String) -> Self {
        if s == "juegos" {
            CaptureMode::GamesOnly
        } else {
            CaptureMode::Screen
        }
    }
}

impl From<CaptureMode> for &'static str {
    fn from(m: CaptureMode) -> Self {
        match m {
            CaptureMode::Screen => "pantalla",
            CaptureMode::GamesOnly => "juegos",
        }
    }
}

/// Formato del video. En config.json se guarda como "h264" / "hevc".
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(from = "String", into = "&'static str")]
pub enum Codec {
    /// Se reproduce en todos lados.
    #[default]
    H264,
    /// H.265: la misma imagen con menos bits. Solo con el encoder de la placa.
    Hevc,
}

/// Con H.265 se codifica a este porcentaje de los Mbps de la calidad elegida: la misma imagen que H.264.
const HEVC_PERCENT: u32 = 65;

impl Codec {
    /// "H.264" / "H.265" (nombres técnicos, iguales en todos los idiomas).
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "H.265",
        }
    }

    /// Bitrate (bits por segundo) para la calidad elegida en Mbps.
    pub fn bitrate(self, quality_mbps: u32) -> u32 {
        let percent = match self {
            Codec::H264 => 100,
            Codec::Hevc => HEVC_PERCENT,
        };
        quality_mbps * percent * 10_000
    }
}

impl From<String> for Codec {
    fn from(s: String) -> Self {
        if s == "hevc" {
            Codec::Hevc
        } else {
            Codec::H264
        }
    }
}

impl From<Codec> for &'static str {
    fn from(c: Codec) -> Self {
        match c {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
        }
    }
}

/// Duración del clip que se puede elegir. El máximo real de cada PC sale de su RAM (`max_seconds`).
pub const MIN_SECONDS: u32 = 5;
pub const MAX_SECONDS: u32 = 600;
/// Parte de la RAM total que puede ocupar el buffer en el peor caso (1/4).
const RAM_SHARE: u64 = 4;
/// Calidad de video (Mbps) que se puede elegir a mano en "Personalizada".
pub const MIN_MBPS: u32 = 5;
pub const MAX_MBPS: u32 = 150;
/// Resoluciones del clip que se pueden elegir (lado corto en px; 0 = como el monitor).
pub const RESOLUTIONS: [u32; 4] = [0, 1440, 1080, 720];

/// Cómo se codifica el video: el mismo para los clips y para la grabación larga.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Video {
    /// Lado corto en px (720, 1080, 1440); 0 = como el monitor. Nunca agranda la imagen.
    pub resolution: u32,
    pub fps: u32,
    /// Calidad elegida, en los Mbps de H.264 (con H.265 se codifica a menos, ver `Codec::bitrate`).
    pub bitrate_mbps: u32,
    pub codec: Codec,
}

impl Default for Video {
    fn default() -> Self {
        Self { resolution: 0, fps: 60, bitrate_mbps: 30, codec: Codec::H264 }
    }
}

impl Video {
    /// Tamaño del video (pares) para un monitor que se grabaría a `full`, con la resolución elegida.
    pub fn size(&self, full: (u32, u32)) -> (u32, u32) {
        match self.resolution {
            0 => full,
            r => fit_short(full, r),
        }
    }

    fn sanitize(&mut self) {
        if !matches!(self.fps, 30 | 60 | 120) {
            self.fps = 60;
        }
        self.bitrate_mbps = self.bitrate_mbps.clamp(MIN_MBPS, MAX_MBPS);
        if !RESOLUTIONS.contains(&self.resolution) {
            self.resolution = 0;
        }
    }
}

/// Cuándo se ve la cámara. Los clips y la grabación larga son el mismo video: va en los dos a la vez.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum CameraWhen {
    Off,
    /// Se prende al empezar a grabar y se apaga al parar.
    Recording,
    /// Queda prendida mientras se guarden los últimos segundos.
    Always,
}

/// La cámara sobre el video: cuándo se muestra, cuál y en qué lugar.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Camera {
    pub when: CameraWhen,
    /// Id de Windows; vacío = la primera.
    pub device: String,
    /// Alto, en % del alto del video.
    pub size: u32,
    /// Lugar en milésimos del espacio que le queda libre: 0 es la izquierda (o arriba) y 1000 la derecha (o abajo). Así una
    /// esquina sigue siendo la esquina con cualquier tamaño.
    pub x: u32,
    pub y: u32,
}

pub const MIN_CAMERA: u32 = 10;
pub const MAX_CAMERA: u32 = 50;

impl Default for Camera {
    fn default() -> Self {
        Self { when: CameraWhen::Off, device: String::new(), size: 25, x: 1000, y: 1000 }
    }
}

impl Camera {
    /// Alto (px) en un video de `h` de alto.
    pub fn height(&self, h: u32) -> u32 {
        h * self.size / 100
    }

    /// Dónde va en un video de `w` x `h` una cámara con la forma `shape`: (x, y, ancho, alto).
    pub fn place(&self, (w, h): (u32, u32), shape: (u32, u32)) -> (u32, u32, u32, u32) {
        let ch = self.height(h);
        let cw = (ch * shape.0 / shape.1.max(1)).min(w);
        ((w - cw) * self.x / 1000, (h - ch) * self.y / 1000, cw, ch)
    }

    fn sanitize(&mut self) {
        self.size = self.size.clamp(MIN_CAMERA, MAX_CAMERA);
        self.x = self.x.min(1000);
        self.y = self.y.min(1000);
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub output_dir: PathBuf,
    pub seconds: u32,
    pub hotkey_vk: u32,
    /// MOD_ALT = 1, MOD_CONTROL = 2, MOD_SHIFT = 4
    pub hotkey_mods: u32,
    /// En config.json va sin anidar.
    #[serde(flatten)]
    pub video: Video,
    pub camera: Camera,
    /// Audio del juego (el proceso en pantalla completa que se detecta solo, ver `game`).
    pub game_audio: bool,
    pub game_volume: u32,
    /// Audio del escritorio (todo lo demás: Discord, música, etc.).
    pub desktop_audio: bool,
    pub desktop_volume: u32,
    /// Micrófono (apagado por defecto). `mic_device` vacío = el predeterminado de Windows.
    pub mic_audio: bool,
    pub mic_volume: u32,
    pub mic_device: String,
    /// Guardar, además de la mezcla, cada sonido en su pista (ver `record::track::Stem`).
    pub separate_audio: bool,
    pub capture_mode: CaptureMode,
    /// Monitor que se graba ("\\.\DISPLAY2", como lo nombra Windows); vacío = automático (el del juego o el
    /// de la ventana activa). Si ese monitor no está conectado, también automático.
    pub monitor: String,
    /// Dibujar el cursor del mouse en el video (apagado por defecto; ver `cursor_on`).
    pub cursor: bool,
    pub sound_on_save: bool,
    /// Notificación de Windows con cada clip guardado (un clic la abre en el editor).
    pub notify_on_save: bool,
    /// Atajo global para empezar y parar una grabación larga (vk 0 = sin asignar).
    pub record_vk: u32,
    pub record_mods: u32,
    /// Atajo global para pausar/reanudar los clips (vk 0 = sin asignar).
    pub toggle_vk: u32,
    pub toggle_mods: u32,
    /// Atajo global para abrir el editor (vk 0 = sin asignar).
    pub editor_vk: u32,
    pub editor_mods: u32,
    /// Atajo global para abrir la carpeta de clips (vk 0 = sin asignar).
    pub folder_vk: u32,
    pub folder_mods: u32,
}

/// Tecla de fábrica para grabar: F11.
pub const RECORD_VK: u32 = 0x7A;

/// Atajos globales: funcionan en cualquier momento, incluso dentro del juego.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GlobalAction {
    SaveClip,
    Record,
    ToggleClips,
    OpenEditor,
    OpenFolder,
}

impl GlobalAction {
    pub const ALL: [GlobalAction; 5] =
        [GlobalAction::SaveClip, GlobalAction::Record, GlobalAction::ToggleClips, GlobalAction::OpenEditor, GlobalAction::OpenFolder];

    /// Id para RegisterHotKey / WM_HOTKEY.
    pub fn id(self) -> i32 {
        self as i32 + 1
    }

    pub fn from_id(id: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            GlobalAction::SaveClip => "Save clip",
            GlobalAction::Record => "Start / stop recording",
            GlobalAction::ToggleClips => "Pause / resume clips",
            GlobalAction::OpenEditor => "Open the editor",
            GlobalAction::OpenFolder => "Open the clips folder",
        }
    }

    /// Qué hace, para la página de atajos.
    pub fn about(self) -> &'static str {
        match self {
            GlobalAction::SaveClip => "Saves the last seconds as a clip. Always has a key.",
            GlobalAction::Record => "Records everything from one press to the next into a single video. Clips keep working meanwhile.",
            GlobalAction::ToggleClips => "Stops keeping the last seconds and starts again. Paused, no clips can be saved, but you can still record.",
            GlobalAction::OpenEditor => "Opens the clip editor to trim, join and export your clips.",
            GlobalAction::OpenFolder => "Opens the folder where your clips are saved in File Explorer.",
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            output_dir: default_output_dir(),
            seconds: 30,
            hotkey_vk: 0x78, // F9
            hotkey_mods: 0,
            video: Video::default(),
            camera: Camera::default(),
            game_audio: true,
            game_volume: 100,
            desktop_audio: true,
            desktop_volume: 100,
            mic_audio: false,
            mic_volume: 100,
            mic_device: String::new(),
            separate_audio: true,
            capture_mode: CaptureMode::Screen,
            cursor: false,
            sound_on_save: true,
            notify_on_save: true,
            record_vk: RECORD_VK,
            record_mods: 0,
            toggle_vk: 0,
            toggle_mods: 0,
            editor_vk: 0,
            editor_mods: 0,
            folder_vk: 0,
            folder_mods: 0,
            monitor: String::new(),
        }
    }
}

/// `full` achicado sin deformar (en pares) para que el lado corto no pase de `short`.
pub fn fit_short(full: (u32, u32), short: u32) -> (u32, u32) {
    let s = full.0.min(full.1);
    if short >= s {
        return full;
    }
    let k = |x: u32| ((x as u64 * short as u64 / s as u64) as u32).max(2) & !1;
    (k(full.0), k(full.1))
}

impl Config {
    /// El cursor va solo con "Toda la pantalla" ("Solo juegos" graba el juego); con un juego detectado, tampoco
    /// (lo decide la grabadora).
    pub fn cursor_on(&self) -> bool {
        self.cursor && self.capture_mode == CaptureMode::Screen
    }

    pub fn audio_on(&self) -> bool {
        self.game_audio || self.desktop_audio || self.mic_audio
    }

    pub fn sanitize(&mut self) {
        self.video.sanitize();
        self.camera.sanitize();
        self.seconds = self.seconds.clamp(MIN_SECONDS, self.max_seconds());
        self.game_volume = self.game_volume.min(100);
        self.desktop_volume = self.desktop_volume.min(100);
        self.mic_volume = self.mic_volume.min(200);
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = default_output_dir();
        }
        if self.hotkey_vk == 0 || self.hotkey_vk > 0xFE {
            self.hotkey_vk = 0x78;
        }
        self.hotkey_mods &= 0x7;
        self.toggle_mods &= 0x7;
        for a in GlobalAction::ALL {
            if a == GlobalAction::SaveClip {
                continue;
            }
            let (vk, mods) = self.hotkey_mut(a);
            *mods &= 0x7;
            if *vk > 0xFE {
                *vk = 0;
            }
        }
        // La tecla de fábrica para grabar puede ser la que ya se eligió para otra cosa: esa se respeta.
        let record = self.hotkey(GlobalAction::Record);
        if GlobalAction::ALL.into_iter().any(|a| a != GlobalAction::Record && self.hotkey(a) == record) {
            self.record_vk = 0;
        }
    }

    /// Tecla (vk, mods) de un atajo global; vk 0 = sin asignar.
    pub fn hotkey(&self, a: GlobalAction) -> (u32, u32) {
        match a {
            GlobalAction::SaveClip => (self.hotkey_vk, self.hotkey_mods),
            GlobalAction::Record => (self.record_vk, self.record_mods),
            GlobalAction::ToggleClips => (self.toggle_vk, self.toggle_mods),
            GlobalAction::OpenEditor => (self.editor_vk, self.editor_mods),
            GlobalAction::OpenFolder => (self.folder_vk, self.folder_mods),
        }
    }

    /// RAM aproximada mientras graba (MB), como la muestra el Administrador de tareas: la app en sí
    /// (unos 40 MB), el audio (una pista AAC y, si van separadas, una por cada sonido) y el video. El encoder casi nunca llega al bitrate elegido
    /// (solo con mucho movimiento), así que se cuenta una décima parte: da un número realista, no el máximo.
    pub fn typical_ram_mb(&self) -> u32 {
        let apart = if self.separate_audio { self.game_audio as u32 + self.desktop_audio as u32 + self.mic_audio as u32 } else { 0 };
        let audio = (self.audio_on() as u32 + apart) * self.seconds * crate::mf::AAC_BYTES_PER_SECOND / 1_000_000;
        let video = self.video.codec.bitrate(self.video.bitrate_mbps) / 1_000_000 * self.seconds / 80;
        (40 + audio + video).div_ceil(10) * 10
    }

    /// Duración máxima del clip en esta PC con la calidad elegida.
    pub fn max_seconds(&self) -> u32 {
        max_seconds(self.video.bitrate_mbps)
    }

    pub fn hotkey_mut(&mut self, a: GlobalAction) -> (&mut u32, &mut u32) {
        match a {
            GlobalAction::SaveClip => (&mut self.hotkey_vk, &mut self.hotkey_mods),
            GlobalAction::Record => (&mut self.record_vk, &mut self.record_mods),
            GlobalAction::ToggleClips => (&mut self.toggle_vk, &mut self.toggle_mods),
            GlobalAction::OpenEditor => (&mut self.editor_vk, &mut self.editor_mods),
            GlobalAction::OpenFolder => (&mut self.folder_vk, &mut self.folder_mods),
        }
    }
}

/// Duración máxima del clip en esta PC con esa calidad (múltiplo de 5 s): aunque el video llegue al bitrate completo (todo en
/// movimiento), el buffer no pasa de un cuarto de la RAM. Se cuenta como H.264 aunque se elija H.265: si la placa no lo tiene,
/// se graba en H.264.
pub fn max_seconds(bitrate_mbps: u32) -> u32 {
    // El audio va en el buffer ya comprimido, en una sola pista (los canales se mezclan mientras se graba).
    let per_sec = bitrate_mbps as u64 * 125_000 + crate::mf::AAC_BYTES_PER_SECOND as u64;
    let secs = (total_ram() / RAM_SHARE / per_sec).min(MAX_SECONDS as u64) as u32;
    (secs / 5 * 5).max(MIN_SECONDS)
}

/// RAM física total (bytes). Si Windows no contesta, se asume una PC de 8 GB.
fn total_ram() -> u64 {
    static RAM: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *RAM.get_or_init(|| {
        let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        match unsafe { GlobalMemoryStatusEx(&mut m) } {
            Ok(()) if m.ullTotalPhys > 0 => m.ullTotalPhys,
            _ => 8 << 30,
        }
    })
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

pub fn exists() -> bool {
    config_path().exists()
}

/// Lee config.json.
pub fn load() -> Config {
    let mut cfg: Config = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    cfg.sanitize();
    cfg
}

pub fn save(cfg: &Config) -> std::io::Result<()> {
    std::fs::create_dir_all(app_dir())?;
    let tmp = app_dir().join("config.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(cfg).unwrap_or_default())?;
    std::fs::rename(&tmp, config_path())
}

pub fn config_mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(config_path()).and_then(|m| m.modified()).ok()
}

fn default_output_dir() -> PathBuf {
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, HANDLE::default()) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            if let Some(s) = s {
                return PathBuf::from(s).join("Clippy");
            }
        }
    }
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Videos")
        .join("Clippy")
}
