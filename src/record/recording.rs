//! La grabación larga: todo lo que pasa entre que se pide empezar y parar, en un solo archivo.
//!
//! Se escribe con los mismos paquetes que van al buffer de los clips: grabar no comprime nada de nuevo. El archivo lo escribe
//! otro hilo, así un disco lento no frena la captura, y va de a partes (ver `mp4`): si se corta la luz o se cae Clippy, `recover`
//! lo cierra la próxima vez.

use std::io::ErrorKind;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use windows::core::HSTRING;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

use super::encoder::{Encoder, Packet};
use super::recorder::{Event, Notify};
use super::track::{self, Stem, Track};
use crate::editor::library::next_stem;
use crate::log::log;
use crate::mf::Mf;
use crate::mp4;

/// Lo que separa, en el nombre de un archivo sin terminar, cómo se va a llamar de cuándo empezó. Con "clippy-tmp" la biblioteca
/// no lo muestra.
const UNFINISHED: &str = ".clippy-tmp-rec-";

/// Cada cuánto se obliga a Windows a pasar al disco lo escrito: es lo más que se pierde si se corta la luz.
const SYNC: Duration = Duration::from_secs(10);
/// Con menos lugar que esto en el disco se para sola: tiene que entrar el índice del archivo, y Windows necesita aire.
const MIN_FREE: u64 = 1 << 30;
/// Lo más que puede esperar en memoria para ir al disco (bytes).
const MAX_QUEUE: usize = 512 << 20;
/// Sin nada nuevo por este tiempo, el hilo de grabación está colgado: se cierra el archivo con lo que hay.
const IDLE: Duration = Duration::from_secs(10);
/// Un hueco más largo que esto (la PC se suspendió) corta el archivo y sigue en otro (100 ns).
const GAP: i64 = 100_000_000;

enum Msg {
    Video(Packet),
    /// De qué pista (lugar en `Open::sound`).
    Audio(usize, Packet),
    /// Se terminó: el sonido que falta de cada pista y, si se paró sola, por qué.
    End { tail: Vec<Option<track::Clip>>, why: Option<String> },
}

/// Lo que comparten la grabadora y el hilo que escribe.
#[derive(Default)]
struct Shared {
    /// Bytes de video que esperan para ir al disco.
    queued: AtomicUsize,
    /// No se puede escribir más: no hay que seguir en otro archivo.
    broken: AtomicBool,
}

/// El archivo que se está escribiendo.
struct Open {
    tx: Sender<Msg>,
    shared: Arc<Shared>,
    /// El último cuadro que se le pasó (100 ns de la sesión).
    last: i64,
    /// Las pistas de sonido del archivo y desde cuándo falta pasarle cada una.
    sound: Vec<(Stem, i64)>,
    frame_dur: i64,
}

/// La grabación larga. Vive más que una sesión de captura: si la captura vuelve a empezar, sigue en otro archivo.
pub struct Recording {
    wanted: bool,
    /// Ya se avisó que empezó.
    announced: bool,
    file: Option<Open>,
    /// Lo anterior a esto ya quedó en otro archivo (100 ns de la sesión).
    from: i64,
    /// Los hilos que escriben: se los espera antes de cerrar Clippy.
    writers: Vec<JoinHandle<()>>,
    notify: Notify,
}

impl Recording {
    pub fn new(wanted: bool, notify: Notify) -> Self {
        Self { wanted, announced: false, file: None, from: i64::MIN, writers: Vec::new(), notify }
    }

    /// Hay que grabar (aunque el archivo todavía no haya empezado).
    pub fn wanted(&self) -> bool {
        self.wanted
    }

    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    pub fn start(&mut self) {
        if !self.wanted {
            (self.wanted, self.announced) = (true, false);
        }
    }

    /// Termina la grabación. `tail`: el tramo que se le pide de una pista, que todavía no se le pasó.
    pub fn stop(&mut self, tail: impl Fn(Stem, i64, i64) -> Option<track::Clip>) {
        self.wanted = false;
        let tail = self.file.iter().flat_map(|f| f.sound.iter().map(|&(s, from)| tail(s, from, f.last + f.frame_dur))).collect();
        self.close(tail, None);
    }

    /// La captura vuelve a empezar: lo que sigue va en otro archivo, con otro reloj.
    pub fn cut(&mut self) {
        self.close(Vec::new(), None);
        self.from = i64::MIN;
    }

    /// Corta el archivo acá; lo que sigue va en otro.
    fn split(&mut self) {
        if let Some(f) = &self.file {
            self.from = f.last + 1;
        }
        self.close(Vec::new(), None);
    }

