//! El formato MP4: leer sus cajas y escribir una grabación larga de a partes.
//!
//! Un MP4 común lleva el índice (`moov`) al final: si el programa se corta antes de escribirlo, el archivo no se abre. Una
//! grabación se escribe por partes de un segundo, cada una con su propio índice (`moof`), y al terminar se agrega el índice
//! entero y las partes quedan adentro de una sola caja de datos: es un MP4 común, sin volver a copiar el video. Si se corta
//! antes, `repair` arma ese índice con las partes que llegaron al disco. Es lo mismo que hace OBS ("Hybrid MP4").

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{anyhow, bail, Result};

use crate::config::Codec;
use crate::mf::{AAC_BYTES_PER_SECOND, RATE};

// --- Leer ----------------------------------------------------------------------------

pub fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Las cajas de `b`: tipo y contenido.
pub fn boxes(mut b: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        if b.len() < 8 {
            return None;
        }
        let size = u32::from_be_bytes(b[..4].try_into().ok()?) as usize;
        let typ: [u8; 4] = b[4..8].try_into().ok()?;
        let (hdr, size) = if size == 1 {
            (16, u64::from_be_bytes(b.get(8..16)?.try_into().ok()?) as usize)
        } else if size == 0 {
            (8, b.len())
        } else {
            (8, size)
        };
        if size < hdr || size > b.len() {
            return None;
        }
        let body = &b[hdr..size];
        b = &b[size..];
        Some((typ, body))
    })
}

pub fn child<'a>(b: &'a [u8], typ: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(b).find(|(t, _)| t == typ).map(|(_, body)| body)
}

/// Una caja de primer nivel de un archivo: tipo, dónde empieza, cuánto ocupa el encabezado y cuánto toda la caja.
struct Top {
    typ: [u8; 4],
    at: u64,
    header: u64,
    size: u64,
}

impl Top {
    /// La que empieza en `at`, si está entera antes de `len`.
    fn read(f: &mut File, at: u64, len: u64) -> Option<Top> {
        if at + 8 > len {
            return None;
        }
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let (mut header, mut size) = (8, be32(&h, 0)? as u64);
        if size == 1 {
            f.read_exact(&mut h[8..]).ok()?;
            (header, size) = (16, be64(&h, 8)?);
        } else if size == 0 {
            size = len - at;
        }
        (size >= header && size <= len - at).then(|| Top { typ: [h[4], h[5], h[6], h[7]], at, header, size })
    }

    fn body(&self, f: &mut File) -> Option<Vec<u8>> {
        f.seek(SeekFrom::Start(self.at + self.header)).ok()?;
        let mut b = vec![0u8; (self.size - self.header) as usize];
        f.read_exact(&mut b).ok()?;
        Some(b)
    }
}

/// El contenido del índice (`moov`) de un archivo, sin leer los datos de video.
pub fn read_moov(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut at = 0;
    loop {
        let b = Top::read(&mut f, at, len)?;
        if &b.typ == b"moov" {
            return b.body(&mut f);
        }
        at += b.size;
    }
}

// --- Escribir ------------------------------------------------------------------------

/// Unidades de tiempo por segundo del archivo y de la pista de video (la de audio usa sus muestras).
const MOVIE_SCALE: u32 = 1000;
const VIDEO_SCALE: u32 = 90_000;
/// La caja vacía que se deja al principio: al terminar pasa a ser el encabezado de la caja con todas las partes.
const HOLE: u64 = 16;
/// Marcas de un cuadro que se puede decodificar solo y de uno que necesita los anteriores.
const SYNC: u32 = 0x0200_0000;
const NOT_SYNC: u32 = 0x0101_0000;

/// Una caja: lo que escriba `f`, con su tamaño adelante.
fn boxed(out: &mut Vec<u8>, typ: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let at = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(typ);
    f(out);
    let size = (out.len() - at) as u32;
    out[at..at + 4].copy_from_slice(&size.to_be_bytes());
}

/// Una caja con versión y marcas.
fn full(out: &mut Vec<u8>, typ: &[u8; 4], version: u8, flags: u32, f: impl FnOnce(&mut Vec<u8>)) {
    boxed(out, typ, |o| {
        put32(o, (version as u32) << 24 | flags);
        f(o)
    });
}

