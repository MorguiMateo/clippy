//! Captura del juego con el hook de OBS Studio (`graphics-hook64.dll`, firmado por OBS y aceptado por los anticheats,
//! Vanguard incluido): el respaldo de Desktop Duplication cuando el juego está adelante y no llegan sus imágenes del
//! monitor. Pasa con resolución estirada y el monitor desactivado en el Administrador de dispositivos (Windows manda el
//! juego a la pantalla por un plano propio y Desktop Duplication ve el escritorio de atrás) y cuando el juego pide que
//! no se capture su ventana.
//!
//! El hook copia cada imagen que el juego presenta (a lo sumo una por cuadro del video) a una textura compartida en la
//! placa, antes de que llegue a Windows: no cambia cómo el juego llega a la pantalla, así que no suma retraso. Lo carga
//! en el juego `inject-helper64.exe` de OBS en modo compatible con anticheats (`SetWindowsHookEx`, como OBS con
//! "Usar hook compatible con anticheat"). Los dos van adentro del exe (`vendor/obs-hook`): no hace falta tener OBS.
//!
//! El protocolo es el de `shared/obs-hook-config/graphics-hook-info.h` de OBS 32 (hook 1.8): eventos, mutex, memoria
//! compartida y un pipe para su registro, con nombre más el PID del juego.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, ERROR_MORE_DATA, ERROR_PIPE_CONNECTED, HANDLE, HMODULE, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDeviceAndSwapChain, ID3D11Device, ID3D11Texture2D, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_MODE_DESC, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGISwapChain, IDXGISwapChain1, DXGI_SWAP_CHAIN_DESC, DXGI_USAGE_RENDER_TARGET_OUTPUT};
use windows::Win32::Security::{
    InitializeSecurityDescriptor, SetSecurityDescriptorDacl, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
};
use windows::Win32::Storage::FileSystem::{ReadFile, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GetModuleHandleW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
};
use windows::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE, PIPE_WAIT};
use windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE_UNKNOWN;
use windows::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows::Win32::System::Threading::{
    CreateMutexW, IsWow64Process2, OpenEventW, OpenProcess, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, SYNCHRONIZATION_ACCESS_RIGHTS, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, GetWindowThreadProcessId, IsWindow, WINDOW_EX_STYLE, WS_POPUP};

use crate::log::{app_dir, log};

/// Los archivos de OBS que van adentro del exe.
const HOOK_DLL: &[u8] = include_bytes!("../../vendor/obs-hook/graphics-hook64.dll");
const INJECT_EXE: &[u8] = include_bytes!("../../vendor/obs-hook/inject-helper64.exe");

/// La versión mayor del protocolo que se entiende: un hook más nuevo puede haberlo cambiado.
const HOOK_VER_MAJOR: u32 = 1;
/// El hook copia la imagen a una textura compartida (no a memoria, lo que hace si el juego está en otra placa).
const CAPTURE_TYPE_TEXTURE: u32 = 1;
/// `CREATE_NO_WINDOW`: `inject-helper64.exe` corre sin consola.
const NO_WINDOW: u32 = 0x0800_0000;
/// Tamaño de cada mensaje del registro del hook (`IPC_PIPE_BUF_SIZE` de OBS).
const PIPE_BUF: u32 = 1024;

/// Dónde está cada función que engancha el hook, relativa al comienzo de su DLL (`struct graphics_offsets` de OBS). Solo
/// se llenan las de DXGI (Direct3D 10, 11 y 12): los juegos con Direct3D 8 o 9 siguen con el monitor.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Offsets {
    d3d8_present: u32,
    d3d9: [u32; 5],
    /// present, resize, present1.
    dxgi: [u32; 3],
    ddraw: [u32; 8],
    /// release.
    dxgi2: u32,
    d3d12: u32,
}

