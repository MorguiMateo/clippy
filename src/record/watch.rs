//! Vigila el hilo de grabación. Una llamada a la placa puede no volver nunca (después de un reinicio del driver): el hilo
//! queda colgado y sin esto la grabadora no graba más hasta que se cierra Clippy. Si deja de dar vueltas, se lo abandona y
//! se empieza a grabar con otro.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

use super::capture::Duplication;
use super::recorder::{Cmd, Event, Notify, Plan};
use crate::log::log;

/// Cada cuánto se mira si el hilo sigue dando vueltas.
const CHECK: Duration = Duration::from_millis(500);
/// Revisiones seguidas sin una vuelta para darlo por colgado: grabando, 8 s, más que lo que Windows tarda en cortar un
/// cuelgue de la placa (2 s, más 5 s para que el driver conteste), porque ahí el hilo vuelve solo y con el buffer entero.
/// Empezando a grabar, 30 s: con el procesador al 100 % abrir la placa y el encoder puede tardar más de 10. Se cuentan
/// revisiones y no tiempo: con la PC suspendida tampoco corre este hilo.
const HUNG: u32 = 16;
const HUNG_STARTING: u32 = 60;

/// Cuánto se espera a que se cierre la duplicación del hilo colgado antes de empezar con otro.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

/// Lo que el hilo de grabación le cuenta al que lo vigila.
#[derive(Default)]
pub struct Beat {
    turns: AtomicU64,
    recording: AtomicBool,
    abandoned: AtomicBool,
    /// La duplicación que tiene abierta.
    pub dup: Arc<Duplication>,
}

impl Beat {
    /// Una vuelta más, grabando o todavía no. Devuelve false si ya se lo reemplazó: tiene que terminar.
    pub fn turn(&self, recording: bool) -> bool {
        self.recording.store(recording, Relaxed);
        self.turns.fetch_add(1, Relaxed);
        !self.abandoned.load(Relaxed)
    }
}

/// Graba con `record` en otro hilo hasta que llega `Cmd::Stop` y le pasa los pedidos de `rx`.
pub fn run(mut plan: Plan, rx: Receiver<Cmd>, notify: Notify, record: fn(Plan, Receiver<Cmd>, Notify, &Beat)) {
    while !watch(&mut plan, &rx, &notify, record) {}
}

/// Un hilo de grabación, hasta que termina (true) o queda colgado (false).
fn watch(plan: &mut Plan, rx: &Receiver<Cmd>, notify: &Notify, record: fn(Plan, Receiver<Cmd>, Notify, &Beat)) -> bool {
    let beat = Arc::new(Beat::default());
    let (tx, worker_rx) = mpsc::channel();
    // Se corta cuando termina el hilo.
    let (alive, done) = mpsc::channel::<()>();
    let worker = {
        let (plan, notify, beat) = (plan.clone(), notify.clone(), beat.clone());
        std::thread::Builder::new().name("clippy-rec".into()).spawn(move || {
            let _alive: Sender<()> = alive;
            record(plan, worker_rx, notify, &beat)
        })
    };
    if let Err(e) = worker {
        log(&format!("no se pudo crear el hilo de grabación: {e}"));
        return true;
    }
    let mut seen = 0;
    let mut still = 0;
    // Clips pedidos que el hilo todavía no llegó a tomar.
    let mut asked = 0;
    let mut stopping = false;
    loop {
        // Cerrando, solo se espera a que termine.
        let cmd = if stopping {
            match done.recv_timeout(CHECK) {
                Err(RecvTimeoutError::Disconnected) => return true,
                _ => Err(RecvTimeoutError::Timeout),
            }
        } else {
            rx.recv_timeout(CHECK)
        };
        let turns = beat.turns.load(Relaxed);
        if turns != seen {
            (seen, still, asked) = (turns, 0, 0);
        }
        match cmd {
            Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => {
                stopping = true;
                let _ = tx.send(Cmd::Stop);
            }
            Ok(cmd) => {
                match &cmd {
                    Cmd::Update(c) => plan.cfg = (**c).clone(),
                    Cmd::Record(on) => plan.record = *on,
                    Cmd::Save(_) => asked += 1,
                    Cmd::Stop => {}
                }
                let _ = tx.send(cmd);
            }
            Err(RecvTimeoutError::Timeout) => still += 1,
        }
        let limit = if beat.recording.load(Relaxed) { HUNG } else { HUNG_STARTING };
        if still >= limit {
            beat.abandoned.store(true, Relaxed);
            log(&format!("el hilo de grabación quedó colgado (sin dar una vuelta en {} s): se sigue con otro", (CHECK * limit).as_secs()));
            // En otro hilo: con el controlador trabado, cerrarla también puede no volver.
            let (closed, wait) = mpsc::channel::<()>();
            let dup = beat.dup.clone();
            std::thread::spawn(move || {
                dup.close();
                drop(closed);
            });
            let _ = wait.recv_timeout(CLOSE_WAIT);
            for _ in 0..asked {
                notify(Event::SaveFailed("The recorder stopped responding and had to restart".into()));
            }
            return stopping;
        }
    }
}
