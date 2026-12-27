//! Biblioteca de videos: lista los clips de la carpeta (y de sus subcarpetas) + los importados, los mueve y los
//! manda a la Papelera, y en segundo plano calcula duración, miniatura de portada, tira de miniaturas y forma de
//! onda para la línea de tiempo.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::os::windows::ffi::OsStrExt;
use std::time::SystemTime;

use eframe::egui;

use super::media::{self, Probe};
use crate::mf::Mf;
use super::player::Video;
use crate::log::app_dir;

use crate::clipcache::Wave;
pub const VIDEO_EXTS: [&str; 6] = ["mp4", "mov", "m4v", "mkv", "wmv", "avi"];

/// Una carpeta dentro de la de los clips.
#[derive(Clone)]
pub struct Folder {
    pub path: PathBuf,
    pub name: String,
    /// Videos que tiene.
    pub count: usize,
}

pub struct Asset {
    pub path: PathBuf,
    pub title: String,
    pub size: u64,
    pub modified: SystemTime,
    /// Día en que se guardó, en la hora de la PC (días desde 1970: ver `local_day`).
    pub day: i64,
    pub imported: bool,
}

/// En qué orden se ven los videos. En editor.json se guarda como "newest" / "oldest" / "largest".
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    #[default]
    Newest,
    Oldest,
    Largest,
}

impl Sort {
    pub const ALL: [Sort; 3] = [Sort::Newest, Sort::Oldest, Sort::Largest];

    pub fn label(self) -> &'static str {
        match self {
            Sort::Newest => "Newest first",
            Sort::Oldest => "Oldest first",
            Sort::Largest => "Largest first",
        }
    }

    /// Ordenados por fecha, los videos se agrupan por día ("Today", "Yesterday"…).
    pub fn by_date(self) -> bool {
        self != Sort::Largest
    }

    pub fn apply(self, v: &mut [Asset]) {
        match self {
            Sort::Newest => v.sort_by_key(|a| std::cmp::Reverse(a.modified)),
            Sort::Oldest => v.sort_by_key(|a| a.modified),
            Sort::Largest => v.sort_by_key(|a| std::cmp::Reverse(a.size)),
        }
    }
}

/// Un video de la lista, si el archivo está.
pub fn asset(p: PathBuf, imported: bool) -> Option<Asset> {
    let m = std::fs::metadata(&p).ok()?;
    let modified = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    Some(Asset { title: pretty_name(&p), size: m.len(), modified, day: local_day(modified), path: p, imported })
}

#[derive(Default)]
pub struct Info {
    pub probe: Option<Probe>,
    pub error: Option<String>,
    pub cover: Option<egui::TextureHandle>,
    /// La tira: todas las miniaturas que va a tener, ordenadas por tiempo. La imagen de cada una llega
    /// después, primero las que se ven.
    pub thumbs: Vec<Thumb>,
    /// Miniaturas que la línea de tiempo muestra y todavía no llegaron (de izquierda a derecha): van primero.
    pub wanted: Vec<usize>,
    /// Forma de onda de cada pista de sonido, primero la mezcla. Van llegando de a una.
    pub waves: Vec<Wave>,
    pub keyframes: Option<Vec<i64>>,
    /// Tamaño y fecha del archivo cuando se leyó: si cambian, se vuelve a leer.
    stamp: Option<(u64, SystemTime)>,
    cover_requested: bool,
    strip_requested: bool,
}

/// Una miniatura de la tira: de dónde se saca, el fotograma clave anterior y la imagen cuando ya está.
#[derive(Clone)]
pub struct Thumb {
    pub at: i64,
    key: i64,
    pub tex: Option<egui::TextureHandle>,
}

type Infos = Arc<Mutex<HashMap<PathBuf, Info>>>;
type Queue = Arc<(Mutex<VecDeque<PathBuf>>, Condvar)>;

/// Hilos que sacan portadas a la vez: con una biblioteca grande, cuatro las hacen en la mitad de tiempo que uno.
const COVER_THREADS: usize = 4;

/// Cada cosa en su fila, para que ninguna espere a otra: portadas (varios hilos), tiras (un hilo que atiende
/// primero lo que se ve de cualquier clip) y formas de onda (un hilo: decodificar audio es pesado).
pub struct Loader {
    pub info: Infos,
    covers: Queue,
    strips: Queue,
}

