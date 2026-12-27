//! Escribe el clip a MP4. Video y audio ya vienen comprimidos (el audio lo comprime `track` mientras se graba): se copian tal
//! cual, sin recodificar. Es el mismo archivo que deja una grabación larga (`mp4::Writer`), con la misma forma.

use std::path::PathBuf;

use anyhow::Result;

use super::encoder::Packet;
use super::track::{self, Stem};
use crate::clipcache::Wave;
use crate::mp4;

pub struct Job {
    pub path: PathBuf,
    pub video: mp4::Video,
    pub packets: Vec<Packet>,
    pub base: i64,
    pub frame_dur: i64,
    /// Las pistas de audio, primero la mezcla.
    pub audio: Vec<(Stem, track::Clip)>,
}

pub fn write(job: Job) -> Result<PathBuf> {
    let kept = write_inner(&job).inspect_err(|_| {
        let _ = std::fs::remove_file(&job.path);
    })?;
    // Formas de onda y fotogramas clave listos para el editor (así abre el clip al instante).
    let kf: Vec<i64> = job.packets.iter().filter(|p| p.key).map(|p| p.pts - job.base).collect();
    let waves: Vec<Wave> = job.audio.into_iter().filter(|(s, _)| kept.iter().any(|k| k == s.name())).map(|(_, c)| c.wave).collect();
    crate::clipcache::save(&job.path, &waves, &kf);
    Ok(job.path)
}

/// Devuelve los nombres de las pistas de audio que quedaron.
fn write_inner(job: &Job) -> Result<Vec<String>> {
    if let Some(d) = job.path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let names: Vec<&str> = job.audio.iter().map(|(s, _)| s.name()).collect();
    let mut w = mp4::Writer::create(&job.path, &job.video, &names)?;
    let mut sound: Vec<_> = job.audio.iter().map(|(_, c)| c.packets.iter().peekable()).collect();
    let mut end = job.base;
    // Intercalado: antes de cada cuadro, el audio que empieza antes que él.
    for p in &job.packets {
        for (i, s) in sound.iter_mut().enumerate() {
            while let Some(a) = s.next_if(|a| a.pts < p.pts) {
                w.audio(i, &a.data, a.pts - job.base);
            }
        }
        w.video(&p.data, p.pts - job.base, p.key)?;
        end = p.pts + job.frame_dur;
    }
    for (i, s) in sound.into_iter().enumerate() {
        s.for_each(|a| w.audio(i, &a.data, a.pts - job.base));
    }
    w.finish(end - job.base)
}
