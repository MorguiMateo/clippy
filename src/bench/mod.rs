//! Benchmarks de la grabadora en distintas situaciones (solo con `devtools`).
//!
//! `--test-bench <carpeta> [segundos] [escenarios]` corre los escenarios de `SCENARIOS` de a uno. Cada uno graba con `--test-soak` (ver
//! `perf`) en su propio proceso y con su propio `APPDATA`, así empieza de cero y con los ajustes de fábrica, mientras otro proceso
//! muestra la escena (ver `scene`). `segundos`: cuánto graba cada uno (40; con menos no se
//! llega a llenar el buffer de 30 s). `escenarios`: cuáles, separados por comas; sin decir, todos
//! menos los que solo corren si se piden (`Scenario::on_demand`).
//!
//! Deja en `<carpeta>`: `bench.md` (la tabla), `bench.json` (lo mismo, para comparar) y una carpeta por escenario con el informe
//! completo, las muestras, el `clippy.log` y el último clip. Tapa la pantalla: Esc en la escena corta la suite.
//! Sale con 0 si ningún escenario dio algo para revisar, con 3 si alguno sí y con 1 si alguno no se pudo medir o no llegó a
//! probar lo que dice ("NO VALE").

pub mod scene;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::Value;

/// Segundos que la escena corre sola antes de grabar, para saber cuántos cuadros hace sin Clippy.
const ALONE: u64 = 4;
/// Cuánto graba cada escenario (s), si no se dice. El buffer de fábrica tarda 30 en llenarse.
const SECONDS: f64 = 40.0;
/// Lo menos que graban los que cuelgan la placa (s): la grabación puede tardar más de 30 en volver.
const HANG_SECONDS: f64 = 90.0;
/// Cada cuánto se guarda un clip (s).
const CLIP_EVERY: &str = "15";
/// Cuándo pasa lo que simulan los escenarios de fallas (s desde que se empieza a medir): entre dos clips, para que el
/// segundo muestre si la grabadora se recuperó.
const FAULT_AT: &str = "17";

struct Scenario {
    id: &'static str,
    what: &'static str,
    /// Argumentos de la escena (None: el escritorio como esté).
    scene: Option<&'static [&'static str]>,
    /// Escenario de `--test-soak`.
    record: &'static str,
    env: &'static [(&'static str, &'static str)],
    /// Tiene que llevar la placa al 100 %: si no llega, no prueba lo que dice.
    full_gpu: bool,
    /// Al rato de empezar otro programa cuelga la placa de verdad: solo corre si se pide por su nombre.
    on_demand: bool,
}

const fn plain(id: &'static str, what: &'static str, scene: &'static [&'static str]) -> Scenario {
    Scenario { id, what, scene: Some(scene), record: "-", env: &[], full_gpu: false, on_demand: false }
}

const fn full(id: &'static str, what: &'static str, scene: &'static [&'static str]) -> Scenario {
    Scenario { full_gpu: true, ..plain(id, what, scene) }
}

/// Un video: 60 cuadros por segundo que cambian enteros, casi sin carga.
const VIDEO: &[&str] = &["fps=60"];

