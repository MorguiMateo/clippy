//! Proceso principal: ícono en la bandeja, tecla rápida y control de la grabadora.
//! No carga nada de interfaz gráfica: los ajustes se abren en otro proceso (`--settings`).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::autostart;
use super::keys::hotkey_name;
use super::status::{self, Status};
use super::mode::{tray_running, Mode, Window, TRAY_CLASS, TRAY_MUTEX, WM_HOTKEY_SUSPEND, WM_RECORD, WM_REC_EVENT, WM_RELOAD, WM_TRAY, WM_UPDATE, WM_VERSION};
use super::update;
use crate::config::{self, Config, GlobalAction, Video};
use crate::log::log;
use crate::record::recover;
use crate::record::recorder::{Event, Notify, Recorder};
use crate::ui_kit::icon::{self, Light};
use crate::ui_kit::{sound, theme::fmt_secs, window::open_folder};

const ID_TOGGLE: usize = 10;
const ID_SAVE: usize = 11;
const ID_SETTINGS: usize = 12;
const ID_FOLDER: usize = 13;
const ID_EXIT: usize = 14;
const ID_EDITOR: usize = 15;
const ID_MIC: usize = 16;
const ID_RECORD: usize = 17;
const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;

static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: RefCell<u32> = const { RefCell::new(0) };
}

struct App {
    hwnd: HWND,
    cfg: Config,
    rec: Option<Recorder>,
    /// El video y el monitor con que empezó `rec`: si cambian, hay que empezar de nuevo.
    started: (Video, String),
    /// Se pidió una grabación larga.
    recording: bool,
    /// Uno por cada `Light`, en su orden.
    icons: [HICON; 3],
    /// Con qué graba, qué juego y por qué no puede (lo muestra también la ventana principal).
    status: Status,
    /// Clip de la última notificación: un clic en ella lo abre en el editor (None: las otras abren Clippy).
    balloon_clip: Option<std::path::PathBuf>,
}

/// `background`: arrancar sin abrir la ventana (inicio automático con Windows).
pub fn run(background: bool) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // Una sola instancia: si ya está corriendo una versión anterior desde otro .exe, este la reemplaza; si no,
        // se abren sus ajustes. Se mira antes de tomar el candado: tenerlo abierto haría creer que la vieja sigue.
        if tray_running() {
            if !update::replace_running() {
                open_settings();
            }
            return;
        }
        let _mutex = CreateMutexW(None, true, TRAY_MUTEX);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            open_settings();
            return;
        }

        update::cleanup();
        autostart::repair();
        let first_run = !config::exists();
        let cfg = config::load();
        if first_run {
            let _ = config::save(&cfg);
        }

        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: TRAY_CLASS, ..Default::default() };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            TRAY_CLASS,
            w!("ClippyHost"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        ) else {
            log("no se pudo crear la ventana principal");
            return;
        };
        TASKBAR_CREATED.with(|t| *t.borrow_mut() = RegisterWindowMessageW(w!("TaskbarCreated")));

        let size = GetSystemMetrics(SM_CXSMICON).max(16) as u32;
        let app = App {
            hwnd,
            cfg: cfg.clone(),
            rec: None,
            started: Default::default(),
            recording: false,
            icons: [Light::Off, Light::On, Light::Recording].map(|l| icon::hicon(size, l)),
            status: Status::default(),
            balloon_clip: None,
        };
        app.tray(NIM_ADD);
        status::save(&app.status);
        APP.with(|a| *a.borrow_mut() = Some(app));
        with_app(|a| a.apply(cfg.clone(), true));
        log("Clippy iniciado");
        // Las grabaciones que quedaron sin cerrar se arreglan aparte: pueden ser archivos grandes.
        {
            let (notify, dir) = (notifier(hwnd), cfg.output_dir.clone());
            std::thread::spawn(move || recover(&dir).into_iter().for_each(|p| notify(Event::Recovered(p))));
        }
        if first_run {
            let key = hotkey_name(cfg.hotkey_vk, cfg.hotkey_mods);
            with_app(|a| {
                let secs = fmt_secs(cfg.seconds);
                a.balloon(
                    "Clippy is ready",
                    &format!("Press {key} to save the last {secs}. Clippy stays here, in the tray."),
                    false,
                )
            });
        }
        if first_run || !background {
            open_settings();
        }
        // Versiones nuevas: una consulta como mucho por día, en segundo plano.
        {
            let h = hwnd.0 as isize;
            update::watch(move || {
                let _ = PostMessageW(HWND(h as *mut _), WM_UPDATE, WPARAM(0), LPARAM(0));
            });
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut b| b.as_mut().map(f)))
}