/// `struct hook_info` de OBS (memoria compartida "CaptureHook_HookInfo<pid>", la crea el hook).
#[repr(C)]
struct HookInfo {
    hook_ver_major: u32,
    hook_ver_minor: u32,
    kind: u32,
    window: u32,
    format: u32,
    cx: u32,
    cy: u32,
    unused_base_cx: u32,
    unused_base_cy: u32,
    pitch: u32,
    map_id: u32,
    map_size: u32,
    flip: bool,
    /// Cada cuánto copia una imagen como mucho (ns).
    frame_interval: u64,
    unused_use_scale: bool,
    force_shmem: bool,
    capture_overlay: bool,
    allow_srgb_alias: bool,
    offsets: Offsets,
    reserved: [u32; 126],
}

const _: () = assert!(std::mem::size_of::<HookInfo>() == 648);

/// Lo que hace falta para enganchar un juego, preparado una vez por proceso.
struct Files {
    hook: PathBuf,
    inject: PathBuf,
    offsets: Offsets,
}

pub struct HookCapture {
    pid: u32,
    window: HWND,
    device: ID3D11Device,
    started: Instant,
    /// Mientras exista, el hook sigue copiando ("CaptureHook_KeepAlive<pid>").
    _keepalive: Handle,
    /// El juego, para saber si se cerró (None si el anticheat no deja abrirlo).
    process: Option<Handle>,
    /// `inject-helper64.exe` cargando el hook, hasta que termina.
    injector: Option<Child>,
    events: Option<Events>,
    info: Option<Mapped<HookInfo>>,
    frame_interval: u64,
    /// La textura compartida del hook, abierta en la placa de Clippy, con el formato de la imagen.
    shared: Option<(ID3D11Texture2D, DXGI_FORMAT)>,
    /// Ya llegó a copiar alguna imagen.
    delivered: bool,
}

struct Events {
    stop: Handle,
    init: Handle,
    ready: Handle,
    exit: Handle,
}

