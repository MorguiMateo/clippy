//! Una pista de audio, armada mientras se graba: la mezcla de juego, micrófono y escritorio con sus volúmenes o una sola
//! de esas cosas (ver `Stem`). La comprime a AAC y guarda los paquetes en un buffer que se recorta igual que el del video. Guardar un clip solo
//! copia paquetes (antes se mezclaba y comprimía todo el PCM del clip al guardar: más tiempo, procesador y RAM).
//!
//! La mezcla va `LAG` detrás del presente: el audio de cada captura llega hasta ~40 ms tarde (paquetes de 10 ms más una
//! vuelta del hilo de grabación) y se ubica por su marca QPC. Al guardar, la cola (de `pos` al final del video) se mezcla
//! con lo que ya llegó y se comprime con un encoder aparte solo para ese clip (`Tail`): la pista sigue `LAG` detrás y el
//! audio de esa cola que llegue tarde entra igual en los clips siguientes, sin cortes.

use std::collections::VecDeque;

use anyhow::Result;

use super::aac::{Aac, AAC_FRAME};
use super::audio::{Align, AudioBuf};
use super::encoder::{Bytes, Packet};
use crate::clipcache::{Wave, WaveBuilder, WAVE_BUCKET};
use crate::log::log;
use crate::mf::{frames_at, time_of, RATE};
use crate::mp4::SILENCE;

/// Qué lleva una pista.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stem {
    /// Todo junto. Es la primera del archivo: la única que suena donde no se puede elegir.
    Mix,
    Game,
    Discord,
    Music,
    Mic,
    /// Lo que queda del escritorio sin Discord ni la música.
    Other,
}

impl Stem {
    /// Cómo se llama en el archivo y en el editor.
    pub fn name(self) -> &'static str {
        match self {
            Stem::Mix => crate::mp4::MIX,
            Stem::Game => "Game",
            Stem::Discord => "Discord",
            Stem::Music => "Music",
            Stem::Mic => "Microphone",
            Stem::Other => "Other",
        }
    }
}

/// Cuánto detrás del presente va la mezcla (frames): lo que puede tardar en llegar el audio de una captura.
pub const LAG: i64 = RATE / 4;

/// Paquetes AAC que se juntan en un bloque (~1 s): como con el video, el buffer suelta bloques enteros y no deja miles
/// de pedazos chicos en el heap.
const SEAL: usize = 47;

/// Muestras por valor de la forma de onda.
const PER: i64 = frames_at(WAVE_BUCKET);

/// Cuánta mezcla ya comprimida se guarda (frames): el encoder de la cola arranca ahí para llegar al empalme con el mismo
/// estado que el de la pista (sus primeros paquetes, que salen distintos, se tiran).
const HISTORY: i64 = 8 * AAC_FRAME as i64;

/// Paquetes seguidos en silencio desde los que ya no se usa el encoder: cada uno pasa a ser `SILENCE`, que casi no ocupa.
/// Así una pista donde no suena nada (Discord cerrado) no gasta procesador ni disco.
const DOZE: u32 = 4;
/// Cuántos paquetes tarda el encoder en entregar uno.
const DELAY: i64 = 2;
/// Hasta acá (de 32767) es silencio: el redondeo de restarle al escritorio Discord y la música.
const HUSH: u16 = 8;

/// Un canal que entra a la mezcla.
pub struct Input<'a> {
    pub buf: &'a AudioBuf,
    pub gain: f32,
    /// Si se resta del primer canal en vez de sumarse: dónde está ahí.
    pub minus: Option<&'a Align>,
    /// Si se le silencian los avisos de "clip guardado" (el canal escritorio).
    pub masked: bool,
}

/// Lo que se lleva un clip de la pista.
pub struct Clip {
    pub packets: Vec<Packet>,
    pub wave: Wave,
    /// Lo que falta comprimir hasta el final del video (se hace en el hilo que guarda, con `complete`).
    tail: Option<Tail>,
}

/// La cola de un clip: la mezcla que la pista todavía no comprimió, más la ya comprimida de antes para que el encoder
/// nuevo llegue al empalme como el de la pista.
struct Tail {
    pcm: Vec<i16>,
    /// Frame (desde t0) donde empieza `pcm`: a un número entero de paquetes del comienzo de la pista, así el encoder
    /// nuevo arma los paquetes en los mismos tramos.
    at: i64,
    /// Dónde termina el último paquete de la pista (100 ns): de ahí en adelante van los de la cola (None: la pista
    /// todavía no sacó ninguno).
    splice: Option<i64>,
    from: i64,
    to: i64,
}