impl Loader {
    pub fn new(ctx: egui::Context) -> Self {
        let info = Infos::default();
        std::thread::spawn(crate::clipcache::prune);
        let (covers, strips, waves) = (Queue::default(), Queue::default(), Queue::default());
        for _ in 0..COVER_THREADS {
            let (info, queue, ctx) = (info.clone(), covers.clone(), ctx.clone());
            std::thread::spawn(move || worker(info, queue, ctx, cover));
        }
        {
            let (info, queue, ctx) = (info.clone(), waves.clone(), ctx.clone());
            std::thread::spawn(move || worker(info, queue, ctx, wave));
        }
        {
            let (info, queue, ctx) = (info.clone(), strips.clone(), ctx.clone());
            std::thread::spawn(move || strip_worker(info, queue, waves, ctx));
        }
        Self { info, covers, strips }
    }

    /// Pone el archivo primero en la fila: lo último que se pidió es lo que se está mirando.
    fn push(queue: &Queue, path: &Path) {
        let (q, cv) = &**queue;
        q.lock().unwrap().push_front(path.to_path_buf());
        cv.notify_one();
    }

    /// Pide la portada (para una tarjeta que se está viendo: va primero en la fila).
    /// `stamp` es el tamaño y la fecha del archivo: si cambiaron desde la última vez (por ejemplo,
    /// un clip que la grabadora estaba terminando de escribir), se vuelve a leer todo.
    pub fn want_cover(&self, path: &Path, stamp: (u64, SystemTime)) {
        let mut info = self.info.lock().unwrap();
        let e = info.entry(path.to_path_buf()).or_default();
        let mut strip = false;
        if e.stamp != Some(stamp) {
            strip = e.strip_requested;
            *e = Info { stamp: Some(stamp), ..Info::default() };
        }
        let cover = !e.cover_requested;
        e.cover_requested = true;
        e.strip_requested |= strip;
        drop(info);
        if strip {
            Self::push(&self.strips, path);
        }
        if cover {
            Self::push(&self.covers, path);
        }
    }

    /// Pide la tira de miniaturas y la forma de onda (prioridad: está en la línea de tiempo).
    pub fn want_strip(&self, path: &Path) {
        let mut info = self.info.lock().unwrap();
        let e = info.entry(path.to_path_buf()).or_default();
        if !e.strip_requested {
            e.strip_requested = true;
            drop(info);
            Self::push(&self.strips, path);
        }
    }

    pub fn probe(&self, path: &Path) -> Option<Probe> {
        if let Some(p) = self.info.lock().unwrap().get(path).and_then(|i| i.probe.clone()) {
            return Some(p);
        }
        let p = media::probe(path).ok()?;
        self.info.lock().unwrap().entry(path.to_path_buf()).or_default().probe = Some(p.clone());
        Some(p)
    }
}

fn worker(info: Infos, queue: Queue, ctx: egui::Context, job: fn(&Path, &Infos, &egui::Context)) {
    let _mf = Mf::init();
    loop {
        let p = {
            let (q, cv) = &*queue;
            let mut q = q.lock().unwrap();
            while q.is_empty() {
                q = cv.wait(q).unwrap();
            }
            q.pop_front().unwrap()
        };
        job(&p, &info, &ctx);
        ctx.request_repaint();
    }
}

fn ensure_probe(p: &Path, info: &Mutex<HashMap<PathBuf, Info>>) -> Option<Probe> {
    if let Some(pr) = info.lock().unwrap().get(p).and_then(|i| i.probe.clone()) {
        return Some(pr);
    }
    match media::probe(p) {
        Ok(pr) => {
            info.lock().unwrap().entry(p.to_path_buf()).or_default().probe = Some(pr.clone());
            Some(pr)
        }
        Err(e) => {
            info.lock().unwrap().entry(p.to_path_buf()).or_default().error = Some(e.to_string());
            None
        }
    }
}

fn cover(p: &Path, info: &Infos, ctx: &egui::Context) {
    let Some(pr) = ensure_probe(p, info) else { return };
    if let Some(img) = cover_image(p, &pr) {
        let tex = ctx.load_texture(format!("cover:{}", p.display()), img, egui::TextureOptions::LINEAR);
        info.lock().unwrap().entry(p.to_path_buf()).or_default().cover = Some(tex);
    }
}