impl HookCapture {
    /// Engancha el juego de `window` (o, si ya tiene el hook cargado, le pide que vuelva a copiar). Las imágenes llegan
    /// después, con `poll`. `frame_dur` (100 ns): el hook no copia más seguido que los cuadros del video.
    pub fn start(device: &ID3D11Device, window: HWND, frame_dur: i64) -> Result<Self> {
        let files = files().as_ref().map_err(|e| anyhow!("{e}"))?;
        let mut pid = 0u32;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        if pid == 0 || thread == 0 {
            bail!("no se sabe de qué proceso es la ventana del juego");
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid) }.ok().map(Handle);
        if let Some(p) = &process {
            let (mut kind, mut native) = Default::default();
            if unsafe { IsWow64Process2(p.0, &mut kind, Some(&mut native)) }.is_ok() && kind != IMAGE_FILE_MACHINE_UNKNOWN {
                bail!("el juego es de 32 bits");
            }
        }
        listen_log(pid);
        let keepalive = Handle(unsafe { CreateMutexW(None, false, &named("CaptureHook_KeepAlive", pid)) }?);
        let mut hook = Self {
            pid,
            window,
            device: device.clone(),
            started: Instant::now(),
            _keepalive: keepalive,
            process,
            injector: None,
            events: None,
            info: None,
            frame_interval: frame_dur.max(0) as u64 * 100,
            shared: None,
            delivered: false,
        };
        // Si el juego ya tiene el hook (de antes, o de OBS), alcanza con avisarle.
        match open_event("CaptureHook_Restart", pid) {
            Some(restart) => {
                log("el juego ya tiene el hook de OBS: se le pide que vuelva a copiar");
                unsafe { SetEvent(restart.0) }?;
            }
            None => {
                let child = Command::new(&files.inject)
                    .arg(&files.hook)
                    .arg("1")
                    .arg(thread.to_string())
                    .creation_flags(NO_WINDOW)
                    .spawn()
                    .with_context(|| format!("no se pudo abrir {}", files.inject.display()))?;
                log(&format!("cargando el hook de OBS en el juego ({}, compatible con anticheats)", files.hook.display()));
                hook.injector = Some(child);
            }
        }
        Ok(hook)
    }

    /// Ya llegó a copiar alguna imagen del juego.
    pub fn delivered(&self) -> bool {
        self.delivered
    }

    /// La textura con la última imagen del juego y su formato, si el hook ya la preparó. Error si el hook no se pudo
    /// cargar, dejó de andar o el juego se cerró.
    pub fn poll(&mut self) -> Result<Option<(ID3D11Texture2D, DXGI_FORMAT)>> {
        if let Some(child) = &mut self.injector {
            if let Some(status) = child.try_wait()? {
                self.injector = None;
                log(&format!("inject-helper64.exe terminó ({status}) a los {} ms", self.started.elapsed().as_millis()));
                if !status.success() {
                    bail!("inject-helper64.exe no pudo cargar el hook ({status})");
                }
            }
        }
        if self.closed() {
            bail!("se cerró el juego");
        }
        if self.info.is_none() {
            // Lo crea el hook al cargarse en el juego.
            let Some(info) = Mapped::<HookInfo>::open(&named("CaptureHook_HookInfo", self.pid)) else { return Ok(None) };
            let files = files().as_ref().map_err(|e| anyhow!("{e}"))?;
            unsafe {
                let p = info.ptr;
                std::ptr::addr_of_mut!((*p).offsets).write_volatile(files.offsets);
                std::ptr::addr_of_mut!((*p).frame_interval).write_volatile(self.frame_interval);
                std::ptr::addr_of_mut!((*p).capture_overlay).write_volatile(false);
                std::ptr::addr_of_mut!((*p).force_shmem).write_volatile(false);
                std::ptr::addr_of_mut!((*p).unused_use_scale).write_volatile(false);
                std::ptr::addr_of_mut!((*p).allow_srgb_alias).write_volatile(true);
            }
            let event = |name| open_event(name, self.pid).ok_or_else(|| anyhow!("el hook no creó el evento {name}"));
            let events = Events {
                stop: event("CaptureHook_Stop")?,
                init: event("CaptureHook_Initialize")?,
                ready: event("CaptureHook_HookReady")?,
                exit: event("CaptureHook_Exit")?,
            };
            unsafe { SetEvent(events.init.0) }?;
            log(&format!("el hook está cargado en el juego ({} ms): se le pasan los datos y se espera la primera imagen", self.started.elapsed().as_millis()));
            self.info = Some(info);
            self.events = Some(events);
        }
        let (Some(events), Some(info)) = (&self.events, &self.info) else { return Ok(None) };
        if signalled(&events.exit) {
            bail!("el hook se descargó del juego");
        }
        // Avisa cada vez que tiene una textura nueva (al empezar y cuando el juego cambia de resolución).
        if signalled(&events.ready) {
            self.shared = None;
            let i = unsafe { std::ptr::read_volatile(info.ptr) };
            if i.hook_ver_major > HOOK_VER_MAJOR {
                bail!("el hook de OBS es de una versión más nueva ({}.{})", i.hook_ver_major, i.hook_ver_minor);
            }
            if i.kind != CAPTURE_TYPE_TEXTURE {
                bail!("el hook no puede compartir la textura (el juego está en otra placa de video)");
            }
            let map = |window: u64| Mapped::<u32>::open(&HSTRING::from(format!("CaptureHook_Texture_{window}_{}", i.map_id)));
            let data = map(self.window.0 as u64).or_else(|| map(i.window as u64)).ok_or_else(|| anyhow!("el hook no publicó la textura"))?;
            let handle = unsafe { std::ptr::read_volatile(data.ptr) };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { self.device.OpenSharedResource(HANDLE(handle as usize as *mut _), &mut tex) }.context("no se pudo abrir la textura del hook")?;
            let tex = tex.ok_or_else(|| anyhow!("no se pudo abrir la textura del hook"))?;
            log(&format!(
                "hook de OBS {}.{} copiando el juego a {}x{} (formato {}, a los {} ms)",
                i.hook_ver_major,
                i.hook_ver_minor,
                i.cx,
                i.cy,
                i.format,
                self.started.elapsed().as_millis()
            ));
            self.shared = Some((tex, DXGI_FORMAT(i.format as i32)));
            self.delivered = true;
        }
        Ok(self.shared.clone())
    }

    fn closed(&self) -> bool {
        match &self.process {
            Some(p) => (unsafe { WaitForSingleObject(p.0, 0) }) == WAIT_OBJECT_0,
            None => !unsafe { IsWindow(self.window) }.as_bool(),
        }
    }
}