fn put16(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn put32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn put64(o: &mut Vec<u8>, v: u64) {
    o.extend_from_slice(&v.to_be_bytes());
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// Lo que dura un paquete AAC, en muestras, y uno en silencio (estéreo): tapa los huecos del sonido.
const AAC: u32 = 1024;
pub const SILENCE: [u8; 9] = [0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80];

/// Cómo se llama en el archivo la pista con todo el sonido junto. Las que siguen son lo mismo por separado.
pub const MIX: &str = "Mix";

/// Una muestra (un cuadro de video o un paquete de audio) de la parte que se está armando.
struct Sample {
    size: u32,
    /// Cuánto dura, en unidades de su pista.
    dur: u32,
    key: bool,
}

/// Una pista y el índice de lo que ya se escribió.
struct Track {
    video: bool,
    name: String,
    scale: u32,
    /// Tamaño del video (0 en la de audio).
    size: (u32, u32),
    /// La caja `stsd` entera: con qué formato está comprimida.
    stsd: Vec<u8>,
    sizes: Vec<u32>,
    /// Duraciones iguales seguidas: (cuántas, duración).
    durations: Vec<(u32, u32)>,
    /// Números (desde 1) de los cuadros clave.
    keys: Vec<u32>,
    /// Dónde está cada tramo de muestras seguidas y cuántas tiene.
    chunks: Vec<(u64, u32)>,
    /// Hasta dónde llega, en unidades de la pista.
    end: u64,
}

impl Track {
    fn new(video: bool, name: String, scale: u32, size: (u32, u32), stsd: Vec<u8>) -> Self {
        Self { video, name, scale, size, stsd, sizes: Vec::new(), durations: Vec::new(), keys: Vec::new(), chunks: Vec::new(), end: 0 }
    }

    /// Suma al índice un tramo de muestras que quedó en `at`.
    fn add(&mut self, at: u64, samples: &[Sample]) {
        if samples.is_empty() {
            return;
        }
        self.chunks.push((at, samples.len() as u32));
        for s in samples {
            self.sizes.push(s.size);
            if s.key {
                self.keys.push(self.sizes.len() as u32);
            }
            match self.durations.last_mut() {
                Some((n, d)) if *d == s.dur => *n += 1,
                _ => self.durations.push((1, s.dur)),
            }
            self.end += s.dur as u64;
        }
    }

    /// Una de las pistas separadas (ver `MIX`).
    fn is_part(&self) -> bool {
        !self.video && self.name != MIX
    }

    /// Suena algo en algún momento.
    fn sounds(&self) -> bool {
        self.sizes.iter().any(|&s| s != SILENCE.len() as u32)
    }

    fn movie_time(&self) -> u64 {
        self.end * MOVIE_SCALE as u64 / self.scale as u64
    }

    /// La caja `trak` (con las tablas vacías mientras no se escribió nada). `on`: es una de las que tienen que sonar o verse.
    fn write(&self, o: &mut Vec<u8>, id: u32, on: bool) {
        // Con más de 32 bits de duración (13 horas de video) las cajas de tiempo van en su versión de 64.
        let times = |o: &mut Vec<u8>, long: bool, middle: &[u32], d: u64| {
            let zero = if long { 16 } else { 8 };
            o.extend(std::iter::repeat_n(0, zero));
            middle.iter().for_each(|&v| put32(o, v));
            if long {
                put64(o, d);
            } else {
                put32(o, d as u32);
            }
        };
        boxed(o, b"trak", |o| {
            let d = self.movie_time();
            let long = d > u32::MAX as u64;
            // Parte de la película (2) y prendida (1).
            full(o, b"tkhd", long as u8, 2 + on as u32, |o| {
                times(o, long, &[id, 0], d);
                [0, 0].iter().for_each(|&v| put32(o, v));
                // Capa, grupo (las de audio son una u otra, no todas a la vez), volumen.
                [0, !self.video as u16, if self.video { 0 } else { 0x0100 }, 0].iter().for_each(|&v| put16(o, v));
                MATRIX.iter().for_each(|&v| put32(o, v));
                put32(o, self.size.0 << 16);
                put32(o, self.size.1 << 16);
            });
            boxed(o, b"mdia", |o| {
                let long = self.end > u32::MAX as u64;
                full(o, b"mdhd", long as u8, 0, |o| {
                    times(o, long, &[self.scale], self.end);
                    // Idioma "und" (sin definir).
                    put32(o, 0x55C4_0000);
                });
                full(o, b"hdlr", 0, 0, |o| {
                    put32(o, 0);
                    o.extend_from_slice(if self.video { b"vide" } else { b"soun" });
                    [0, 0, 0].iter().for_each(|&v| put32(o, v));
                    o.extend_from_slice(self.name.as_bytes());
                    o.push(0);
                });
                boxed(o, b"minf", |o| {
                    if self.video {
                        full(o, b"vmhd", 0, 1, |o| put64(o, 0));
                    } else {
                        full(o, b"smhd", 0, 0, |o| put32(o, 0));
                    }
                    boxed(o, b"dinf", |o| {
                        full(o, b"dref", 0, 0, |o| {
                            put32(o, 1);
                            // 1: los datos están en este mismo archivo.
                            full(o, b"url ", 0, 1, |_| {});
                        });
                    });
                    boxed(o, b"stbl", |o| self.tables(o));
                });
            });
        });
    }

    fn tables(&self, o: &mut Vec<u8>) {
        o.extend_from_slice(&self.stsd);
        full(o, b"stts", 0, 0, |o| {
            put32(o, self.durations.len() as u32);
            for &(n, d) in &self.durations {
                put32(o, n);
                put32(o, d);
            }
        });
        if self.video {
            full(o, b"stss", 0, 0, |o| {
                put32(o, self.keys.len() as u32);
                self.keys.iter().for_each(|&k| put32(o, k));
            });
        }
        full(o, b"stsc", 0, 0, |o| {
            // Solo donde cambia la cantidad: (primer tramo, muestras por tramo, formato).
            let first: Vec<(usize, u32)> =
                (0..self.chunks.len()).filter(|&i| i == 0 || self.chunks[i].1 != self.chunks[i - 1].1).map(|i| (i, self.chunks[i].1)).collect();
            put32(o, first.len() as u32);
            for (i, n) in first {
                put32(o, i as u32 + 1);
                put32(o, n);
                put32(o, 1);
            }
        });
        full(o, b"stsz", 0, 0, |o| {
            put32(o, 0);
            put32(o, self.sizes.len() as u32);
            self.sizes.iter().for_each(|&s| put32(o, s));
        });
        let long = self.chunks.last().is_some_and(|c| c.0 > u32::MAX as u64);
        full(o, if long { b"co64" } else { b"stco" }, 0, 0, |o| {
            put32(o, self.chunks.len() as u32);
            for &(at, _) in &self.chunks {
                if long {
                    put64(o, at);
                } else {
                    put32(o, at as u32);
                }
            }
        });
    }
}

/// Los nombres de las pistas de audio de un archivo, en orden.
pub fn audio_names(path: &Path) -> Vec<String> {
    let moov = read_moov(path).unwrap_or_default();
    boxes(&moov).filter(|(t, _)| t == b"trak").filter_map(|(_, trak)| handler(trak)).filter(|(video, _)| !video).map(|(_, name)| name).collect()
}

/// Si una pista es de video, y su nombre. None si no es de video ni de audio.
fn handler(trak: &[u8]) -> Option<(bool, String)> {
    let h = child(child(trak, b"mdia")?, b"hdlr")?;
    let video = match h.get(8..12)? {
        b"vide" => true,
        b"soun" => false,
        _ => return None,
    };
    let name = h.get(24..)?.split(|&b| b == 0).next()?;
    Some((video, String::from_utf8_lossy(name).into_owned()))
}

/// El índice del archivo. `parts`: el del principio, que avisa que los datos vienen en partes.
fn moov(tracks: &[Track], parts: bool) -> Vec<u8> {
    // Casi todos los programas hacen sonar la primera pista de audio, pero los de Windows, la última: con pistas separadas la
    // mezcla figura en las dos puntas. Es la misma, sin copiar sus datos.
    let last = tracks.iter().find(|t| !t.video && !t.is_part()).filter(|_| !parts && tracks.iter().any(Track::is_part));
    let mut o = Vec::new();
    boxed(&mut o, b"moov", |o| {
        let d = tracks.iter().map(Track::movie_time).max().unwrap_or(0);
        full(o, b"mvhd", 1, 0, |o| {
            put64(o, 0);
            put64(o, 0);
            put32(o, MOVIE_SCALE);
            put64(o, d);
            // Velocidad 1, volumen 1.
            put32(o, 0x0001_0000);
            put16(o, 0x0100);
            o.extend_from_slice(&[0; 10]);
            MATRIX.iter().for_each(|&v| put32(o, v));
            o.extend_from_slice(&[0; 24]);
            put32(o, tracks.len() as u32 + 2);
        });
        for (i, t) in tracks.iter().chain(last).enumerate() {
            t.write(o, i as u32 + 1, !t.is_part() && i < tracks.len());
        }
        if parts {
            boxed(o, b"mvex", |o| {
                for i in 0..tracks.len() as u32 {
                    full(o, b"trex", 0, 0, |o| [i + 1, 1, 0, 0, 0].iter().for_each(|&v| put32(o, v)));
                }
            });
        }
    });
    o
}

/// Cómo está comprimido el video de una grabación.
pub struct Video {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// SPS y PPS (y VPS en H.265), con códigos de inicio.
    pub headers: Vec<u8>,
}

impl Video {
    fn stsd(&self) -> Result<Vec<u8>> {
        let all = nals(&self.headers);
        let of = |t: u8| all.iter().copied().filter(|n| nal_type(n, self.codec) == t).collect::<Vec<_>>();
        let mut config = Vec::new();
        let (entry, name) = match self.codec {
            Codec::H264 => {
                let (sps, pps) = (of(7), of(8));
                let Some(s) = sps.first().filter(|s| s.len() > 3 && !pps.is_empty()) else { bail!("sin SPS o PPS") };
                // Versión, perfil, compatibilidad, nivel, largos de 4 bytes.
                config.extend_from_slice(&[1, s[1], s[2], s[3], 0xFF, 0xE0 | sps.len() as u8]);
                sps.iter().for_each(|n| put_nal(&mut config, n));
                config.push(pps.len() as u8);
                pps.iter().for_each(|n| put_nal(&mut config, n));
                // Desde el perfil High: 4:2:0 de 8 bits.
                if s[1] >= 100 {
                    config.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0]);
                }
                (b"avc1", b"avcC")
            }
            Codec::Hevc => {
                let sets = [(32u8, of(32)), (33, of(33)), (34, of(34))];
                let Some(sps) = sets[1].1.first().map(|s| unescape(s)).filter(|s| s.len() >= 15) else { bail!("sin SPS") };
                config.push(1);
                // Perfil, compatibilidad, restricciones y nivel: van seguidos en el SPS, después de sus 3 primeros bytes.
                config.extend_from_slice(&sps[3..15]);
                // Sin segmentos mínimos ni paralelismo declarado, 4:2:0 de 8 bits, fps sin decir, una capa, largos de 4 bytes.
                config.extend_from_slice(&[0xF0, 0, 0xFC, 0xFD, 0xF8, 0xF8, 0, 0, 0x0F]);
                config.push(sets.iter().filter(|s| !s.1.is_empty()).count() as u8);
                for (t, list) in sets.iter().filter(|s| !s.1.is_empty()) {
                    config.push(0x80 | t);
                    put16(&mut config, list.len() as u16);
                    list.iter().for_each(|n| put_nal(&mut config, n));
                }
                (b"hvc1", b"hvcC")
            }
        };
        let mut o = Vec::new();
        full(&mut o, b"stsd", 0, 0, |o| {
            put32(o, 1);
            boxed(o, entry, |o| {
                o.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
                o.extend_from_slice(&[0; 16]);
                put16(o, self.width as u16);
                put16(o, self.height as u16);
                // 72 puntos por pulgada, un cuadro por muestra, sin nombre, 24 bits.
                [0x0048_0000, 0x0048_0000, 0].iter().for_each(|&v| put32(o, v));
                put16(o, 1);
                o.extend_from_slice(&[0; 32]);
                put32(o, 0x0018_FFFF);
                boxed(o, name, |o| o.extend_from_slice(&config));
                // BT.709 de rango limitado, como lo deja el conversor.
                boxed(o, b"colr", |o| {
                    o.extend_from_slice(b"nclx");
                    o.extend_from_slice(&[0, 1, 0, 1, 0, 1, 0]);
                });
            });
        });
        Ok(o)
    }
}