fn notifier(hwnd: HWND) -> Notify {
    let h = hwnd.0 as isize;
    Arc::new(move |ev| {
        if let Ok(mut q) = EVENTS.lock() {
            q.push_back(ev);
        }
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_REC_EVENT, WPARAM(0), LPARAM(0));
        }
    })
}

impl App {
    fn apply(&mut self, new: Config, startup: bool) {
        let keys = |c: &Config| (GlobalAction::ALL.map(|a| c.hotkey(a)), c.enabled);
        let hotkey_changed = keys(&new) != keys(&self.cfg);
        self.cfg = new;
        self.sync_recorder();
        if hotkey_changed || startup {
            let failed = self.register_hotkeys();
            if !failed.is_empty() {
                let k = failed.join(", ");
                self.balloon(
                    "Key in use",
                    &format!("Another program is using {k}. Pick another one in Settings."),
                    true,
                );
            }
        }
        self.tray(NIM_MODIFY);
    }

    /// Deja la grabadora andando con los ajustes de ahora, o cerrada si no hay nada que grabar.
    fn sync_recorder(&mut self) {
        let needed = self.cfg.enabled || self.recording;
        let wanted = (self.cfg.video, self.cfg.monitor.clone());
        // Con otra calidad (o para tomar la resolución de otro monitor) hay que empezar de nuevo. Eso cortaría una grabación
        // larga: se espera a que termine.
        let stale = !self.recording && self.started != wanted;
        if let Some(r) = self.rec.as_ref().filter(|_| needed && !stale) {
            // Duración, audio, carpeta: se aplican sin perder lo ya grabado.
            r.update(self.cfg.clone());
            return;
        }
        self.rec = None; // detiene la grabadora anterior
        self.set_status(Status { recording: self.status.recording, ..Status::default() });
        if needed {
            self.started = wanted;
            self.rec = Some(Recorder::start(self.cfg.clone(), self.recording, notifier(self.hwnd)));
        }
    }

    /// Empieza o termina una grabación larga.
    fn record(&mut self, on: bool) {
        if on == self.recording {
            return;
        }
        log(if on { "se pidió empezar a grabar" } else { "se pidió terminar la grabación" });
        self.recording = on;
        if let Some(r) = &self.rec {
            r.record(on);
        }
        if !on {
            self.set_status(Status { recording: None, ..self.status.clone() });
        }
        self.sync_recorder();
        self.tray(NIM_MODIFY);
    }

    fn unregister_all(&self) {
        unsafe {
            for a in GlobalAction::ALL {
                let _ = UnregisterHotKey(self.hwnd, a.id());
            }
        }
    }