impl Drop for HookCapture {
    fn drop(&mut self) {
        if !self.delivered {
            // Para saber en qué paso se quedó.
            let step = match (&self.injector, &self.info) {
                (Some(_), None) => "inject-helper64.exe seguía cargándolo",
                (None, None) => "el hook nunca apareció en el juego",
                (_, Some(_)) => "el hook se cargó pero nunca avisó que tenía la imagen (¿el juego no llegó a presentar un cuadro?)",
            };
            log(&format!("el hook no llegó a copiar ninguna imagen en {} ms: {step}", self.started.elapsed().as_millis()));
        }
        // El hook deja de copiar (queda cargado en el juego: `start` lo vuelve a usar sin cargarlo de nuevo).
        if let Some(e) = &self.events {
            unsafe {
                let _ = SetEvent(e.stop.0);
            }
        }
    }
}

/// Lo que hace falta para enganchar un juego (se prepara una vez por proceso).
fn files() -> &'static Result<Files, String> {
    static FILES: OnceLock<Result<Files, String>> = OnceLock::new();
    FILES.get_or_init(|| {
        let r = prepare();
        if let Err(e) = &r {
            log(&format!("no se puede usar el hook de OBS: {e}"));
        }
        r
    })
}

fn prepare() -> Result<Files, String> {
    // El hook va donde lo deja OBS (en ProgramData, la ruta que conocen los anticheats). Si OBS está instalado ya está ahí
    // y OBS lo mantiene al día: se usa ese.
    let data = std::env::var_os("PROGRAMDATA").ok_or("no se sabe dónde está ProgramData")?;
    let hook = PathBuf::from(data).join(r"obs-studio-hook\graphics-hook64.dll");
    if !hook.exists() {
        write(&hook, HOOK_DLL)?;
    }
    let inject = app_dir().join(r"obs-hook\inject-helper64.exe");
    if std::fs::read(&inject).ok().as_deref() != Some(INJECT_EXE) {
        write(&inject, INJECT_EXE)?;
    }
    let offsets = dxgi_offsets()?;
    Ok(Files { hook, inject, offsets })
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("no se pudo escribir {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    std::fs::write(path, bytes).map_err(fail)
}

/// Dónde están Present, ResizeBuffers, Present1 y Release de la cadena de intercambio de DXGI, relativas a dxgi.dll (lo
/// que hace `get-graphics-offsets` de OBS): se crea una de 2x2 y se leen de su tabla de funciones.
fn dxgi_offsets() -> Result<Offsets, String> {
    unsafe {
        let window = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WS_POPUP, 0, 0, 2, 2, None, None, None, None)
            .map_err(|e| format!("no se pudo crear la ventana de prueba: {e}"))?;
        let r = read_offsets(window);
        let _ = DestroyWindow(window);
        r
    }
}