fn put_nal(o: &mut Vec<u8>, n: &[u8]) {
    put16(o, n.len() as u16);
    o.extend_from_slice(n);
}

/// Un NAL sin los bytes 3 que se intercalan para que no parezca un código de inicio.
fn unescape(n: &[u8]) -> Vec<u8> {
    let mut o: Vec<u8> = Vec::with_capacity(n.len());
    for &b in n {
        if b != 3 || !o.ends_with(&[0, 0]) {
            o.push(b);
        }
    }
    o
}

/// La caja `stsd` del audio de Clippy (ver `mf::aac_type`).
fn aac_stsd() -> Vec<u8> {
    // AudioSpecificConfig: AAC-LC, 48 kHz, estéreo.
    let config = [0x11, 0x90];
    let bits = AAC_BYTES_PER_SECOND * 8;
    let mut o = Vec::new();
    full(&mut o, b"stsd", 0, 0, |o| {
        put32(o, 1);
        boxed(o, b"mp4a", |o| {
            o.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
            put64(o, 0);
            // Estéreo de 16 bits.
            [2, 16, 0, 0].iter().for_each(|&v| put16(o, v));
            put32(o, (RATE as u32) << 16);
            full(o, b"esds", 0, 0, |o| {
                let c = config.len() as u8;
                // ES_Descriptor > DecoderConfigDescriptor (AAC, audio) > AudioSpecificConfig, y SLConfigDescriptor.
                o.extend_from_slice(&[0x03, 23 + c, 0, 0, 0]);
                o.extend_from_slice(&[0x04, 15 + c, 0x40, 0x15, 0, 0, 0]);
                put32(o, bits);
                put32(o, bits);
                o.extend_from_slice(&[0x05, c]);
                o.extend_from_slice(&config);
                o.extend_from_slice(&[0x06, 1, 2]);
            });
        });
    });
    o
}

