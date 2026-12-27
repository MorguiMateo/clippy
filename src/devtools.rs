//! Modos de prueba sin ventana (solo con `--features devtools`; no van en el exe publicado).
//!
//! - `--test <segundos> <carpeta> [game|desktop|mic|juegos|cursor|resolución|grabar|camara|grabar-camara]`: graba, guarda un clip y sale. Con
//!   `grabar` hace además una grabación larga; si la corrida anterior en esa carpeta se cortó en el medio, primero la recupera. Con
//!   `CLIPPY_TEST_ALIGN16=1`, el encoder falla con tamaños que no son múltiplo de 16 (`--test 8 <carpeta> 766`).
//!   Con `CLIPPY_TEST_LOST=<segundos>`, a esos segundos se pierde la placa una vez, como en un reinicio del driver.
//!   Con `CLIPPY_TEST_STALL=<segundos>`, pasado ese tiempo la captura se traba (la duplicación se pierde apenas se abre).
//!   Con `CLIPPY_TEST_HIDDEN=1` hace de cuenta que hay un juego adelante y no llega ninguna imagen después de la primera;
//!   con `CLIPPY_TEST_COVERED=1`, además llega una que cambia todo el monitor cada 2 s, como con el juego tapado por el
//!   escritorio (`--test 70`: tiene que avisar y no dejar de avisar). Con `CLIPPY_LOG_FRAMES=1`, con un juego adelante
//!   anota cada segundo en el log cuántas imágenes llegan y cuántas son del juego.
//! - `--test-soak <minutos> <carpeta> [escenario] [segundos entre clips]`: graba un rato largo midiéndose a sí mismo y
//!   escribe un informe de rendimiento y fugas (ver `perf`).
//!   Con `CLIPPY_TEST_FREEZE=<segundos>`, a esos segundos el hilo de grabación queda colgado para siempre.
//! - `--test-bench <carpeta> [segundos] [escenarios]`: corre la grabadora en varias situaciones, una por una, y las compara
//!   (ver `bench`). `--test-scene` es la imagen que se graba y `--test-gpu-hang` cuelga la placa (ver `bench::scene`).
//! - `--test-restart [vueltas] <carpeta>`: arranca y cierra la grabadora varias veces en el mismo proceso y cuenta los
//!   hilos y handles que quedan después de cada vuelta (ver `perf::restart`).
//! - `--test-mic`: cuánto audio entrega cada micrófono en 3 s.
//! - `--test-download`: descarga la versión publicada como el botón "Actualizar".
//! - `--test-export`, `--test-frame`, `--test-strip`, `--test-covers`, `--test-sounds`: ver `editor::devtools`.
//! - `--test-tone <hz> <segundos> [volumen] [salida]`: un programa que hace sonar un tono, para que haga de juego, de Discord o de
//!   música (una copia del exe con ese nombre). Con `CLIPPY_TEST_SOUNDS=<pid>`, la grabadora solo oye lo que abrió ese proceso;
//!   `CLIPPY_TEST_GAME=<pid>` y `CLIPPY_TEST_MIC=<pid>` hacen de juego y de micrófono (ver `record::sounds`).
//! - `--test-hook <segundos>`: engancha con el hook de OBS el juego de mentira de `--test-fullscreen` (con `chica` no
//!   tapa la pantalla) y anota cada segundo el color del centro de la imagen que llega.
//! - `--test-fullscreen <ancho>x<alto> <segundos> [alttab] [oculto] [sinbordes] [chica]`: un juego de mentira en pantalla completa
//!   exclusiva (D3D11, cambia el modo de video como una resolución estirada) que cambia de color en cada cuadro; con
//!   `sinbordes`, en una ventana sin bordes del tamaño del monitor (con `CLIPPY_TEST_HIDDEN=1` en la grabadora, el monitor
//!   no lo ve y se usa el hook de OBS); con `alttab`, cada
//!   6 s sale 2 s y vuelve; con `oculto`, pide que no se capture su ventana, como VALORANT a veces. Para que cuente como
//!   juego, corré una copia del exe con otro nombre ("clippy" no es juego).

use std::sync::Arc;
use std::time::Duration;

use crate::record::{audio, clock};