    fn close(&mut self, tail: Vec<Option<track::Clip>>, why: Option<String>) {
        if let Some(f) = self.file.take() {
            let _ = f.tx.send(Msg::End { tail, why });
        }
    }

    /// Le pasa cuadros en orden, abriendo el archivo en el primero que sea clave. `sound`: qué pistas de audio lleva. `place`: en qué carpeta va y cómo se llama.
    /// Devuelve si recién ahora empezó a grabar.
    pub fn video(&mut self, packets: impl Iterator<Item = Packet>, enc: &Encoder, sound: &[Stem], place: impl Fn() -> (PathBuf, String)) -> bool {
        let mut began = false;
        for p in packets.filter(|p| p.pts >= self.from).collect::<Vec<_>>() {
            if self.file.as_ref().is_some_and(|f| p.pts - f.last > GAP) {
                log("grabación: hubo un hueco largo, sigue en otro archivo");
                self.split();
            }
            if self.file.is_none() {
                if !self.wanted || !p.key {
                    continue;
                }
                let Some(video) = enc.video() else { continue };
                self.open(video, p.pts, 10_000_000 / enc.fps as i64, sound, place());
                began |= !std::mem::replace(&mut self.announced, true);
            }
            self.send(p);
        }
        if began {
            (self.notify)(Event::RecordStarted);
        }
        began
    }

    fn send(&mut self, p: Packet) {
        let Some(f) = &mut self.file else { return };
        f.last = p.pts;
        let queued = f.shared.queued.fetch_add(p.data.len(), Relaxed);
        let gone = f.tx.send(Msg::Video(p)).is_err();
        if f.shared.broken.load(Relaxed) {
            // El hilo que escribe ya avisó por qué.
            (self.wanted, self.file) = (false, None);
        } else if gone {
            self.split();
        } else if queued > MAX_QUEUE {
            self.wanted = false;
            self.close(Vec::new(), Some("The disk can't keep up with the recording. Try a lower quality or a faster disk.".into()));
        }
    }

    /// Le pasa el sonido que las pistas ya comprimieron.
    pub fn audio(&mut self, tracks: &[(Stem, Track)]) {
        let Some(f) = &mut self.file else { return };
        for (i, (stem, from)) in f.sound.iter_mut().enumerate() {
            let Some((_, t)) = tracks.iter().find(|(s, _)| s == stem) else { continue };
            for p in t.since(*from) {
                *from = p.pts + 1;
                let _ = f.tx.send(Msg::Audio(i, p.clone()));
            }
        }
    }

    fn open(&mut self, video: mp4::Video, base: i64, frame_dur: i64, sound: &[Stem], (dir, label): (PathBuf, String)) {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let job = Job { video, base, frame_dur, sound: sound.to_vec(), dir, label };
        let (s, notify) = (shared.clone(), self.notify.clone());
        self.writers.retain(|w| !w.is_finished());
        self.writers.push(std::thread::spawn(move || {
            notify(match job.run(&rx, &s) {
                Ok((path, stopped)) => {
                    log(&format!("grabación guardada: {}", path.display()));
                    Event::Recorded { path, stopped }
                }
                Err(e) => {
                    s.broken.store(true, Relaxed);
                    log(&format!("no se pudo grabar: {e:?}"));
                    Event::RecordFailed(e.to_string())
                }
            })
        }));
        self.file = Some(Open { tx, shared, last: base, sound: sound.iter().map(|&s| (s, base)).collect(), frame_dur });
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.close(Vec::new(), None);
        for w in self.writers.drain(..) {
            let _ = w.join();
        }
    }
}

/// Lo que escribe el otro hilo.
struct Job {
    video: mp4::Video,
    base: i64,
    frame_dur: i64,
    sound: Vec<Stem>,
    dir: PathBuf,
    /// Cómo se llama, sin el número: "VALORANT recording".
    label: String,
}