/// Tipo de NAL: en H.264, los 5 bits bajos del primer byte; en H.265, los 6 del medio.
pub fn nal_type(n: &[u8], codec: Codec) -> u8 {
    match codec {
        Codec::H264 => n[0] & 0x1f,
        Codec::Hevc => (n[0] >> 1) & 0x3f,
    }
}

/// Encabezados del video: H.264 SPS y PPS (7, 8); H.265 VPS, SPS y PPS (32 a 34).
pub fn is_header(t: u8, codec: Codec) -> bool {
    match codec {
        Codec::H264 => matches!(t, 7 | 8),
        Codec::Hevc => (32..=34).contains(&t),
    }
}

/// Los NAL de un paquete con códigos de inicio (00 00 01), sin ellos.
pub fn nals(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    // De a tres bytes si se puede: el 1 del código de inicio no está entre estos.
    while i + 3 <= d.len() {
        if d[i + 2] > 1 {
            i += 3;
        } else if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = if k + 1 < starts.len() { starts[k + 1] - 3 } else { d.len() };
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&d[s..e]);
        }
    }
    out
}

/// Escribe una grabación. Lo que llega se junta en memoria hasta el próximo cuadro clave y va al disco como una parte.
pub struct Writer {
    file: File,
    /// El video y las de audio.
    tracks: Vec<Track>,
    codec: Codec,
    /// Dónde está la caja vacía del principio.
    hole: u64,
    /// Hasta dónde llega el archivo (lo entero).
    at: u64,
    parts: u32,
    /// Lo que va en la próxima parte: las muestras de cada pista y sus bytes. La última muestra todavía no sabe cuánto dura.
    open: Vec<Vec<Sample>>,
    data: Vec<Vec<u8>>,
    /// Dónde empieza el último cuadro.
    last: u64,
    /// Dónde va el próximo paquete de cada pista de audio (la 0, la del video, no se usa).
    sound: Vec<u64>,
}