/// Una ventana sin bordes de `w`x`h` arriba a la izquierda, como la de un juego. Con `front`, queda adelante.
pub fn game_window(w: u32, h: u32, front: bool) -> windows::Win32::Foundation::HWND {
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_MENU};
    use windows::Win32::UI::WindowsAndMessaging::*;

    extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, wp, lp) }
    }
    unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        let class = w!("ClippyPruebaPantallaCompleta");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: class, ..Default::default() });
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, class, WS_POPUP | WS_VISIBLE, 0, 0, w as i32, h as i32, None, None, inst, None).unwrap();
        // Windows no deja tomar el foco a un programa abierto desde atrás: un Alt suelto se lo permite (como un juego que
        // se abre desde su launcher).
        if front {
            keybd_event(VK_MENU.0 as u8, 0, Default::default(), 0);
            keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_KEYUP, 0);
        }
        let _ = SetForegroundWindow(hwnd);
        hwnd
    }
}

/// Atiende los mensajes pendientes de las ventanas de este hilo.
pub fn pump_messages() {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Tamaño del monitor principal.
pub fn screen_size() -> (u32, u32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe { (GetSystemMetrics(SM_CXSCREEN) as u32, GetSystemMetrics(SM_CYSCREEN) as u32) }
}

/// Devuelve el código de salida si `args` pide un modo de prueba.
pub fn run(args: &[String]) -> Option<i32> {
    let at = |flag: &str| args.iter().position(|a| a == flag);
    if at("--test-download").is_some() {
        return Some(test_download());
    }
    if let Some(i) = at("--test-hook") {
        return Some(crate::record::test_hook(&args[i + 1..]));
    }
    if let Some(i) = at("--test-fullscreen") {
        return Some(test_fullscreen(&args[i + 1..]));
    }
    if let Some(i) = at("--test-soak") {
        return Some(crate::perf::soak(&args[i + 1..]));
    }
    if let Some(i) = at("--test-bench") {
        return Some(crate::bench::run(&args[i + 1..]));
    }
    if let Some(i) = at(crate::bench::scene::ARG) {
        return Some(crate::bench::scene::run(&args[i + 1..]));
    }
    if at(crate::bench::scene::HANG_ARG).is_some() {
        return Some(crate::bench::scene::hang_gpu());
    }
    if let Some(i) = at("--test-restart") {
        return Some(crate::perf::restart(&args[i + 1..]));
    }
    if let Some(i) = at("--test-tone") {
        return Some(crate::record::sounds::tone(&args[i + 1..]));
    }
    if at("--test-mic").is_some() {
        return Some(test_mic());
    }
    if let Some(i) = args.iter().position(|a| a == "--test-export" || a == "--test-frame" || a == "--test-strip" || a == "--test-covers" || a == "--test-sounds") {
        return Some(crate::editor::devtools::test_cli(&args[i..]));
    }
    at("--test").map(|i| test_mode(&args[i + 1..]))
}

fn test_download() -> i32 {
    // Prueba: descargar la versión publicada como lo hace el botón "Actualizar".
    let url = crate::app::update::load().url.unwrap_or_default();
    match crate::app::update::download(&url) {
        Ok(p) => println!("OK {} ({} bytes)", p.display(), std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0)),
        Err(e) => println!("ERROR {e}"),
    }
    0
}

fn test_mic() -> i32 {
    // Prueba: cuánto audio entrega cada micrófono en 3 s.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let mut devs = vec![(String::new(), "Predeterminado".to_string())];
    devs.extend(audio::capture_devices());
    for (id, name) in devs {
        match audio::Audio::open(audio::Source::Mic(id)) {
            Ok(mut a) => {
                let mut buf = audio::AudioBuf::default();
                let t0 = clock::now_100ns();
                for _ in 0..60 {
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = a.poll(&mut buf, t0);
                }
                let (frames, peak) = buf.stats();
                println!("{name}: {frames} muestras, pico {peak}");
            }
            Err(e) => println!("{name}: error {e}"),
        }
    }
    0
}

/// `clippy --test <segundos_a_esperar> <carpeta> [game|desktop|mic|juegos|cursor|720|1080|1440]`: graba, guarda un clip y sale (para pruebas).
/// Cambia el modo de video del monitor principal solo mientras dura la prueba (None = el de siempre).
fn set_mode(size: Option<(u32, u32)>) -> windows::Win32::Graphics::Gdi::DISP_CHANGE {
    use windows::Win32::Graphics::Gdi::*;
    let dm = size.map(|(w, h)| DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
        dmPelsWidth: w,
        dmPelsHeight: h,
        ..Default::default()
    });
    unsafe { ChangeDisplaySettingsW(dm.as_ref().map(|d| d as *const _), CDS_FULLSCREEN) }
}