pub struct Track {
    aac: Aac,
    /// Hasta qué frame (desde t0) ya se mezcló y comprimió.
    pos: i64,
    packets: VecDeque<Packet>,
    /// Paquetes del final que todavía no se juntaron en un bloque.
    loose: usize,
    /// El sonido del próximo paquete, todavía sin completar.
    cell: Vec<i16>,
    /// Paquetes seguidos en silencio.
    quiet: u32,
    /// Forma de onda de la mezcla: un valor (pico, RMS) cada `PER` frames desde `start`.
    wave: WaveBuilder,
    start: i64,
    buckets: VecDeque<(u8, u8)>,
    /// Índice (desde `start`) del primer valor de `buckets`.
    first_bucket: i64,
    /// La mezcla ya comprimida de los últimos `HISTORY` frames (o un poco más), desde `history_at`.
    history: VecDeque<i16>,
    history_at: i64,
    mix: Vec<f32>,
    pcm: Vec<i16>,
    out: Vec<Packet>,
}

impl Track {
    /// Una pista que empieza en el frame `pos`.
    pub fn new(pos: i64) -> Result<Self> {
        Ok(Self {
            aac: Aac::new()?,
            pos,
            packets: VecDeque::new(),
            loose: 0,
            cell: Vec::with_capacity(AAC_FRAME * 2),
            // Mientras no suene nada, silencio desde el primer paquete.
            quiet: DOZE,
            wave: WaveBuilder::new(),
            start: pos,
            buckets: VecDeque::new(),
            first_bucket: 0,
            history: VecDeque::new(),
            history_at: pos,
            mix: vec![0.0; AAC_FRAME * 2],
            pcm: Vec::with_capacity(AAC_FRAME * 2),
            out: Vec::new(),
        })
    }

    pub fn pos(&self) -> i64 {
        self.pos
    }

    /// Los paquetes que empiezan desde `t` (100 ns).
    pub fn since(&self, t: i64) -> impl Iterator<Item = &Packet> {
        self.packets.range(self.packets.partition_point(|p| p.pts < t)..)
    }

    /// Mezcla y comprime hasta el frame `to`, en tramos de un paquete AAC. `masks`: dónde sonó el aviso de guardado
    /// (100 ns, en orden).
    pub fn advance(&mut self, to: i64, inputs: &[Input], masks: &[(i64, i64)]) -> Result<()> {
        while self.pos < to {
            let n = ((to - self.pos) as usize).min(AAC_FRAME - self.cell.len() / 2);
            mix(&mut self.mix[..n * 2], self.pos, inputs, masks, &mut self.pcm);
            self.cell.extend(&self.pcm);
            for c in self.pcm.as_chunks::<2>().0 {
                self.wave.push(c[0], c[1]);
            }
            self.buckets.extend(self.wave.take());
            self.history.extend(&self.pcm);
            self.pos += n as i64;
            if self.cell.len() == AAC_FRAME * 2 {
                self.encode_cell()?;
            }
        }
        // Se suelta de a paquetes enteros, así `history_at` queda en el borde de uno.
        while self.pos - self.history_at >= HISTORY + AAC_FRAME as i64 {
            self.history.drain(..AAC_FRAME * 2);
            self.history_at += AAC_FRAME as i64;
        }
        self.loose += self.out.len();
        self.packets.extend(self.out.drain(..));
        while self.loose >= SEAL {
            let n = self.packets.len();
            let from = n - self.loose;
            Bytes::seal(self.packets.range_mut(from..from + SEAL).collect());
            self.loose -= SEAL;
        }
        Ok(())
    }

    /// Comprime el paquete completo (termina en `pos`). Después de un rato en silencio deja de usar el encoder; cuando vuelve a
    /// sonar algo, le da antes los últimos paquetes, para que el empalme salga como si nunca hubiera parado.
    fn encode_cell(&mut self) -> Result<()> {
        let n = AAC_FRAME as i64;
        let at = self.pos - n;
        let asleep = self.quiet > DOZE;
        self.quiet = if silent(&self.cell) { self.quiet + 1 } else { 0 };
        if self.quiet > DOZE {
            self.out.push(silence(time_of(at - DELAY * n)));
        } else {
            if asleep {
                for k in (1..=DELAY).rev() {
                    self.aac.encode(&vec![0; AAC_FRAME * 2], time_of(at - k * n), &mut self.out)?;
                }
            }
            self.aac.encode(&self.cell, time_of(at), &mut self.out)?;
            if asleep {
                // Los que le habían quedado adentro ya salieron como silencio.
                let next = time_of(at - DELAY * n) - time_of(n) / 2;
                self.out.retain(|p| p.pts >= next);
            }
        }
        self.cell.clear();
        Ok(())
    }