impl Writer {
    /// `audio`: el nombre de cada pista de sonido, primero la mezcla.
    pub fn create(path: &Path, video: &Video, audio: &[&str]) -> Result<Self> {
        let mut tracks = vec![Track::new(true, "Video".into(), VIDEO_SCALE, (video.width, video.height), video.stsd()?)];
        tracks.extend(audio.iter().map(|&name| Track::new(false, name.into(), RATE as u32, (0, 0), aac_stsd())));
        let n = tracks.len();
        let mut head = Vec::new();
        boxed(&mut head, b"ftyp", |o| {
            o.extend_from_slice(b"isom");
            put32(o, 0x200);
            o.extend_from_slice(b"isomiso5iso6mp41mp42");
        });
        let hole = head.len() as u64;
        boxed(&mut head, b"free", |o| put64(o, 0));
        debug_assert_eq!(head.len() as u64 - hole, HOLE);
        head.extend(moov(&tracks, true));
        let mut file = File::options().read(true).write(true).create(true).truncate(true).open(path)?;
        file.write_all(&head)?;
        Ok(Self {
            file,
            tracks,
            codec: video.codec,
            hole,
            at: head.len() as u64,
            parts: 0,
            open: (0..n).map(|_| Vec::new()).collect(),
            data: vec![Vec::new(); n],
            last: 0,
            sound: vec![0; n],
        })
    }