/// Portada: el fotograma clave anterior al segundo 1 (o a la mitad, si el clip es más corto), que sale de un
/// solo cuadro. Por CPU: para una imagen suelta, abrir el decodificador por CPU tarda unos 60 ms y por GPU 300.
pub(super) fn cover_image(p: &Path, pr: &Probe) -> Option<egui::ColorImage> {
    let (w, h) = fit(pr, 256);
    let mut v = Video::open_cpu(p, w, h).ok()?;
    v.key_frame_before((pr.duration / 2).min(10_000_000)).ok().flatten()
}

/// Formas de onda de un clip que no las tiene en la caché (los importados): decodifica todo el audio.
fn wave(p: &Path, info: &Infos, ctx: &egui::Context) {
    let kf = info.lock().unwrap().get(p).and_then(|e| e.keyframes.clone());
    let kf = kf.unwrap_or_else(|| media::keyframes(p).unwrap_or_default());
    let parts = ensure_probe(p, info).map_or(0, |pr| pr.parts.len());
    let mut waves = Vec::new();
    for sound in 0..=parts {
        waves.push(media::waveform(p, sound).unwrap_or_default());
        info.lock().unwrap().entry(p.to_path_buf()).or_default().waves.clone_from(&waves);
        ctx.request_repaint();
    }
    crate::clipcache::save(p, &waves, &kf);
}

/// Decodificadores de tira abiertos a la vez, como mucho: abrir uno tarda unos 300 ms, pero cada uno ocupa
/// memoria de video. Si hace falta otro, se cierra el que hace más que no se usa.
const OPEN_STRIPS: usize = 3;

/// Una tira en curso: qué miniaturas faltan y su decodificador (abierto mientras hace falta).
pub(super) struct Strip {
    path: PathBuf,
    plan: Vec<Thumb>,
    size: (u32, u32),
    done: Vec<bool>,
    next: usize,
    video: Option<Video>,
    used: u64,
}

impl Strip {
    pub(super) fn new(path: &Path, plan: Vec<Thumb>, pr: &Probe) -> Strip {
        let done = vec![false; plan.len()];
        Strip { path: path.to_path_buf(), plan, size: fit(pr, 160), done, next: 0, video: None, used: 0 }
    }

    /// La primera de `wanted` (las que la pantalla muestra vacías) que falte.
    fn urgent(&self, wanted: &[usize]) -> Option<usize> {
        wanted.iter().copied().find(|&i| i < self.done.len() && !self.done[i])
    }

    /// La siguiente que falte, en orden.
    pub(super) fn in_order(&mut self) -> Option<usize> {
        while self.next < self.done.len() && self.done[self.next] {
            self.next += 1;
        }
        (self.next < self.done.len()).then_some(self.next)
    }

    /// Saca la imagen de la miniatura `i`. Si sigue en el mismo tramo que la anterior, lee hacia adelante
    /// sin volver a buscar, así que recorrer la tira en orden decodifica cada cuadro una sola vez.
    pub(super) fn frame(&mut self, i: usize) -> Option<egui::ColorImage> {
        self.done[i] = true;
        if self.video.is_none() {
            match Video::open(&self.path, self.size.0, self.size.1, true) {
                Ok(v) => self.video = Some(v),
                Err(_) => {
                    // No se puede decodificar: no hay tira.
                    self.done.fill(true);
                    return None;
                }
            }
        }
        let t = &self.plan[i];
        self.video.as_mut()?.frame_ahead(t.at, t.key).ok().flatten()
    }
}

/// Arma la tira de un clip: el plan de miniaturas (con los fotogramas clave de la caché o del índice del
/// archivo, que salen enseguida) y, si la forma de onda no está en la caché, la pide a su fila.
fn start_strip(p: &Path, info: &Infos, waves: &Queue, ctx: &egui::Context) -> Option<Strip> {
    let pr = ensure_probe(p, info)?;
    let (waves_ready, kf) = match crate::clipcache::load(p) {
        Some((w, k)) => (Some(w), k),
        None => (None, media::keyframes(p).unwrap_or_default()),
    };
    let plan = strip_plan(pr.duration, &kf);
    {
        let mut i = info.lock().unwrap();
        let e = i.entry(p.to_path_buf()).or_default();
        e.keyframes = Some(kf);
        e.thumbs = plan.clone();
        match waves_ready {
            Some(w) => e.waves = w,
            None => Loader::push(waves, p),
        }
    }
    ctx.request_repaint();
    Some(Strip::new(p, plan, &pr))
}