    /// Descarta lo que termina antes de `t` (100 ns).
    pub fn trim_before(&mut self, t: i64) {
        let dur = time_of(AAC_FRAME as i64);
        while self.packets.len() > self.loose && self.packets.front().is_some_and(|p| p.pts + dur <= t) {
            self.packets.pop_front();
        }
        let drop = ((frames_at(t) - self.start) / PER - self.first_bucket).clamp(0, self.buckets.len() as i64);
        self.buckets.drain(..drop as usize);
        self.first_bucket += drop;
    }

    /// Los paquetes y la forma de onda del tramo `from..to` (100 ns, el del video del clip). Los paquetes empiezan en
    /// el primero que no arranca antes de `from` (como mucho un paquete, 21 ms, después) y comparten los bloques del
    /// buffer, sin copiar el audio. Lo que la pista todavía no mezcló se mezcla acá con lo que ya llegó, sin tocar la
    /// pista, y queda para comprimir en `Clip::complete`.
    pub fn clip(&self, from: i64, to: i64, inputs: &[Input], masks: &[(i64, i64)]) -> Option<Clip> {
        let first = self.packets.partition_point(|p| p.pts < from);
        let last = self.packets.partition_point(|p| p.pts < to);
        let packets: Vec<Packet> = self.packets.range(first..last).cloned().collect();
        let n = (frames_at(to) - self.pos).max(0) as usize;
        if packets.is_empty() && n == 0 {
            return None;
        }
        let mut pcm = Vec::with_capacity(self.history.len() + n * 2);
        pcm.extend(&self.history);
        let mut fresh = Vec::with_capacity(n * 2);
        mix(&mut vec![0.0; n * 2], self.pos, inputs, masks, &mut fresh);
        pcm.extend(&fresh);
        // La forma de onda de la cola sigue la de la pista (con su valor a medio armar).
        let mut wave = self.wave.clone();
        for c in fresh.as_chunks::<2>().0 {
            wave.push(c[0], c[1]);
        }
        let tail_buckets: Vec<_> = wave.take().collect();
        let splice = self.packets.back().map(|p| p.pts + time_of(AAC_FRAME as i64));
        // Valores de la forma de onda desde `from`; si la pista empezó después (se prendió el audio a mitad del clip),
        // silencio hasta ahí.
        let bucket = |t: i64| (frames_at(t) - self.start).div_euclid(PER) - self.first_bucket;
        let (b0, b1) = (bucket(from), bucket(to));
        let pad = (-b0).clamp(0, (b1 - b0).max(0));
        let all = (self.buckets.len() + tail_buckets.len()) as i64;
        let (h0, h1) = (b0.clamp(0, all) as usize, b1.clamp(0, all) as usize);
        let have = self.buckets.iter().chain(&tail_buckets).skip(h0).take(h1.saturating_sub(h0));
        let wave = std::iter::repeat_n((0, 0), pad as usize).chain(have.copied()).collect();
        let tail = Tail { pcm, at: self.history_at, splice, from, to };
        Some(Clip { packets, wave, tail: Some(tail) })
    }

    /// Memoria que ocupan los paquetes (bytes), para medir el rendimiento.
    #[cfg(feature = "devtools")]
    pub fn bytes(&self) -> usize {
        self.packets.iter().map(|p| p.data.len()).sum::<usize>() + self.buckets.len() * 2 + self.history.len() * 2
    }
}

impl Clip {
    /// Comprime la cola con un encoder nuevo y la empalma detrás de los paquetes de la pista. Si no se puede, el clip
    /// queda con lo que ya tenía (termina unos cientos de ms antes que el video). None si no queda audio.
    pub fn complete(mut self) -> Option<Self> {
        if let Some(tail) = self.tail.take() {
            match tail.encode() {
                Ok(p) => self.packets.extend(p),
                Err(e) => log(&format!("no se pudo comprimir el final del audio del clip: {e:?}")),
            }
        }
        (!self.packets.is_empty()).then_some(self)
    }
}