    /// Un cuadro que empieza en `t` (100 ns desde el comienzo; el primero, 0 y clave). Uno clave manda al disco lo que ya
    /// había. Devuelve si escribió.
    pub fn video(&mut self, data: &[u8], t: i64, key: bool) -> Result<bool> {
        let t = t.max(0) as u64 * VIDEO_SCALE as u64 / 10_000_000;
        self.close_last(t);
        let wrote = key && !self.open[0].is_empty();
        if wrote {
            self.flush()?;
        }
        let out = &mut self.data[0];
        let before = out.len();
        for n in nals(data) {
            // Los encabezados ya están en `stsd`.
            if !is_header(nal_type(n, self.codec), self.codec) {
                put32(out, n.len() as u32);
                out.extend_from_slice(n);
            }
        }
        let size = (out.len() - before) as u32;
        self.open[0].push(Sample { size, dur: 0, key });
        self.last = t;
        Ok(wrote)
    }

    /// Un paquete AAC de la pista de audio `i` (en el orden de `create`) que empieza en `t` (100 ns desde el comienzo). Si se pisa
    /// con lo que ya hay (la pista empezó de nuevo) se descarta; si quedó un hueco, va en silencio.
    pub fn audio(&mut self, i: usize, data: &[u8], t: i64) {
        // Las marcas vienen redondeadas: hasta medio paquete de diferencia es el que sigue.
        let half = AAC as u64 / 2;
        let t = t.max(0) as u64 * RATE as u64 / 10_000_000;
        let i = i + 1;
        if t + half < self.sound[i] {
            return;
        }
        while self.sound[i] + half < t {
            self.sound_packet(i, &SILENCE);
        }
        self.sound_packet(i, data);
    }

    fn sound_packet(&mut self, i: usize, data: &[u8]) {
        self.data[i].extend_from_slice(data);
        self.open[i].push(Sample { size: data.len() as u32, dur: AAC, key: false });
        self.sound[i] += AAC as u64;
    }

    /// El último cuadro dura hasta `t`.
    fn close_last(&mut self, t: u64) {
        if let Some(s) = self.open[0].last_mut() {
            s.dur = t.saturating_sub(self.last).clamp(1, u32::MAX as u64) as u32;
        }
    }