/// Hilo de las tiras: atiende todas las que hay en la línea de tiempo a la vez. Primero las miniaturas que la
/// pantalla muestra vacías, de cualquier clip; cuando no falta ninguna, sigue en orden con la tira pedida
/// más recientemente.
fn strip_worker(info: Infos, queue: Queue, waves: Queue, ctx: egui::Context) {
    let _mf = Mf::init();
    let mut strips: Vec<Strip> = Vec::new();
    let mut tick = 0;
    loop {
        let new: Vec<PathBuf> = {
            let (q, cv) = &*queue;
            let mut q = q.lock().unwrap();
            while q.is_empty() && strips.is_empty() {
                q = cv.wait(q).unwrap();
            }
            q.drain(..).collect()
        };
        // La fila tiene lo más reciente adelante: se agregan de la más vieja a la más nueva, cada una primera.
        for p in new.into_iter().rev() {
            strips.retain(|s| s.path != p);
            if let Some(s) = start_strip(&p, &info, &waves, &ctx) {
                strips.insert(0, s);
            }
        }
        let urgent = {
            let i = info.lock().unwrap();
            strips.iter().enumerate().find_map(|(k, s)| Some((k, s.urgent(&i.get(&s.path)?.wanted)?)))
        };
        let Some((k, t)) = urgent.or_else(|| strips.iter_mut().enumerate().find_map(|(k, s)| Some((k, s.in_order()?)))) else {
            strips.clear();
            continue;
        };
        tick += 1;
        strips[k].used = tick;
        if strips[k].video.is_none() && strips.iter().filter(|s| s.video.is_some()).count() >= OPEN_STRIPS {
            if let Some(old) = strips.iter_mut().filter(|s| s.video.is_some()).min_by_key(|s| s.used) {
                old.video = None;
            }
        }
        let s = &mut strips[k];
        if let Some(img) = s.frame(t) {
            let at = s.plan[t].at;
            let tex = ctx.load_texture(format!("strip:{}:{at}", s.path.display()), img, egui::TextureOptions::LINEAR);
            // Si el archivo cambió mientras tanto, la tira es otra: esta imagen ya no va.
            if let Some(th) = info.lock().unwrap().get_mut(&s.path).and_then(|e| e.thumbs.get_mut(t)).filter(|th| th.at == at) {
                th.tex = Some(tex);
            }
            ctx.request_repaint();
        }
        // Las terminadas sueltan su decodificador.
        strips.retain(|s| s.done.contains(&false));
    }
}

/// Cuánto después de un fotograma clave se pide el cuadro: el índice del archivo da su tiempo redondeado
/// y sin el corrimiento de los cuadros B, y pedirlo justo encima podría hacer buscar desde el clave anterior.
const KEY_MARGIN: i64 = 500_000; // 50 ms

/// Las miniaturas que va a tener la tira: una por segundo (150 como mucho), cada una sobre el fotograma
/// clave más cercano si hay uno a menos de medio paso (así sale de un solo cuadro).
pub(super) fn strip_plan(duration: i64, keys: &[i64]) -> Vec<Thumb> {
    let step = (duration / 150).max(10_000_000);
    let mut plan: Vec<Thumb> = Vec::new();
    let mut t = 0;
    while t < duration {
        let prev = plan.last().map_or(i64::MIN, |p| p.at);
        let from = keys.partition_point(|&k| k <= t - step / 2);
        let near = keys[from..].iter().copied().take_while(|&k| k < t + step / 2).filter(|&k| k > prev).min_by_key(|&k| (k - t).abs());
        let at = near.map_or(t, |k| (k + KEY_MARGIN).min(duration - 1));
        // Sin índice de claves no se sabe hasta dónde conviene seguir leyendo: se busca cada vez.
        let key = keys[..keys.partition_point(|&k| k <= at)].last().copied().unwrap_or(at);
        plan.push(Thumb { at, key, tex: None });
        t += step;
    }
    plan
}