unsafe fn read_offsets(window: HWND) -> Result<Offsets, String> {
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC { Width: 2, Height: 2, Format: DXGI_FORMAT_R8G8B8A8_UNORM, ..Default::default() },
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        OutputWindow: window,
        Windowed: true.into(),
        ..Default::default()
    };
    let mut swap = None;
    D3D11CreateDeviceAndSwapChain(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_FLAG(0),
        None,
        D3D11_SDK_VERSION,
        Some(&desc),
        Some(&mut swap),
        None,
        None,
        None,
    )
    .map_err(|e| format!("no se pudo crear una cadena de intercambio de prueba: {e}"))?;
    let swap: IDXGISwapChain = swap.ok_or("sin cadena de intercambio de prueba")?;
    let dxgi = GetModuleHandleW(w!("dxgi.dll")).map_err(|e| format!("dxgi.dll: {e}"))?;
    // La función `i` de la tabla de `obj`, relativa a dxgi.dll. Si no está en dxgi.dll (otro programa la reemplazó en
    // este proceso), el número no serviría en el juego.
    let offset = |obj: *mut std::ffi::c_void, i: usize| -> Result<u32, String> {
        let f = *(*(obj as *const *const usize)).add(i);
        let mut owner = HMODULE::default();
        let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        GetModuleHandleExW(flags, PCWSTR(f as *const u16), &mut owner).map_err(|e| format!("función {i}: {e}"))?;
        if owner != dxgi {
            return Err(format!("la función {i} de DXGI no está en dxgi.dll"));
        }
        Ok((f - dxgi.0 as usize) as u32)
    };
    let raw = swap.as_raw();
    let mut o = Offsets::default();
    o.dxgi[0] = offset(raw, 8)?;
    o.dxgi[1] = offset(raw, 13)?;
    o.dxgi2 = offset(raw, 2)?;
    if let Ok(swap1) = swap.cast::<IDXGISwapChain1>() {
        o.dxgi[2] = offset(swap1.as_raw(), 22)?;
    }
    Ok(o)
}

/// Lo que el hook escribe en su registro ("\\.\pipe\CaptureHook_Pipe<pid>", al empezar a copiar) va a `clippy.log`. Un
/// hilo por juego mientras el hook siga conectado.
fn listen_log(pid: u32) {
    static LISTENING: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let Ok(mut listening) = LISTENING.lock() else { return };
    if listening.contains(&pid) {
        return;
    }
    // Como OBS: sin restricciones de acceso, así el juego se conecta aunque corra con otros permisos que Clippy.
    let mut sd = SECURITY_DESCRIPTOR::default();
    let psd = PSECURITY_DESCRIPTOR(&mut sd as *mut _ as *mut _);
    let pipe = unsafe {
        if InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION).is_err() || SetSecurityDescriptorDacl(psd, true, None, false).is_err() {
            return;
        }
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: psd.0, bInheritHandle: false.into() };
        let name = HSTRING::from(format!(r"\\.\pipe\CaptureHook_Pipe{pid}"));
        CreateNamedPipeW(&name, PIPE_ACCESS_DUPLEX, PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT, 1, PIPE_BUF, PIPE_BUF, 0, Some(&sa))
    };
    if pipe.is_invalid() {
        log("no se pudo abrir el registro del hook de OBS (¿OBS está capturando el juego?)");
        return;
    }
    listening.push(pid);
    let pipe = pipe.0 as usize;
    let spawned = std::thread::Builder::new().name("clippy-hook-log".into()).spawn(move || {
        let pipe = Handle(HANDLE(pipe as *mut _));
        let connected = unsafe { ConnectNamedPipe(pipe.0, None) };
        if connected.is_ok() || connected.as_ref().is_err_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult()) {
            let mut msg = Vec::new();
            let mut buf = [0u8; PIPE_BUF as usize];
            loop {
                let mut n = 0u32;
                let r = unsafe { ReadFile(pipe.0, Some(&mut buf), Some(&mut n), None) };
                msg.extend_from_slice(&buf[..n as usize]);
                match r {
                    Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => continue,
                    Err(_) => break,
                    Ok(()) => {
                        let text = String::from_utf8_lossy(&msg);
                        log(&format!("hook de OBS en el juego: {}", text.trim_end_matches('\0').trim()));
                        msg.clear();
                    }
                }
            }
        }
        if let Ok(mut l) = LISTENING.lock() {
            l.retain(|&p| p != pid);
        }
    });
    if spawned.is_err() {
        listening.retain(|&p| p != pid);
    }
}

fn named(name: &str, pid: u32) -> HSTRING {
    HSTRING::from(format!("{name}{pid}"))
}