/// La configuración de una prueba de grabación: la de `config.json`, guardando en `dir`, sin el sonido de guardado y con
/// lo que cambie `scenario` (game|desktop|mic|juegos|cursor|hevc|grabar|camara|grabar-camara o una resolución).
pub fn test_config(dir: std::path::PathBuf, scenario: Option<&str>) -> crate::config::Config {
    let mut cfg = crate::config::load();
    cfg.output_dir = dir;
    cfg.sound_on_save = false;
    match scenario {
        Some("game") => (cfg.game_audio, cfg.desktop_audio) = (true, false),
        Some("desktop") => (cfg.game_audio, cfg.desktop_audio) = (false, true),
        Some("mic") => (cfg.game_audio, cfg.desktop_audio, cfg.mic_audio) = (false, false, true),
        Some("juegos") => cfg.capture_mode = crate::config::CaptureMode::GamesOnly,
        Some("cursor") => cfg.cursor = true,
        Some("hevc") => cfg.video.codec = crate::config::Codec::Hevc,
        // Siempre, o solo mientras se graba de largo. Va con CLIPPY_TEST_CAMERA: no prende la de verdad.
        Some(s @ ("camara" | "grabar-camara")) if std::env::var_os("CLIPPY_TEST_CAMERA").is_some() => {
            cfg.camera.when = if s == "camara" { crate::config::CameraWhen::Always } else { crate::config::CameraWhen::Recording }
        }
        // Un número: la resolución del clip (lado corto en px).
        Some(r) if r.parse::<u32>().is_ok() => cfg.video.resolution = r.parse().unwrap(),
        _ => {}
    }
    cfg
}

/// Los escenarios que además graban de largo.
pub fn records(scenario: Option<&str>) -> bool {
    matches!(scenario, Some("grabar" | "grabar-camara"))
}

fn test_mode(args: &[String]) -> i32 {
    let wait: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(8);
    let dir = args.get(1).map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let scenario = args.get(2).map(|s| s.as_str());
    let cfg = test_config(dir, scenario);
    for p in crate::record::recover(&cfg.output_dir) {
        println!("grabación recuperada: {}", p.display());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let notify: crate::record::recorder::Notify = Arc::new(move |e| {
        let _ = tx.send(e);
    });
    let rec = crate::record::recorder::Recorder::start(cfg, records(scenario), notify);
    // Con CLIPPY_TEST_MODE="1280x960", a los 2 s el monitor principal pasa a ese modo como lo haría un juego en
    // pantalla completa (resolución estirada); Windows lo devuelve al guardar el clip o al salir.
    let mode = std::env::var("CLIPPY_TEST_MODE").ok().and_then(|m| m.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))));
    if let Some(m) = mode {
        std::thread::sleep(Duration::from_secs(2));
        println!("modo {}x{}: {:?}", m.0, m.1, set_mode(Some(m)));
    }
    std::thread::sleep(Duration::from_secs(wait));
    rec.save();
    if mode.is_some() {
        set_mode(None);
    }
    // El clip se guarda con la grabación andando; un momento después se la termina, y se espera a los dos.
    let mut left = 1;
    if records(scenario) {
        std::thread::sleep(Duration::from_secs(2));
        rec.record(false);
        left += 1;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(crate::record::recorder::Event::Started(d)) => println!("encoder: {d:?}"),
            Ok(crate::record::recorder::Event::Game(g)) => println!("juego: {}", g.as_deref().unwrap_or("ninguno")),
            Ok(crate::record::recorder::Event::GameHidden(Some(m))) => println!("no se ve el juego: {m}"),
            Ok(crate::record::recorder::Event::GameHidden(None)) => println!("se ve el juego otra vez"),
            Ok(crate::record::recorder::Event::Saved(p)) => {
                println!("OK {}", p.display());
                left -= 1;
            }
            Ok(crate::record::recorder::Event::RecordStarted) => println!("empezó la grabación"),
            Ok(crate::record::recorder::Event::Recorded { path, stopped }) => {
                println!("GRABACIÓN {}{}", path.display(), stopped.map_or(String::new(), |w| format!(" (se paró sola: {w})")));
                left -= 1;
            }
            Ok(crate::record::recorder::Event::RecordNote(m)) => println!("aviso: {m}"),
            Ok(crate::record::recorder::Event::Camera(m)) => println!("cámara: {}", m.as_deref().unwrap_or("anda")),
            Ok(crate::record::recorder::Event::Recovered(_)) => {}
            Ok(crate::record::recorder::Event::RecordFailed(e)) => {
                println!("ERROR al grabar: {e}");
                return 1;
            }
            Ok(crate::record::recorder::Event::SaveFailed(e)) | Ok(crate::record::recorder::Event::Error(e)) => {
                println!("ERROR {e}");
                return 1;
            }
            Err(_) => {}
        }
        if left == 0 {
            return 0;
        }
    }
    println!("ERROR timeout");
    2
}