/// La miniatura que muestra un cuadro de la línea de tiempo que abarca `lo..=hi` del archivo: de las que caen
/// adentro, la más barata de sacar (y entre esas, la más cercana al centro); si el cuadro abarca menos que la
/// distancia entre miniaturas, la más cercana. Es siempre la misma llegue cuando llegue, así el cuadro queda
/// vacío hasta que está y después no cambia de imagen.
pub fn thumb_for(thumbs: &[Thumb], lo: i64, hi: i64) -> Option<usize> {
    let (a, b) = (thumbs.partition_point(|t| t.at < lo), thumbs.partition_point(|t| t.at <= hi));
    let c = (lo + hi) / 2;
    let dist = |i: usize| (thumbs[i].at - c).abs();
    if a < b {
        return (a..b).min_by_key(|&i| (thumbs[i].at - thumbs[i].key, dist(i)));
    }
    [a.checked_sub(1), Some(a)].into_iter().flatten().filter(|&i| i < thumbs.len()).min_by_key(|&i| dist(i))
}

fn fit(p: &Probe, w: u32) -> (u32, u32) {
    let w = w.min(p.width.max(2)) & !1;
    let h = ((w as u64 * p.height as u64 / p.width.max(1) as u64) as u32).max(2) & !1;
    (w, h)
}

// --- Lista de archivos ---------------------------------------------------------------

fn library_file() -> PathBuf {
    app_dir().join("library.json")
}

pub fn load_imported() -> Vec<PathBuf> {
    std::fs::read_to_string(library_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_imported(v: &[PathBuf]) {
    let _ = std::fs::create_dir_all(app_dir());
    let _ = std::fs::write(library_file(), serde_json::to_string_pretty(v).unwrap_or_default());
}

pub fn is_video(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Videos de `dir` que se muestran (los que todavía se están escribiendo, no: una exportación o una grabación en curso).
pub fn videos_in(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| is_video(p) && !p.to_string_lossy().contains("clippy-tmp"))
}

/// Las carpetas de adentro de la de los clips (`root`) y los videos que se ven: en la de los clips (`dir` None), los
/// suyos y los importados; dentro de una carpeta, los de ella. Los más nuevos primero.
pub fn scan(root: &Path, dir: Option<&Path>, imported: &[PathBuf]) -> (Vec<Folder>, Vec<Asset>) {
    let mut v: Vec<Asset> = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |p: PathBuf, imported: bool| {
        if seen.insert(p.clone()) {
            v.extend(asset(p, imported));
        }
    };
    for p in videos_in(dir.unwrap_or(root)) {
        add(p, false);
    }
    if dir.is_none() {
        for p in imported {
            add(p.clone(), true);
        }
    }
    let rd = std::fs::read_dir(root).into_iter().flatten().flatten();
    let mut folders: Vec<Folder> = rd
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| Folder { name: e.file_name().to_string_lossy().into_owned(), count: videos_in(&e.path()).count(), path: e.path() })
        .collect();
    folders.sort_by_key(|f| f.name.to_lowercase());
    (folders, v)
}

/// Día de `t` en la hora de la PC, contado desde el 1/1/1970: dos fechas del mismo día dan el mismo número.
pub fn local_day(t: SystemTime) -> i64 {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // FILETIME: de a 100 ns desde 1601.
    let since_1970 = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let ft = since_1970.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let ok = unsafe { FileTimeToSystemTime(&ft, &mut utc).is_ok() && SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok() };
    if !ok {
        return (since_1970.as_secs() / 86_400) as i64;
    }
    days_from_civil(local.wYear as i64, local.wMonth as i64, local.wDay as i64)
}

/// Días desde el 1/1/1970 de una fecha (algoritmo de Howard Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// (año, mes) de un día contado desde 1970 (al revés que `days_from_civil`).
fn civil_month(z: i64) -> (i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m)
}

/// Título del grupo de un video guardado el día `day`, visto el día `today`: "Today", "Yesterday",
/// "Last 7 days" y después el mes ("October 2026").
pub fn day_group(day: i64, today: i64) -> String {
    const MONTHS: [&str; 12] =
        ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    match today - day {
        ..=0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => "Last 7 days".into(),
        _ => {
            let (y, m) = civil_month(day);
            format!("{} {y}", MONTHS[(m - 1) as usize])
        }
    }
}