    /// Registra los atajos globales. Devuelve los nombres de los que no se pudieron usar.
    fn register_hotkeys(&mut self) -> Vec<String> {
        self.unregister_all();
        let (mut ok, mut failed) = (Vec::new(), Vec::new());
        for a in GlobalAction::ALL {
            let (vk, mods) = self.cfg.hotkey(a);
            // Guardar clip solo mientras graba; los demás, siempre.
            if vk == 0 || (a == GlobalAction::SaveClip && !self.cfg.enabled) {
                continue;
            }
            let name = hotkey_name(vk, mods);
            match unsafe { RegisterHotKey(self.hwnd, a.id(), HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0), vk) } {
                Ok(()) => ok.push(name),
                Err(e) => {
                    log(&format!("no se pudo registrar el atajo {name}: {e}"));
                    failed.push(name);
                }
            }
        }
        log(&format!("atajos registrados: {}", if ok.is_empty() { "ninguno".into() } else { ok.join(", ") }));
        failed
    }

    fn tip(&self) -> String {
        if let Some(e) = &self.status.error {
            return format!("Clippy · error: {e}");
        }
        let mut t = String::from("Clippy");
        if self.status.recording.is_some() {
            t.push_str(" · recording");
        }
        if self.cfg.enabled {
            let (key, secs) = (hotkey_name(self.cfg.hotkey_vk, self.cfg.hotkey_mods), fmt_secs(self.cfg.seconds));
            t.push_str(&format!(" · {key} saves the last {secs}"));
        } else {
            t.push_str(" · clips paused");
        }
        if let Some(g) = &self.status.game {
            t.push_str(&format!(" · game: {g}"));
        }
        if self.status.hidden.is_some() {
            t.push_str(" · can't see the game");
        }
        t
    }

    fn light(&self) -> Light {
        if self.status.error.is_some() {
            Light::Off
        } else if self.status.recording.is_some() {
            Light::Recording
        } else if self.cfg.enabled {
            Light::On
        } else {
            Light::Off
        }
    }

    fn nid(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    fn tray(&self, op: NOTIFY_ICON_MESSAGE) {
        let mut n = self.nid();
        n.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        n.uCallbackMessage = WM_TRAY;
        n.hIcon = self.icons[self.light() as usize];
        set_wstr(&mut n.szTip, &self.tip());
        unsafe {
            let _ = Shell_NotifyIconW(op, &n);
        }
    }

    fn balloon(&mut self, title: &str, text: &str, warn: bool) {
        self.balloon_clip = None;
        self.notify(title, text, if warn { NIIF_WARNING } else { NIIF_INFO });
    }

    fn notify(&self, title: &str, text: &str, flags: NOTIFY_ICON_INFOTIP_FLAGS) {
        let mut n = self.nid();
        n.uFlags = NIF_INFO;
        set_wstr(&mut n.szInfoTitle, title);
        set_wstr(&mut n.szInfo, text);
        n.dwInfoFlags = flags;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &n);
        }
    }

    /// Avisa que se guardó `clip`. Sin el sonido de Windows: el de Clippy ya sonó (si está prendido).
    fn saved(&mut self, clip: std::path::PathBuf) {
        if !self.cfg.notify_on_save {
            return;
        }
        let secs = fmt_secs(self.cfg.seconds);
        let what = match &self.status.game {
            Some(g) => format!("{g} · last {secs}"),
            None => format!("Last {secs}"),
        };
        match &self.status.hidden {
            Some(why) => self.notify("Clip saved without the game", &format!("{why} Click to open it in the editor."), NIIF_WARNING | NIIF_NOSOUND),
            None => self.notify("Clip saved", &format!("{what}. Click to open it in the editor."), NIIF_INFO | NIIF_NOSOUND),
        }
        self.balloon_clip = Some(clip);
    }

    /// Avisa que quedó guardada la grabación `file`. El sonido de Clippy ya sonó.
    fn recorded(&mut self, file: std::path::PathBuf) {
        if self.cfg.notify_on_save {
            self.notify("Recording saved", &format!("{}. Click to open it in the editor.", stem(&file)), NIIF_INFO | NIIF_NOSOUND);
            self.balloon_clip = Some(file);
        }
    }

    fn save_clip(&self) {
        match &self.rec {
            Some(r) => r.save(),
            None => log("guardar: se descarta, la grabadora no está andando"),
        }
    }

    fn toggle(&mut self) {
        let mut c = self.cfg.clone();
        c.enabled = !c.enabled;
        let _ = config::save(&c);
        self.apply(c, false);
    }

    /// Cambia el estado y, si es otro, lo deja escrito para la ventana principal.
    fn set_status(&mut self, s: Status) {
        if s != self.status {
            self.status = s;
            status::save(&self.status);
        }
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::Started(d) => {
                self.set_status(Status { device: Some(d), error: None, ..self.status.clone() });
                self.tray(NIM_MODIFY);
            }
            Event::Game(game) => {
                self.set_status(Status { game, ..self.status.clone() });
                self.tray(NIM_MODIFY);
            }
            Event::GameHidden(hidden) => {
                // El globo sale al dejar de verse el juego, no si cambia el motivo ni en cada reintento.
                let new = self.status.hidden.is_none() && hidden.is_some();
                self.set_status(Status { hidden: hidden.clone(), ..self.status.clone() });
                self.tray(NIM_MODIFY);
                if let Some(why) = hidden.filter(|_| new) {
                    self.balloon("Clippy can't see the game", &why, true);
                }
            }
            // El sonido lo reproduce la grabadora al instante; acá, la notificación.
            Event::Saved(p) => self.saved(p),
            Event::SaveFailed(e) => self.balloon("Couldn't save the clip", &e, true),
            Event::RecordStarted => {
                // Si la grabadora tuvo que empezar de nuevo, es la misma grabación.
                if self.recording && self.status.recording.is_none() {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    self.set_status(Status { recording: Some(now), ..self.status.clone() });
                    self.tray(NIM_MODIFY);
                }
            }
            Event::Recorded { path, stopped: Some(why) } => {
                self.record(false);
                self.balloon("The recording stopped", &format!("{why} What was recorded is saved."), true);
                self.balloon_clip = Some(path);
            }
            Event::Recorded { path, stopped: None } => {
                // Si se sigue grabando es solo una parte (cambió la pantalla del juego, se perdió la placa): no se avisa.
                if !self.recording {
                    self.recorded(path);
                }
            }
            Event::RecordFailed(e) => {
                self.record(false);
                self.balloon("Couldn't record", &e, true);
            }
            Event::RecordNote(m) => self.balloon("Recording", &m, true),
            Event::Camera(camera) => {
                self.set_status(Status { camera: camera.clone(), ..self.status.clone() });
                if let Some(why) = camera {
                    self.balloon("The camera isn't in the video", &format!("{why} Everything else keeps recording."), true);
                }
            }
            Event::Recovered(p) => {
                self.balloon("Recording recovered", &format!("Clippy closed before finishing {}. Everything up to then is saved. Click to open it.", stem(&p)), false);
                self.balloon_clip = Some(p);
            }
            Event::Error(e) => {
                // El globo sale al pasar de grabar a error, no si cambia el motivo mientras se reintenta.
                let new = self.status.error.is_none();
                self.set_status(Status { device: None, error: Some(e.clone()), ..self.status.clone() });
                self.tray(NIM_MODIFY);
                if new {
                    self.balloon(
                        "Clippy can't record",
                        &format!("{e}\nIt retries by itself."),
                        true,
                    );
                }
            }
        }
    }

    /// Cierra todo: grabadora, editor y ventana principal.
    fn quit(&mut self) {
        Window::Editor.close();
        Window::Settings.close();
        self.rec = None;
        unsafe {
            self.unregister_all();
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.nid());
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Nombre de un archivo, sin la extensión.
fn stem(p: &std::path::Path) -> String {
    p.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

fn set_wstr(dst: &mut [u16], s: &str) {
    let v: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..v.len()].copy_from_slice(&v);
    dst[v.len()] = 0;
}

fn open_settings() {
    Mode::Settings.launch();
}

fn open_editor() {
    Mode::Editor(None).launch();
}

fn show_menu(hwnd: HWND) {
    let Some((enabled, key, recording, record_key)) = with_app(|a| {
        let name = |g: GlobalAction| match a.cfg.hotkey(g) {
            (0, _) => String::new(),
            (vk, mods) => hotkey_name(vk, mods),
        };
        (a.cfg.enabled, name(GlobalAction::SaveClip), a.recording, name(GlobalAction::Record))
    }) else {
        return;
    };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        // El editor va primero y en negrita: es lo que más se usa después de grabar.
        let item = |s: &str| HSTRING::from(s);
        let _ = AppendMenuW(menu, MF_STRING, ID_EDITOR, &item("Open clip editor"));
        let _ = SetMenuDefaultItem(menu, ID_EDITOR as u32, 0);
        let save_label = HSTRING::from(format!("Save clip now\t{key}"));
        let save_flags = if enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, save_flags, ID_SAVE, &save_label);
        let record = if recording { "Stop recording" } else { "Start recording" };
        let _ = AppendMenuW(menu, MF_STRING, ID_RECORD, &item(&format!("{record}\t{record_key}")));
        let _ = AppendMenuW(menu, MF_STRING, ID_FOLDER, &item("Open clips folder"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let check = if enabled { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(menu, MF_STRING | check, ID_TOGGLE, &item("Clips"));
        let mic = with_app(|a| a.cfg.mic_audio).unwrap_or(false);
        let _ = AppendMenuW(menu, MF_STRING | if mic { MF_CHECKED } else { MF_UNCHECKED }, ID_MIC, &item("Microphone"));
        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, &item("Open Clippy"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, &item("Quit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        run_command(cmd.0 as usize);
    }
}

fn run_command(id: usize) {
    match id {
        ID_TOGGLE => {
            with_app(|a| a.toggle());
        }
        ID_SAVE => {
            with_app(|a| a.save_clip());
        }
        ID_RECORD => {
            with_app(|a| a.record(!a.recording));
        }
        ID_SETTINGS => open_settings(),
        ID_EDITOR => open_editor(),
        ID_MIC => {
            with_app(|a| {
                let mut c = a.cfg.clone();
                c.mic_audio = !c.mic_audio;
                let _ = config::save(&c);
                a.apply(c, false);
            });
        }
        ID_FOLDER => open_clips_folder(),
        ID_EXIT => {
            with_app(|a| a.quit());
        }
        _ => {}
    }
}

fn open_clips_folder() {
    if let Some(d) = with_app(|a| a.cfg.output_dir.clone()) {
        open_folder(&d);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match (lp.0 & 0xFFFF) as u32 {
                WM_LBUTTONUP => open_settings(),
                NIN_BALLOONUSERCLICK => match with_app(|a| a.balloon_clip.take()).flatten() {
                    Some(clip) => Mode::Editor(Some(clip)).launch(),
                    None => open_settings(),
                },
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            match GlobalAction::from_id(wp.0 as i32) {
                Some(GlobalAction::SaveClip) => {
                    // Cuánto esperó el atajo en la cola: si es mucho, el bucle de la bandeja estuvo trabado.
                    let queued = GetTickCount().wrapping_sub(GetMessageTime() as u32);
                    log(&format!("guardar: llegó el atajo (esperó {queued} ms en la cola de la bandeja)"));
                    if with_app(|a| a.save_clip()).is_none() {
                        log("guardar: se descarta el atajo, la bandeja estaba ocupada con otra cosa");
                    }
                }
                Some(GlobalAction::Record) => {
                    with_app(|a| a.record(!a.recording));
                }
                Some(GlobalAction::ToggleClips) => {
                    // Desde el juego no se ve la bandeja: avisar con un sonido.
                    with_app(|a| {
                        a.toggle();
                        if a.cfg.enabled {
                            sound::play_resumed();
                        } else {
                            sound::play_paused();
                        }
                    });
                }
                Some(GlobalAction::OpenEditor) => open_editor(),
                Some(GlobalAction::OpenFolder) => open_clips_folder(),
                None => {}
            }
            LRESULT(0)
        }
        WM_UPDATE => {
            if let Some((v, _)) = update::available() {
                with_app(|a| {
                    a.balloon(
                        "A new version of Clippy is out",
                        &format!("Version {v} is ready. Click here to update."),
                        false,
                    )
                });
            }
            LRESULT(0)
        }
        WM_VERSION => LRESULT(update::version_code(update::current()) as isize),
        WM_RELOAD => {
            let cfg = config::load();
            with_app(|a| a.apply(cfg, false));
            LRESULT(0)
        }
        WM_RECORD => {
            with_app(|a| a.record(wp.0 == 1));
            LRESULT(0)
        }
        WM_HOTKEY_SUSPEND => {
            with_app(|a| {
                if wp.0 == 1 {
                    log("atajos suspendidos: Ajustes está esperando una tecla nueva");
                    a.unregister_all();
                } else {
                    a.register_hotkeys();
                }
            });
            LRESULT(0)
        }
        WM_REC_EVENT => {
            let evs: Vec<Event> = EVENTS.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default();
            for ev in evs {
                with_app(|a| a.handle_event(ev));
            }
            LRESULT(0)
        }
        // wparam 0: se canceló el apagado de Windows, así que se sigue grabando.
        WM_ENDSESSION if wp.0 == 0 => LRESULT(0),
        WM_CLOSE | WM_ENDSESSION => {
            // `taskkill /IM Clippy.exe` o apagado de Windows: salir prolijo.
            with_app(|a| a.quit());
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            let tc = TASKBAR_CREATED.with(|t| *t.borrow());
            if tc != 0 && msg == tc {
                // Explorer se reinició: volver a poner el ícono.
                with_app(|a| a.tray(NIM_ADD));
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}