    /// Escribe la parte abierta. Si falla (disco lleno), el archivo queda como estaba antes.
    fn flush(&mut self) -> Result<()> {
        let mut head = Vec::new();
        // Dónde están los datos, contado desde el comienzo del `moof`: se completa cuando se sabe cuánto mide.
        let mut offsets = Vec::new();
        self.parts += 1;
        let start: Vec<u64> = self.tracks.iter().map(|t| t.end).collect();
        boxed(&mut head, b"moof", |o| {
            full(o, b"mfhd", 0, 0, |o| put32(o, self.parts));
            for i in 0..self.tracks.len() {
                let samples = &self.open[i];
                if samples.is_empty() {
                    continue;
                }
                boxed(o, b"traf", |o| {
                    // 0x020000: las posiciones se cuentan desde este `moof`.
                    full(o, b"tfhd", 0, 0x02_0000, |o| put32(o, i as u32 + 1));
                    full(o, b"tfdt", 1, 0, |o| put64(o, start[i]));
                    // Con posición, duración, tamaño y marcas de cada muestra.
                    full(o, b"trun", 0, 0x701, |o| {
                        put32(o, samples.len() as u32);
                        offsets.push((o.len(), i));
                        put32(o, 0);
                        for s in samples {
                            put32(o, s.dur);
                            put32(o, s.size);
                            put32(o, if s.key || i > 0 { SYNC } else { NOT_SYNC });
                        }
                    });
                });
            }
        });
        let data_at = head.len() as u64 + 8;
        // Los datos de una pista van detrás de los de las anteriores.
        let len = |tracks: &[Vec<u8>]| tracks.iter().map(|d| d.len() as u64).sum::<u64>();
        let place = |i: usize| data_at + len(&self.data[..i]);
        for (at, i) in offsets {
            head[at..at + 4].copy_from_slice(&(place(i) as u32).to_be_bytes());
        }
        let size = len(&self.data) + 8;
        put32(&mut head, size as u32);
        head.extend_from_slice(b"mdat");
        let r = (|| {
            self.file.write_all(&head)?;
            self.data.iter().try_for_each(|d| self.file.write_all(d))
        })();
        if let Err(e) = r {
            self.file.set_len(self.at)?;
            self.file.seek(SeekFrom::Start(self.at))?;
            return Err(e.into());
        }
        for i in 0..self.tracks.len() {
            self.tracks[i].add(self.at + place(i), &self.open[i]);
        }
        self.at = self.at + data_at + size - 8;
        self.clear();
        Ok(())
    }

    fn clear(&mut self) {
        self.open.iter_mut().for_each(Vec::clear);
        self.data.iter_mut().for_each(Vec::clear);
    }

    /// Lo que ya se escribió queda en el disco aunque se corte la luz.
    pub fn sync(&self) -> Result<()> {
        Ok(self.file.sync_data()?)
    }

    /// Escribe lo que falta y cierra el archivo como un MP4 común. `end`: dónde termina el último cuadro (100 ns). Si no entra lo
    /// último, se cierra con lo que ya estaba. Devuelve los nombres de las pistas de audio que quedaron (ver `seal`).
    pub fn finish(mut self, end: i64) -> Result<Vec<String>> {
        if !self.open[0].is_empty() {
            self.close_last(end.max(0) as u64 * VIDEO_SCALE as u64 / 10_000_000);
            if self.flush().is_err() {
                self.clear();
            }
        }
        seal(&mut self.file, &mut self.tracks, self.hole, self.at)?;
        Ok(self.tracks.into_iter().skip(1).map(|t| t.name).collect())
    }
}

/// Agrega el índice en `at` y junta las partes en una sola caja, que empieza en `hole`. En este orden: si se corta en el medio,
/// sigue siendo un archivo en partes que `repair` sabe cerrar. De las pistas separadas quedan solo las que suenan, y si es una
/// sola tampoco: sería igual a la mezcla.
fn seal(file: &mut File, tracks: &mut Vec<Track>, hole: u64, at: u64) -> Result<()> {
    if tracks[0].sizes.is_empty() {
        bail!("sin video");
    }
    let several = tracks.iter().filter(|t| t.is_part() && t.sounds()).count() > 1;
    tracks.retain(|t| !t.is_part() || (several && t.sounds()));
    file.seek(SeekFrom::Start(at))?;
    file.write_all(&moov(tracks, false))?;
    file.sync_data()?;
    let mut h = Vec::new();
    put32(&mut h, 1);
    h.extend_from_slice(b"mdat");
    put64(&mut h, at - hole);
    file.seek(SeekFrom::Start(hole))?;
    file.write_all(&h)?;
    Ok(file.sync_data()?)
}