/// Deja los archivos en el portapapeles como los copia el Explorador: se pegan con Ctrl+V en Discord,
/// WhatsApp o una carpeta. `owner`: una ventana de este proceso (sin dueño, Windows no guarda nada).
pub fn copy_files(paths: &[PathBuf], owner: windows::Win32::Foundation::HWND) -> windows::core::Result<()> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, POINT};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::DROPFILES;
    // DROPFILES y atrás las rutas en UTF-16, cada una con su cero y un cero más al final.
    let mut names: Vec<u16> = paths.iter().flat_map(|p| p.as_os_str().encode_wide().chain([0])).collect();
    names.push(0);
    let head = std::mem::size_of::<DROPFILES>();
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, head + names.len() * 2)?;
        let ptr = GlobalLock(mem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(mem);
            return Err(windows::core::Error::from_win32());
        }
        let df = DROPFILES { pFiles: head as u32, pt: POINT::default(), fNC: false.into(), fWide: true.into() };
        std::ptr::write_unaligned(ptr as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(names.as_ptr() as *const u8, ptr.add(head), names.len() * 2);
        let _ = GlobalUnlock(mem);
        if let Err(e) = OpenClipboard(owner) {
            let _ = GlobalFree(mem);
            return Err(e);
        }
        let r = EmptyClipboard().and_then(|_| SetClipboardData(CF_HDROP.0 as u32, HANDLE(mem.0)));
        let _ = CloseClipboard();
        // Si Windows lo tomó, la memoria ya es suya.
        if r.is_err() {
            let _ = GlobalFree(mem);
        }
        r.map(|_| ())
    }
}

/// Repite `op` un rato si falla: el editor (o el que lee las miniaturas) puede tener el archivo abierto un
/// instante más.
fn retry<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut left = 20;
    loop {
        match op() {
            Err(_) if left > 0 => {
                left -= 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

/// Manda un archivo o una carpeta a la Papelera de reciclaje. Si ese disco no tiene Papelera, Windows avisa
/// antes de borrar para siempre.
pub fn recycle(p: &Path) -> std::io::Result<()> {
    use windows::Win32::UI::Shell::*;
    let from: Vec<u16> = p.as_os_str().encode_wide().chain([0, 0]).collect();
    retry(|| {
        let mut op = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: windows::core::PCWSTR(from.as_ptr()),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING).0 as u16,
            ..Default::default()
        };
        let r = unsafe { SHFileOperationW(&mut op) };
        if r == 0 && !op.fAnyOperationsAborted.as_bool() && !p.exists() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("couldn't send it to the Recycle Bin ({r})")))
        }
    })
}

/// Mueve un video a la carpeta `dir` (si ahí hay uno que se llama igual, le agrega un número). Su caché se va con
/// él. Devuelve dónde quedó.
pub fn move_into(p: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut to = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while to.exists() {
        to = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    let cache = crate::clipcache::cache_file(p);
    retry(|| std::fs::rename(p, &to))?;
    let _ = std::fs::rename(cache, crate::clipcache::cache_file(&to));
    Ok(to)
}

/// Le cambia el nombre a una carpeta (`from` -> `to`); las cachés de sus videos se van con ellos. Devuelve dónde
/// quedó cada video.
pub fn rename_folder(from: &Path, to: &Path) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    let videos: Vec<(PathBuf, PathBuf)> = videos_in(from).map(|p| {
        let c = crate::clipcache::cache_file(&p);
        (p, c)
    }).collect();
    retry(|| std::fs::rename(from, to))?;
    Ok(videos
        .into_iter()
        .map(|(p, cache)| {
            let new = to.join(p.file_name().unwrap_or_default());
            let _ = std::fs::rename(cache, crate::clipcache::cache_file(&new));
            (p, new)
        })
        .collect())
}

/// Un nombre de carpeta que Windows acepta: sin caracteres prohibidos, puntos o espacios al final ni nombres
/// reservados.
pub fn folder_name_ok(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && !n.ends_with('.') && !n.chars().any(|c| BAD_NAME.contains(c) || c.is_control()) && !reserved(n)
}

/// `name` como nombre de archivo o carpeta que Windows acepta: los caracteres prohibidos pasan a "_", se sacan
/// los espacios y puntos de los bordes, se corta en `NAME_MAX` caracteres y a los nombres reservados ("CON",
/// "NUL.mp4") se les suma "_" antes del primer punto. Puede quedar vacío.
pub fn clean_name(name: &str) -> String {
    let edge = |c: char| c == '.' || c.is_whitespace();
    let s: String = name.chars().map(|c| if BAD_NAME.contains(c) || c.is_control() { '_' } else { c }).collect();
    let mut s: String = s.trim_matches(edge).chars().take(NAME_MAX).collect();
    s.truncate(s.trim_end_matches(edge).len());
    if reserved(&s) {
        // Antes de la extensión: "NUL_.mp4" ya no es reservado, "NUL.mp4_" sí.
        s.insert(s.find('.').unwrap_or(s.len()), '_');
    }
    s
}