impl Job {
    /// Escribe hasta que se termina. Devuelve dónde quedó y, si se paró sola, por qué.
    fn run(&self, rx: &Receiver<Msg>, shared: &Shared) -> Result<(PathBuf, Option<String>)> {
        let write_error = |e: std::io::Error| anyhow::anyhow!("Couldn't write in {}: {e}", self.dir.display());
        std::fs::create_dir_all(&self.dir).map_err(write_error)?;
        if low_space(&self.dir) {
            anyhow::bail!("{NO_SPACE}");
        }
        let started = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let tmp = self.dir.join(format!("{}{UNFINISHED}{started}.mp4", self.label));
        let names: Vec<&str> = self.sound.iter().map(|s| s.name()).collect();
        let mut w = mp4::Writer::create(&tmp, &self.video, &names)?;
        log(&format!("grabación: empieza {} ({}x{} {})", tmp.display(), self.video.width, self.video.height, self.video.codec.label()));
        let mut next_sync = Instant::now() + SYNC;
        let mut end = 0;
        let stopped = loop {
            match rx.recv_timeout(IDLE) {
                Ok(Msg::Video(p)) => {
                    shared.queued.fetch_sub(p.data.len(), Relaxed);
                    let t = p.pts - self.base;
                    end = t + self.frame_dur;
                    match w.video(&p.data, t, p.key) {
                        Ok(true) if Instant::now() >= next_sync => {
                            next_sync = Instant::now() + SYNC;
                            if let Err(e) = w.sync() {
                                log(&format!("grabación: no se pudo pasar al disco: {e}"));
                            }
                            if low_space(&self.dir) {
                                break Some(NO_SPACE.into());
                            }
                        }
                        Ok(_) => {}
                        Err(e) => break Some(format!("Couldn't keep writing the video: {e}")),
                    }
                }
                Ok(Msg::Audio(i, p)) => w.audio(i, &p.data, p.pts - self.base),
                Ok(Msg::End { tail, why }) => {
                    let _mf = Mf::init();
                    for (i, tail) in tail.into_iter().enumerate() {
                        for p in tail.and_then(track::Clip::complete).iter().flat_map(|c| &c.packets) {
                            w.audio(i, &p.data, p.pts - self.base);
                        }
                    }
                    break why;
                }
                Err(RecvTimeoutError::Timeout) => {
                    log("grabación: no llega nada para escribir, se cierra el archivo");
                    break None;
                }
                Err(RecvTimeoutError::Disconnected) => break None,
            }
        };
        shared.broken.store(stopped.is_some(), Relaxed);
        w.finish(end)?;
        Ok((name(&tmp)?, stopped))
    }
}

const NO_SPACE: &str = "The disk is almost full. Free up some space or pick another folder.";

fn low_space(dir: &Path) -> bool {
    free_space(dir).is_some_and(|b| b < MIN_FREE)
}

/// Lugar libre (bytes) en el disco de `dir`, o de la carpeta de más arriba que exista.
pub fn free_space(dir: &Path) -> Option<u64> {
    let dir = dir.ancestors().find(|d| d.is_dir())?;
    let mut free = 0;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir), Some(&mut free), None, None).ok()? };
    Some(free)
}

/// Le pone a una grabación terminada su nombre y el número que sigue.
fn name(tmp: &Path) -> std::io::Result<PathBuf> {
    let dir = tmp.parent().unwrap_or(Path::new(""));
    let file = tmp.file_name().unwrap_or_default().to_string_lossy();
    let label = file.split(UNFINISHED).next().unwrap_or_default();
    let path = dir.join(format!("{}.mp4", next_stem(dir, Some(label))));
    std::fs::rename(tmp, &path)?;
    Ok(path)
}

/// Cierra las grabaciones que quedaron a medias en la carpeta de los clips y en las de adentro (se cortó la luz, se cerró Clippy
/// de golpe). Devuelve las recuperadas.
pub fn recover(root: &Path) -> Vec<PathBuf> {
    let list = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let mut files = list(root);
    let inside: Vec<_> = files.iter().filter(|p| p.is_dir()).flat_map(|d| list(d)).collect();
    files.extend(inside);
    let mut done = Vec::new();
    for tmp in files.into_iter().filter(|p| p.is_file() && p.to_string_lossy().contains(UNFINISHED)) {
        // Sin compartirla: si otro la está escribiendo, no se la toca.
        let r = match std::fs::File::options().read(true).write(true).share_mode(0).open(&tmp) {
            Ok(f) => mp4::repair(f),
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => Err(e.into()),
        };
        match r {
            Ok(true) => match name(&tmp) {
                Ok(p) => {
                    log(&format!("grabación recuperada: {}", p.display()));
                    done.push(p);
                }
                Err(e) => log(&format!("no se pudo cambiar el nombre de {}: {e}", tmp.display())),
            },
            Ok(false) => {
                log(&format!("grabación cortada antes del primer segundo: se borra {}", tmp.display()));
                let _ = std::fs::remove_file(&tmp);
            }
            Err(e) => log(&format!("no se pudo recuperar {}: {e:?}", tmp.display())),
        }
    }
    done
}