impl Tail {
    fn encode(self) -> Result<Vec<Packet>> {
        let mut out = Vec::new();
        let cells = self.pcm.chunks(AAC_FRAME * 2).enumerate().map(|(i, c)| (time_of(self.at + (i * AAC_FRAME) as i64), c));
        if silent(&self.pcm) {
            out.extend(cells.map(|(pts, _)| silence(pts)));
        } else {
            let mut aac = Aac::new()?;
            for (t, c) in cells {
                aac.encode(c, t, &mut out)?;
            }
            aac.drain(&mut out)?;
        }
        // Los paquetes de los dos encoders caen en los mismos tramos (salvo redondeo de la marca): la cola arranca en el
        // que sigue al último de la pista, sin hueco ni solapamiento.
        let half = time_of(AAC_FRAME as i64) / 2;
        let after = self.splice.map_or(self.from, |s| (s - half).max(self.from));
        out.retain(|p| p.pts >= after && p.pts < self.to);
        Ok(out)
    }
}

fn silent(pcm: &[i16]) -> bool {
    pcm.iter().all(|v| v.unsigned_abs() <= HUSH)
}

/// Un paquete en silencio.
fn silence(pts: i64) -> Packet {
    Packet { data: Bytes::own(SILENCE.to_vec()), pts, key: true }
}

/// Desde qué pico (de 32767) Windows le baja el volumen a lo que suena junto para que no se pase: lo deja en 0,985.
const LIMIT: f32 = 0.97 * 32767.0;
/// Cada cuántos frames se mira cuánto lo bajó.
const LIMIT_STEP: usize = 120;

/// Le resta a `all` lo de `part` (estéreo intercalado, los dos). Con `limited`, Windows pudo bajar `all` y `part` no: se resta
/// con el volumen que tiene ahí.
fn subtract(all: &mut [f32], part: &[f32], limited: bool) {
    for (y, x) in all.chunks_mut(LIMIT_STEP * 2).zip(part.chunks(LIMIT_STEP * 2)) {
        let mut g = 1.0;
        if limited {
            // El volumen con el que más se parecen, mirando lo que cambia de una muestra a la siguiente: los graves de otro
            // programa no confunden.
            let (mut xy, mut xx) = (0.0, 1.0);
            for i in 2..y.len() {
                let (dy, dx) = (y[i] - y[i - 2], x[i] - x[i - 2]);
                xy += dy * dx;
                xx += dx * dx;
            }
            g = (xy / xx).clamp(0.0, 1.0);
        }
        y.iter_mut().zip(x).for_each(|(y, x)| *y -= x * g);
    }
}

/// Mezcla en `mix` (estéreo intercalado desde el frame `from`) los canales con sus volúmenes y la deja en `pcm` como
/// 16 bits. `masks`: dónde sonó el aviso de guardado (100 ns, en orden).
fn mix(mix: &mut [f32], from: i64, inputs: &[Input], masks: &[(i64, i64)], pcm: &mut Vec<i16>) {
    let to = from + (mix.len() / 2) as i64;
    mix.fill(0.0);
    let at = |f: i64| ((f - from) * 2) as usize;
    let mut part = Vec::new();
    for i in inputs {
        let mut add = |a: i64, b: i64| match i.minus {
            Some(align) => {
                part.resize(mix.len(), 0.0);
                align.spans(a, b).for_each(|(a, b, shift)| i.buf.mix_into(&mut part[at(a)..at(b)], a - shift, i.gain));
            }
            None => i.buf.mix_into(&mut mix[at(a)..at(b)], a, i.gain),
        };
        if !i.masked {
            add(from, to);
            continue;
        }
        // Solo los tramos donde no sonó el aviso.
        let mut a = from;
        for (m0, m1) in masks.iter().map(|&(m0, m1)| (frames_at(m0).clamp(from, to), frames_at(m1).clamp(from, to))).chain([(to, to)]) {
            if m0 > a {
                add(a, m0);
            }
            a = a.max(m1);
        }
    }
    if part.iter().any(|x| *x != 0.0) {
        subtract(mix, &part, inputs[0].buf.peak(from - LAG, to) >= LIMIT);
    }
    pcm.clear();
    pcm.extend(mix.iter().map(|x| x.clamp(i16::MIN as f32, i16::MAX as f32) as i16));
}