/// Windows reserva estos nombres para dispositivos, con o sin extensión: "CON", "nul.mp4", "COM1".
fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |prefix: &str| stem.strip_prefix(prefix).is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit());
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT")
}

/// Caracteres que Windows no deja usar en un nombre de archivo o carpeta.
const BAD_NAME: &str = "<>:\"/\\|?*";
/// Largo máximo de un nombre: deja lugar a la carpeta de clips, " (2).mp4" y los 260 caracteres de una ruta.
const NAME_MAX: usize = 80;

/// Cómo se llama un clip sin juego ("Clippy 3.mp4").
const NO_GAME: &str = "Clippy";

/// Carpeta, dentro de la del juego, donde van los clips que salen del editor: así no se mezclan con las grabaciones.
pub const EDITED_DIR: &str = "editados";

/// Nombre (sin extensión) del próximo clip de `game` en `dir`: el juego y un número que sigue al más alto que ya
/// hay ahí, "VALORANT 4" después de "VALORANT 3". Sin juego, "Clippy 4".
pub fn next_stem(dir: &Path, game: Option<&str>) -> String {
    let who = game.map(clean_name).filter(|g| !g.is_empty()).unwrap_or_else(|| NO_GAME.into());
    let prefix = format!("{} ", who.to_lowercase());
    let last = videos_in(dir)
        .filter_map(|p| {
            let stem = p.file_stem()?.to_string_lossy().to_lowercase();
            stem.strip_prefix(&prefix)?.parse::<u32>().ok()
        })
        .max()
        .unwrap_or(0);
    format!("{who} {}", last + 1)
}

/// Dónde va lo que se edita a partir de `src` y de qué juego es: la carpeta `editados` dentro de la del juego (la
/// que tiene el clip dentro de `root`, la de los clips), o dentro de `root` si el clip no es de ningún juego.
pub fn edited_target(root: &Path, src: &Path) -> (PathBuf, Option<String>) {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let mut dir = src.parent().unwrap_or(root);
    if dir.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(EDITED_DIR)) {
        dir = dir.parent().unwrap_or(root);
    }
    let game = dir.parent().filter(|up| norm(up) == norm(root)).and_then(|_| dir.file_name()).map(|n| n.to_string_lossy().into_owned());
    match game {
        Some(_) => (dir.join(EDITED_DIR), game),
        None => (root.join(EDITED_DIR), None),
    }
}

/// Título de un clip a partir de su nombre: "VALORANT_2026-11-15_23-38-30" -> "VALORANT · 11/15 · 23:38:30". El
/// juego no se repite si el clip está en la carpeta con su nombre, ni sale en los clips sin juego. Otros nombres
/// quedan como están.
pub fn pretty_name(p: &Path) -> String {
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let parts: Vec<&str> = stem.split('_').collect();
    let digits = |x: &str, groups: usize| {
        let g: Vec<&str> = x.split('-').collect();
        g.len() == groups && g.iter().all(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
    };
    // La fecha y la hora van juntas ("2026-11-15", "23-38-30"); lo de antes es el juego y lo de después, el número.
    let Some(at) = (1..parts.len().saturating_sub(1)).rev().find(|&i| digits(parts[i], 3) && digits(parts[i + 1], 3)) else {
        return stem;
    };
    let (date, time): (Vec<&str>, Vec<&str>) = (parts[at].split('-').collect(), parts[at + 1].split('-').collect());
    let mut title = format!("{}/{} · {}", date[1], date[2], time.join(":"));
    let who = parts[..at].join(" ");
    let folder = p.parent().and_then(|d| d.file_name()).map(|d| d.to_string_lossy().replace('_', " "));
    if who != NO_GAME && folder.as_deref() != Some(who.as_str()) {
        title = format!("{who} · {title}");
    }
    let extra = &parts[at + 2..];
    if !extra.is_empty() {
        title = format!("{title} ({})", extra.join(" "));
    }
    title
}