const SCENARIOS: &[Scenario] = &[
    Scenario { scene: None, ..plain("escritorio", "El escritorio, sin nada en movimiento", &[]) },
    plain("video", "Un video a pantalla completa: cambia entero en cada cuadro", VIDEO),
    Scenario { record: "hevc", ..plain("video-hevc", "El mismo video, grabado en H.265", VIDEO) },
    Scenario { env: &[("CLIPPY_CPU_ENCODER", "1")], ..plain("video-sin-encoder", "El mismo video en una placa sin encoder (codifica el procesador)", VIDEO) },
    plain("juego", "Un juego a 60 fps que usa cerca del 60 % de la placa", &["ms=10", "fps=60"]),
    full("gpu-100", "Un juego sin tope de fps: placa al 100 %, cuadros de 7 ms", &["ms=7"]),
    full("gpu-100-pesado", "Placa al 100 % con cuadros de 33 ms en 3 dibujos largos", &["ms=33", "pasadas=3"]),
    full("gpu-100-vram", "Placa al 100 % y la memoria de video llena", &["ms=7", "vram"]),
    full("gpu-100-hook", "Placa al 100 % y un juego que no se deja capturar: se graba con el hook de OBS", &["ms=7", "oculto"]),
    plain("cpu-100", "El video con todos los núcleos del procesador ocupados", &["fps=60", "cpu"]),
    full("todo-100", "Placa y procesador al 100 %", &["ms=7", "cpu"]),
    Scenario {
        env: &[("CLIPPY_TEST_LOST", FAULT_AT)],
        ..full("placa-perdida", "Simulado: la grabadora se entera de que perdió la placa, con la placa al 100 %", &["ms=7"])
    },
    Scenario {
        env: &[("CLIPPY_TEST_FREEZE", FAULT_AT)],
        ..full("hilo-colgado", "Simulado: el hilo de grabación no vuelve de una llamada a la placa", &["ms=7"])
    },
    Scenario { on_demand: true, ..full("cuelgue-placa", "Real: otro programa cuelga la placa hasta que Windows lo corta, con la placa al 100 %", &["ms=7"]) },
    Scenario { on_demand: true, ..full("cuelgue-placa-hook", "Real: lo mismo mientras se graba con el hook de OBS", &["ms=7", "oculto"]) },
];

/// Lo que se compara de cada escenario (los promedios, con el buffer ya lleno).
#[derive(Serialize)]
struct Outcome {
    escenario: &'static str,
    que: &'static str,
    /// Si no se pudo medir, por qué. Lo demás queda vacío.
    error: Option<String>,
    veredicto: String,
    encoder: String,
    cpu_pct: f64,
    gpu_pct: f64,
    /// Todos los programas: según el driver si es una NVIDIA; si no, el motor 3D según Windows, que puede contar de menos.
    gpu_total_pct: f64,
    ram_mb: f64,
    ram_max_mb: f64,
    vram_mb: f64,
    fps: f64,
    imagenes_nuevas: f64,
    cuadros_sin_grabar: u64,
    segundos_con_tirones: u64,
    causa: String,
    freno_mas_largo_s: f64,
    /// La grabación siguió después de cada freno.
    volvio: bool,
    clips_ok: u64,
    clips_fallidos: Vec<String>,
    /// Cuadros por segundo de la escena sin la grabadora y con ella.
    escena_fps_sola: f64,
    escena_fps_grabando: f64,
    avisos: Vec<String>,
}

/// Un proceso de la prueba: se cierra al soltarlo, así la escena no queda tapando la pantalla.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Proc {
    fn start(cmd: &mut Command, out: &Path) -> Result<Self> {
        let out = File::create(out)?;
        let err = out.try_clone()?;
        Ok(Self(cmd.stdin(Stdio::null()).stdout(out).stderr(err).spawn()?))
    }

    /// El código de salida, si ya terminó.
    fn done(&mut self) -> Option<i32> {
        self.0.try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1))
    }
}