fn open_event(name: &str, pid: u32) -> Option<Handle> {
    let access = SYNCHRONIZATION_ACCESS_RIGHTS(EVENT_MODIFY_STATE.0 | SYNCHRONIZATION_SYNCHRONIZE.0);
    unsafe { OpenEventW(access, BOOL(0), &named(name, pid)) }.ok().map(Handle)
}

fn signalled(h: &Handle) -> bool {
    (unsafe { WaitForSingleObject(h.0, 0) }) == WAIT_OBJECT_0
}

/// Un handle que se cierra al soltarlo.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Memoria compartida con nombre, abierta y mapeada.
struct Mapped<T> {
    _map: Handle,
    ptr: *mut T,
}

impl<T> Mapped<T> {
    fn open(name: &HSTRING) -> Option<Self> {
        unsafe {
            let map = Handle(OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, name).ok()?);
            let view = MapViewOfFile(map.0, FILE_MAP_ALL_ACCESS, 0, 0, std::mem::size_of::<T>());
            (!view.Value.is_null()).then(|| Self { _map: map, ptr: view.Value.cast() })
        }
    }
}

impl<T> Drop for Mapped<T> {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast() });
        }
    }
}

/// Prueba (`--test-hook <segundos>`): engancha el juego de mentira de `--test-fullscreen` y anota cada segundo el color
/// del centro de la imagen que llega. Anda si llegan imágenes y cambian (el juego cambia de color en cada cuadro).
#[cfg(feature = "devtools")]
pub fn test(args: &[String]) -> i32 {
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;

    let secs: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(10);
    let Ok(window) = (unsafe { FindWindowW(w!("ClippyPruebaPantallaCompleta"), PCWSTR::null()) }) else {
        println!("ERROR no está abierto el juego de mentira (--test-fullscreen)");
        return 1;
    };
    let (mut device, mut context) = (None, None);
    let made = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };
    let (Ok(()), Some(device), Some(context)) = (made, device, context) else {
        println!("ERROR sin placa de video");
        return 1;
    };
    let mut hook = match HookCapture::start(&device, window, 166_666) {
        Ok(h) => h,
        Err(e) => {
            println!("ERROR {e:#}");
            return 1;
        }
    };
    let start = Instant::now();
    let mut next = 1.0;
    let mut seen = Vec::new();
    while start.elapsed().as_secs() < secs {
        match hook.poll() {
            Err(e) => {
                println!("ERROR {e:#}");
                return 1;
            }
            Ok(Some((tex, format))) if start.elapsed().as_secs_f32() >= next => {
                next += 1.0;
                let px = unsafe { center(&device, &context, &tex) };
                println!("{:.1} s: formato {}, centro {px:?}", start.elapsed().as_secs_f32(), format.0);
                seen.push(px);
            }
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    seen.dedup();
    if seen.len() >= 2 {
        println!("OK llegan imágenes del juego y cambian ({} colores distintos)", seen.len());
        0
    } else {
        println!("ERROR no llegaron imágenes que cambien ({} colores)", seen.len());
        1
    }
}

/// Los 4 bytes del píxel del centro de `tex`.
#[cfg(feature = "devtools")]
unsafe fn center(device: &ID3D11Device, context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext, tex: &ID3D11Texture2D) -> Option<[u8; 4]> {
    use windows::Win32::Graphics::Direct3D11::*;
    let mut d = D3D11_TEXTURE2D_DESC::default();
    tex.GetDesc(&mut d);
    (d.Usage, d.BindFlags, d.CPUAccessFlags, d.MiscFlags) = (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32, 0);
    let mut staging = None;
    device.CreateTexture2D(&d, None, Some(&mut staging)).ok()?;
    let staging = staging?;
    context.CopyResource(&staging, tex);
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
    let at = (d.Height / 2) as usize * m.RowPitch as usize + (d.Width / 2) as usize * 4;
    let px = std::slice::from_raw_parts(m.pData.cast::<u8>().add(at), 4).try_into().ok();
    context.Unmap(&staging, 0);
    px
}