/// Cierra una grabación que quedó a medias (se cortó la luz, se cerró Clippy de golpe) con las partes enteras que tenga.
/// Devuelve false si no llegó a tener ninguna.
pub fn repair(mut file: File) -> Result<bool> {
    let len = file.metadata()?.len();
    let odd = || anyhow!("no es una grabación de Clippy a medias");
    let ftyp = Top::read(&mut file, 0, len).filter(|b| &b.typ == b"ftyp").ok_or_else(odd)?;
    let hole = Top::read(&mut file, ftyp.size, len).ok_or_else(odd)?;
    if &hole.typ == b"mdat" {
        // Ya estaba cerrada: solo faltaba cambiarle el nombre.
        return Ok(true);
    }
    let index = Top::read(&mut file, hole.at + hole.size, len).filter(|b| &b.typ == b"moov").ok_or_else(odd)?;
    let body = index.body(&mut file).ok_or_else(odd)?;
    let mut tracks = Vec::new();
    for (_, trak) in boxes(&body).filter(|(t, _)| t == b"trak") {
        tracks.push(read_track(trak).ok_or_else(odd)?);
    }
    if tracks.is_empty() {
        return Err(odd());
    }
    let mut at = index.at + index.size;
    // Hasta la primera parte que no esté entera.
    while let Some(moof) = Top::read(&mut file, at, len).filter(|b| &b.typ == b"moof") {
        let Some(mdat) = Top::read(&mut file, at + moof.size, len).filter(|b| &b.typ == b"mdat") else { break };
        let Some(b) = moof.body(&mut file) else { break };
        let Some(runs) = read_part(&b, tracks.len()) else { break };
        for (i, offset, samples) in runs {
            tracks[i].add(at + offset as u64, &samples);
        }
        at = mdat.at + mdat.size;
    }
    if tracks[0].sizes.is_empty() {
        return Ok(false);
    }
    file.set_len(at)?;
    seal(&mut file, &mut tracks, hole.at, at)?;
    Ok(true)
}

/// Una pista del índice del principio, con las tablas vacías.
fn read_track(trak: &[u8]) -> Option<Track> {
    let mdia = child(trak, b"mdia")?;
    let (video, name) = handler(trak)?;
    let body = child(child(child(mdia, b"minf")?, b"stbl")?, b"stsd")?;
    let mut stsd = Vec::new();
    boxed(&mut stsd, b"stsd", |o| o.extend_from_slice(body));
    let tkhd = child(trak, b"tkhd")?;
    let size = (be32(tkhd, tkhd.len() - 8)? >> 16, be32(tkhd, tkhd.len() - 4)? >> 16);
    Some(Track::new(video, name, be32(child(mdia, b"mdhd")?, 12)?, size, stsd))
}

/// Las muestras de una parte: de qué pista, dónde empiezan (desde el `moof`) y cuáles son.
fn read_part(moof: &[u8], tracks: usize) -> Option<Vec<(usize, u32, Vec<Sample>)>> {
    let mut out = Vec::new();
    for (_, traf) in boxes(moof).filter(|(t, _)| t == b"traf") {
        let i = (be32(child(traf, b"tfhd")?, 4)? as usize).checked_sub(1).filter(|&i| i < tracks)?;
        let run = child(traf, b"trun")?;
        let n = be32(run, 4)? as usize;
        let samples = (0..n)
            .map(|k| Some(Sample { dur: be32(run, 12 + k * 12)?, size: be32(run, 16 + k * 12)?, key: i == 0 && be32(run, 20 + k * 12)? == SYNC }))
            .collect::<Option<Vec<_>>>()?;
        out.push((i, be32(run, 8)?, samples));
    }
    Some(out)
}