pub fn run(args: &[String]) -> i32 {
    let Some(dir) = args.first().map(PathBuf::from) else {
        println!("uso: --test-bench <carpeta> [segundos] [escenarios separados por comas]\n\nEscenarios:");
        for s in SCENARIOS {
            println!("  {:<18} {}{}", s.id, s.what, if s.on_demand { " (solo si se pide)" } else { "" });
        }
        return 1;
    };
    let seconds: f64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(SECONDS);
    let wanted: Vec<&str> = args.get(2).map(|s| s.split(',').collect()).unwrap_or_default();
    if let Some(id) = wanted.iter().find(|id| !SCENARIOS.iter().any(|s| s.id == **id)) {
        println!("ERROR no existe el escenario {id}");
        return 1;
    }
    let chosen: Vec<&Scenario> = SCENARIOS.iter().filter(|s| if wanted.is_empty() { !s.on_demand } else { wanted.contains(&s.id) }).collect();
    let user_clippy = crate::app::mode::tray_running();
    if user_clippy {
        println!("AVISO hay un Clippy abierto grabando: la placa y la escena se miden con los dos a la vez");
    }
    let mut all = Vec::new();
    for (n, s) in chosen.iter().enumerate() {
        let start = Instant::now();
        println!("[{}/{}] {}: {}", n + 1, chosen.len(), s.id, s.what);
        match measure(s, &dir, if s.on_demand { seconds.max(HANG_SECONDS) } else { seconds }) {
            Ok(Some(o)) => {
                println!(
                    "  {}: {:.1} fps, placa {:.0} %, freno más largo {:.1} s (tardó {:.0} s)",
                    o.veredicto,
                    o.fps,
                    o.gpu_total_pct,
                    o.freno_mas_largo_s,
                    start.elapsed().as_secs_f64()
                );
                all.push(o);
            }
            Ok(None) => {
                println!("  se cerró la escena con Esc: se corta la suite");
                break;
            }
            Err(e) => {
                println!("  ERROR {e:#}");
                all.push(outcome(s, &Value::Null, (0.0, 0.0), Some(format!("{e:#}"))));
            }
        }
        // Después de cada uno: si la suite se corta, queda lo que ya se midió.
        let _ = std::fs::write(dir.join("bench.json"), serde_json::to_string_pretty(&all).unwrap_or_default());
        let _ = std::fs::write(dir.join("bench.md"), markdown(&all, seconds, user_clippy));
    }
    println!("\n{}", markdown(&all, seconds, user_clippy));
    if all.iter().any(|o| o.error.is_some() || o.veredicto == "NO VALE") {
        1
    } else if all.iter().any(|o| o.veredicto != "OK") {
        3
    } else {
        0
    }
}