fn test_fullscreen(args: &[String]) -> i32 {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    let size = args.first().and_then(|s| s.split_once('x')).and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    // Con "sinbordes", una ventana sin bordes que tapa justo el monitor principal (al tamaño de su escritorio, no de
    // `size`) y presenta con el modelo flip, como los juegos de hoy: así Windows la puede mandar directo a la pantalla.
    // Con "chica", lo mismo en una ventana de 640x360 en una esquina: no tapa la pantalla ni necesita estar adelante
    // (para `--test-hook`).
    let small = args.iter().any(|a| a == "chica");
    let borderless = small || args.iter().any(|a| a == "sinbordes");
    let (w, h): (u32, u32) = if small {
        (640, 360)
    } else if borderless {
        screen_size()
    } else {
        size.unwrap_or((1920, 1080))
    };
    unsafe {
        let hwnd = game_window(w, h, !small);
        if args.iter().any(|a| a == "oculto") {
            println!("no se deja capturar: {:?}", SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE));
        }
        let mode = DXGI_MODE_DESC {
            Width: w,
            Height: h,
            RefreshRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ..Default::default()
        };
        let desc = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: mode,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            OutputWindow: hwnd,
            Windowed: true.into(),
            SwapEffect: if borderless { DXGI_SWAP_EFFECT_FLIP_DISCARD } else { DXGI_SWAP_EFFECT_DISCARD },
            Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH.0 as u32,
        };
        let (mut sc, mut dev, mut ctx) = (None, None, None);
        D3D11CreateDeviceAndSwapChain(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&desc),
            Some(&mut sc),
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .unwrap();
        let (sc, dev, ctx): (IDXGISwapChain, ID3D11Device, ID3D11DeviceContext) = (sc.unwrap(), dev.unwrap(), ctx.unwrap());
        println!("ventana {w}x{h}");
        if !borderless {
            println!("pantalla completa: {:?}", sc.SetFullscreenState(true, None));
            println!("modo {w}x{h}: {:?}", sc.ResizeTarget(&mode));
        }
        // Con "alttab", cada 6 s sale 2 s de la pantalla completa (minimizado), como un Alt+Tab, y vuelve.
        let alttab = args.iter().any(|a| a == "alttab");
        let mut out = false;
        let start = std::time::Instant::now();
        let mut frame = 0u64;
        while start.elapsed() < Duration::from_secs(secs) {
            pump_messages();
            let secs_in = start.elapsed().as_secs_f32();
            let want_out = alttab && secs_in > 3.0 && secs_in % 6.0 >= 4.0;
            if want_out != out {
                out = want_out;
                if out {
                    let _ = sc.SetFullscreenState(false, None);
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                } else {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                    if !borderless {
                        let _ = sc.SetFullscreenState(true, None);
                        let _ = sc.ResizeTarget(&mode);
                    }
                }
                println!("{:.1} s: {}", secs_in, if out { "Alt+Tab afuera" } else { "vuelve al juego" });
            }
            let d = sc.GetDesc().unwrap_or_default();
            if (d.BufferDesc.Width, d.BufferDesc.Height) != (w, h) {
                let _ = sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH);
            }
            let back: ID3D11Texture2D = sc.GetBuffer(0).unwrap();
            let mut rtv = None;
            dev.CreateRenderTargetView(&back, None, Some(&mut rtv)).unwrap();
            let t = start.elapsed().as_secs_f32();
            ctx.ClearRenderTargetView(&rtv.unwrap(), &[(t * 0.7).fract(), 0.2, (t * 0.3).fract(), 1.0]);
            let _ = sc.Present(1, DXGI_PRESENT(0));
            frame += 1;
        }
        let _ = sc.SetFullscreenState(false, None);
        println!("{frame} cuadros en {secs} s");
    }
    0
}