/// Corre un escenario. None si el usuario cerró la escena con Esc.
fn measure(s: &Scenario, root: &Path, seconds: f64) -> Result<Option<Outcome>> {
    let dir = root.join(s.id);
    if dir.exists() {
        return Err(anyhow!("ya existe {}: usá una carpeta nueva", dir.display()));
    }
    std::fs::create_dir_all(dir.join("datos"))?;
    let exe = std::env::current_exe()?;
    // Lo que puede tardar de más: el calentamiento, el último clip y un hilo colgado al cerrar.
    let limit = Duration::from_secs_f64(seconds + 90.0);

    let scene_log = dir.join("escena.jsonl");
    let mut scene = None;
    if let Some(args) = s.scene {
        // Con otro nombre: "clippy" no cuenta como juego.
        let game = root.join("escena.exe");
        if !game.exists() {
            std::fs::copy(&exe, &game)?;
        }
        // Si la suite se cierra de golpe, la escena se termina sola.
        let secs = limit.as_secs() + 60;
        let mut p = Proc::start(Command::new(&game).args([scene::ARG, &secs.to_string()]).args(args), &scene_log)?;
        let start = Instant::now();
        while !read(&scene_log).contains("\"vueltas\"") {
            if let Some(code) = p.done() {
                return if code == scene::CLOSED { Ok(None) } else { Err(anyhow!("la escena no arrancó: {}", read(&scene_log))) };
            }
            if start.elapsed() > Duration::from_secs(40) {
                return Err(anyhow!("la escena no terminó de calibrarse"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_secs(ALONE));
        scene = Some(p);
    }

    let begin = scene::unix_ms();
    let start = Instant::now();
    let mut cmd = Command::new(&exe);
    cmd.args(["--test-soak", &(seconds / 60.0).to_string()]).arg(&dir).args([s.record, CLIP_EVERY]).env("APPDATA", dir.join("datos"));
    cmd.envs(s.env.iter().copied());
    let mut rec = Proc::start(&mut cmd, &dir.join("consola.txt"))?;
    let mut hang = None;
    let error = loop {
        std::thread::sleep(Duration::from_millis(200));
        if rec.done().is_some() {
            break None;
        }
        if scene.as_mut().and_then(|p| p.done()) == Some(scene::CLOSED) {
            return Ok(None);
        }
        if start.elapsed() > limit {
            break Some(format!("la grabadora no terminó en {} s", limit.as_secs()));
        }
        if s.on_demand && hang.is_none() && start.elapsed().as_secs_f64() > seconds / 4.0 {
            println!("  se cuelga la placa a los {:.0} s", start.elapsed().as_secs_f64());
            hang = Some(Proc::start(Command::new(&exe).arg(scene::HANG_ARG), &dir.join("cuelgue.txt"))?);
        }
    };
    let end = scene::unix_ms();
    drop((rec, scene, hang));
    keep_last_clip(&dir);
    if let Some(e) = error {
        return Err(anyhow!(e));
    }
    let report: Value = serde_json::from_str(&read(&dir.join("informe.json"))).context("la grabadora no dejó el informe")?;

    // La escena, sola y mientras se grababa (sin la calibración ni el arranque de la grabadora).
    let seconds: Vec<scene::Second> = read(&scene_log).lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let mean = |from: u64, to: u64| {
        let v: Vec<f64> = seconds.iter().filter(|x| x.hora > from && x.hora <= to).map(|x| x.fps).collect();
        v.iter().sum::<f64>() / v.len().max(1) as f64
    };
    let fps = (mean(begin.saturating_sub((ALONE - 1) * 1000), begin), mean(begin + 3_000, end));
    let mut o = outcome(s, &report, fps, None);
    if let Some(why) = missed_point(s, &o) {
        o.veredicto = "NO VALE".into();
        o.avisos.insert(0, why);
    }
    Ok(Some(o))
}

/// Por qué la corrida no probó lo que dice el escenario, si no lo probó.
fn missed_point(s: &Scenario, o: &Outcome) -> Option<String> {
    if s.full_gpu && !s.on_demand && o.gpu_total_pct < 95.0 {
        return Some(format!("No vale: la placa llegó al {:.0} % y este escenario es con la placa al 100 %.", o.gpu_total_pct));
    }
    if s.scene.is_some() && o.imagenes_nuevas < 5.0 {
        return Some("No vale: la grabadora no vio la escena (¿la tapó otra ventana, u otro Clippy u OBS ya usa el hook?). Mirá su clippy.log.".into());
    }
    None
}

fn read(p: &Path) -> String {
    std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

/// Deja solo el último clip de la corrida: cada uno pesa ~100 MB.
fn keep_last_clip(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir.join("calentamiento"));
    let mut clips = Vec::new();
    // Los del juego van en una carpeta con su nombre.
    let mut folders = vec![dir.to_path_buf()];
    while let Some(d) = folders.pop() {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                folders.push(p);
            } else if p.extension().is_some_and(|x| x == "mp4") {
                clips.push((e.metadata().and_then(|m| m.modified()).ok(), p));
            }
        }
    }
    clips.sort();
    clips.pop();
    for (_, p) in clips {
        let _ = std::fs::remove_file(p);
    }
}

/// Lo que se compara, sacado del informe de la grabadora (`perf::Report`).
fn outcome(s: &Scenario, r: &Value, scene_fps: (f64, f64), error: Option<String>) -> Outcome {
    let num = |path: &str| r.pointer(path).and_then(Value::as_f64).unwrap_or(0.0);
    let int = |path: &str| r.pointer(path).and_then(Value::as_u64).unwrap_or(0);
    let text = |path: &str| r.pointer(path).and_then(Value::as_str).unwrap_or("").to_string();
    let texts = |path: &str| -> Vec<String> {
        let list = r.pointer(path).and_then(Value::as_array);
        list.into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect()
    };
    let freezes = || r["frenos"].as_array().into_iter().flatten();
    Outcome {
        escenario: s.id,
        que: s.what,
        veredicto: if error.is_some() { "SIN MEDIR".into() } else { text("/veredicto") },
        error,
        encoder: text("/encoder"),
        cpu_pct: num("/cpu_pct/prom"),
        gpu_pct: num("/gpu_pct/prom"),
        gpu_total_pct: r.pointer("/gpu_total_nvidia_pct/prom").and_then(Value::as_f64).unwrap_or_else(|| num("/gpu_total_3d_pct/prom")),
        ram_mb: num("/ram_privada_mb/prom"),
        ram_max_mb: num("/ram_privada_mb/max"),
        vram_mb: num("/vram_mb/prom"),
        fps: num("/fps_real/prom"),
        imagenes_nuevas: num("/imagenes_nuevas/prom"),
        cuadros_sin_grabar: int("/cuadros_sin_grabar"),
        segundos_con_tirones: int("/tirones/segundos"),
        causa: text("/tirones/causa"),
        freno_mas_largo_s: freezes().filter_map(|f| f["segundos"].as_f64()).fold(0.0, f64::max),
        volvio: freezes().all(|f| f["volvio"] == true) && r["hilo_colgado"] != true,
        clips_ok: int("/clips_ok"),
        clips_fallidos: texts("/clips_fallidos"),
        escena_fps_sola: scene_fps.0,
        escena_fps_grabando: scene_fps.1,
        // La suite no busca fugas: que la corrida sea corta no hace falta decirlo en cada escenario.
        avisos: texts("/avisos").into_iter().filter(|a| !a.starts_with("La corrida es corta")).collect(),
    }
}

fn markdown(all: &[Outcome], seconds: f64, user_clippy: bool) -> String {
    let mut m = format!("# Benchmarks de la grabadora\n\nClippy {}, {seconds} s por escenario.\n", env!("CARGO_PKG_VERSION"));
    if user_clippy {
        m += "\nHabía otro Clippy grabando a la vez: \"Placa total\" y los fps de la escena incluyen lo que usa ese.\n";
    }
    m += "\n| Escenario | Resultado | Procesador | Placa (Clippy) | Placa total | RAM | Memoria de video | fps grabados | Imágenes nuevas/s | Cuadros sin grabar | Segundos con tirones | Freno más largo | Clips | fps de la escena sin → con Clippy |\n";
    m += "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n";
    for o in all {
        if let Some(e) = &o.error {
            m += &format!("| {} | no se pudo medir: {} |||||||||||||\n", o.escenario, e.replace('|', "/"));
            continue;
        }
        let freeze = match o.freno_mas_largo_s {
            0.0 => "—".to_string(),
            s if o.volvio => format!("{s:.1} s"),
            s => format!("{s:.1} s, no volvió"),
        };
        let scene = if o.escena_fps_grabando > 0.0 { format!("{:.0} → {:.0}", o.escena_fps_sola, o.escena_fps_grabando) } else { "—".into() };
        m += &format!(
            "| {} | {} | {:.1} % | {:.1} % | {:.0} % | {:.0} MB (máx. {:.0}) | {:.0} MB | {:.1} | {:.1} | {} | {} | {freeze} | {} de {} | {scene} |\n",
            o.escenario,
            o.veredicto,
            o.cpu_pct,
            o.gpu_pct,
            o.gpu_total_pct,
            o.ram_mb,
            o.ram_max_mb,
            o.vram_mb,
            o.fps,
            o.imagenes_nuevas,
            o.cuadros_sin_grabar,
            o.segundos_con_tirones,
            o.clips_ok,
            o.clips_ok + o.clips_fallidos.len() as u64,
        );
    }
    m += "\n## Qué es cada escenario y qué hay para revisar\n";
    for o in all {
        m += &format!("\n### {}: {}\n\n{}.\n", o.escenario, o.veredicto, o.que);
        if !o.avisos.is_empty() {
            m += "\n";
        }
        for a in &o.avisos {
            m += &format!("- {a}\n");
        }
    }
    m
}
