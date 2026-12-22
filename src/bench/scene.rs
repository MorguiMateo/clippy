//! La imagen que se graba en los benchmarks: a pantalla completa y distinta en cada cuadro, como un video (cámara que se
//! mueve, objetos que cruzan, grano y un cambio de plano cada 4 s), con la carga de placa que se le pida.
//!
//! `--test-scene <segundos> [ms=<n>] [fps=<n>] [pasadas=<n>] [vram] [cpu] [oculto] [chica]`:
//! - `ms`: cuánto trabaja la placa en cada cuadro. Se calibra sola al empezar.
//! - `fps`: tope de cuadros por segundo. Sin tope, la placa queda al 100 %.
//! - `pasadas`: en cuántos dibujos se reparte el cuadro (16). Menos y más largos: otro programa espera más para que la placa
//!   lo atienda.
//! - `vram`: además llena la memoria de video. `cpu`: además ocupa todos los núcleos.
//! - `oculto`: pide que no se capture su ventana, así la grabadora la toma con el hook de OBS.
//! - `chica`: en una esquina, para probarla sin tapar la pantalla.
//!
//! Escribe una línea JSON por segundo (`Second`) después de la de calibración (`Calibrated`). Esc la cierra (sale con `CLOSED`).
//! Corré una copia del exe con otro nombre: "clippy" no cuenta como juego.
//!
//! `--test-gpu-hang`: cuelga la placa con un dibujo que no termina hasta que Windows lo corta. Mientras tanto se congela lo que
//! usa la placa, y puede cerrar otros programas. En una RTX 3080 Ti son unos 5 s y solo pierde la placa este proceso: no es
//! un reinicio completo del driver, en el que la pierden todos.

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_HARDWARE};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};

use crate::devtools::{game_window, pump_messages, screen_size};
use crate::record::clock::{now_100ns, Timer};
use crate::record::{compile_shader, Shader};

pub const ARG: &str = "--test-scene";
pub const HANG_ARG: &str = "--test-gpu-hang";
/// Código de salida cuando la cerró el usuario con Esc.
pub const CLOSED: i32 = 2;

const SHADER: &str = r"
cbuffer Datos : register(b0) { float t; uint cuadro; uint vueltas; float nada; float2 tam; float2 nada2; };

float4 vs(uint id : SV_VertexID) : SV_Position { return float4(id == 1 ? 3 : -1, id == 2 ? -3 : 1, 0, 1); }

float azar(int2 p, uint s) {
    uint x = (uint)p.x * 73856093u ^ (uint)p.y * 19349663u ^ s * 83492791u;
    x ^= x >> 16; x *= 0x7feb352du; x ^= x >> 15; x *= 0x846ca68bu; x ^= x >> 16;
    return (x & 0xffffu) / 65535.0;
}
float ruido(float2 p, uint s) {
    int2 i = (int2)floor(p);
    float2 f = frac(p);
    f = f * f * (3 - 2 * f);
    return lerp(lerp(azar(i, s), azar(i + int2(1, 0), s), f.x), lerp(azar(i + int2(0, 1), s), azar(i + int2(1, 1), s), f.x), f.y);
}
float nubes(float2 p, uint s) {
    float v = 0, a = 0.5;
    for (int k = 0; k < 5; k++) { v += a * ruido(p, s); p = p * 2.03 + 17; a *= 0.5; }
    return v;
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    uint toma = (uint)(t / 4);
    float2 uv = pos.xy / tam.y;
    // La cámara gira, se acerca y se desplaza.
    float a = t * 0.15, z = 3 + 1.5 * sin(t * 0.7);
    float2 q = uv - 0.5;
    float2 p = float2(cos(a) * q.x - sin(a) * q.y, sin(a) * q.x + cos(a) * q.y) * z + float2(t * 0.8, t * 0.35);
    float3 c = 0.5 + 0.5 * cos(6.28 * (nubes(p + 2 * nubes(p, toma), toma + 7) + float3(0, 0.33, 0.67) + toma * 0.21));
    // Objetos que cruzan la pantalla.
    for (uint k = 0; k < 6; k++) {
        float2 o = float2(frac(azar(int2(k, 1), toma) + t * (0.15 + 0.1 * k)) * 2.2 - 0.2, 0.15 + 0.14 * k + 0.05 * sin(t * 3 + k));
        c = lerp(c, float3(azar(int2(k, 2), toma), azar(int2(k, 3), toma), azar(int2(k, 4), toma)), smoothstep(0.06, 0.055, length(uv - o)));
    }
    c += (azar((int2)pos.xy, cuadro) - 0.5) * 0.04;
    // La carga: cuentas que casi no cambian el color, para que el compilador no las saque.
    float x = c.x;
    [loop] for (uint v = 0; v < vueltas; v++) x = frac(sin(x * 12.9898 + v * 0.001) * 43758.5453);
    return float4(c + x * 0.002, 1);
}
";

/// Lo que recibe el shader (`Datos`).
#[repr(C)]
struct Params {
    t: f32,
    frame: u32,
    turns: u32,
    pad: f32,
    size: [f32; 2],
    pad2: [f32; 2],
}

/// Encontró cuántas vueltas del shader dan el tiempo de placa pedido.
#[derive(Serialize, Deserialize)]
pub struct Calibrated {
    pub vueltas: u32,
    /// Lo que tarda cada cuadro sin tope, en ms.
    pub ms: f64,
}

/// Un segundo de la escena.
#[derive(Serialize, Deserialize)]
pub struct Second {
    /// Cuándo terminó (reloj de la PC, en ms desde 1970).
    pub hora: u64,
    pub fps: f64,
    pub peor_ms: f64,
}

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn emit(line: &impl Serialize) {
    println!("{}", serde_json::to_string(line).unwrap_or_default());
    let _ = std::io::stdout().flush();
}

/// El dispositivo y lo que hace falta para dibujar con `SHADER`.
struct Painter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    params: ID3D11Buffer,
}

impl Painter {
    fn new(code: &Shader) -> Result<Self> {
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.ok_or_else(|| anyhow!("sin dispositivo"))?;
            let context: ID3D11DeviceContext = context.ok_or_else(|| anyhow!("sin contexto"))?;
            let (mut vs, mut ps, mut params) = (None, None, None);
            device.CreateVertexShader(&code.vs, None, Some(&mut vs))?;
            device.CreatePixelShader(&code.ps, None, Some(&mut ps))?;
            let bd = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<Params>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(&bd, None, Some(&mut params))?;
            let params = params.ok_or_else(|| anyhow!("sin buffer"))?;
            context.VSSetShader(&vs.ok_or_else(|| anyhow!("sin vertex shader"))?, None);
            context.PSSetShader(&ps.ok_or_else(|| anyhow!("sin pixel shader"))?, None);
            context.PSSetConstantBuffers(0, Some(&[Some(params.clone())]));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            Ok(Self { device, context, params })
        }
    }

    /// Dibuja un cuadro en `target`, repartido en `passes` franjas.
    fn draw(&self, target: &ID3D11Texture2D, p: &Params, passes: u32) -> Result<()> {
        unsafe {
            let mut view = None;
            self.device.CreateRenderTargetView(target, None, Some(&mut view))?;
            self.context.OMSetRenderTargets(Some(&[view]), None);
            self.context.UpdateSubresource(&self.params, 0, None, p as *const Params as *const _, 0, 0);
            let h = p.size[1] / passes as f32;
            for i in 0..passes {
                let band = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: i as f32 * h, Width: p.size[0], Height: h, MinDepth: 0.0, MaxDepth: 1.0 };
                self.context.RSSetViewports(Some(&[band]));
                self.context.Draw(3, 0);
            }
            Ok(())
        }
    }

    fn texture(&self, side: u32) -> Result<ID3D11Texture2D> {
        let d = D3D11_TEXTURE2D_DESC {
            Width: side,
            Height: side,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut t = None;
        unsafe { self.device.CreateTexture2D(&d, None, Some(&mut t))? };
        t.ok_or_else(|| anyhow!("sin textura"))
    }

    /// Ocupa el 95 % de la memoria de video que Windows le da a este programa. Las texturas hay que usarlas en cada cuadro
    /// para que no las saque de la placa: se borra una por cuadro.
    fn fill_vram(&self) -> Result<Vec<ID3D11RenderTargetView>> {
        let adapter: IDXGIAdapter3 = unsafe { self.device.cast::<IDXGIDevice>()?.GetAdapter()?.cast()? };
        let mut all = Vec::new();
        loop {
            let mut i = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut i)? };
            // 4096 x 4096 x 4 bytes: 64 MB.
            if i.CurrentUsage + (64 << 20) > i.Budget / 100 * 95 {
                return Ok(all);
            }
            let mut view = None;
            unsafe { self.device.CreateRenderTargetView(&self.texture(4096)?, None, Some(&mut view))? };
            let view: ID3D11RenderTargetView = view.ok_or_else(|| anyhow!("sin vista"))?;
            unsafe {
                self.context.ClearRenderTargetView(&view, &[0.5; 4]);
                self.context.Flush();
            }
            all.push(view);
        }
    }
}

struct Options {
    /// Trabajo de la placa por cuadro (ms); 0: lo que cueste la imagen.
    ms: f64,
    /// Tope de cuadros por segundo; 0: sin tope.
    fps: f64,
    passes: u32,
    vram: bool,
    cpu: bool,
}

struct Scene {
    hwnd: HWND,
    size: (u32, u32),
    options: Options,
    start: Instant,
    end: Instant,
    turns: Option<u32>,
}

impl Scene {
    /// Dibuja hasta que se termina el tiempo o se aprieta Esc. Devuelve error si se perdió la placa.
    fn play(&mut self, code: &Shader) -> Result<i32> {
        let p = Painter::new(code)?;
        let (w, h) = self.size;
        let factory: IDXGIFactory2 = unsafe { p.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()? };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let chain = unsafe { factory.CreateSwapChainForHwnd(&p.device, self.hwnd, &desc, None, None)? };
        let mut frame = 0u32;
        let mut paint = |t: Instant, turns: u32| -> Result<()> {
            frame += 1;
            let params = Params { t: t.elapsed().as_secs_f32(), frame, turns, pad: 0.0, size: [w as f32, h as f32], pad2: [0.0; 2] };
            unsafe {
                p.draw(&chain.GetBuffer(0)?, &params, self.options.passes)?;
                chain.Present(0, DXGI_PRESENT(0)).ok()?;
            }
            Ok(())
        };
        let turns = match self.turns {
            Some(t) => t,
            None => {
                let c = calibrate(self.options.ms, |turns| paint(self.start, turns))?;
                emit(&c);
                // Recién ahora: con el procesador ocupado la calibración mediría otra cosa.
                if self.options.cpu {
                    burn_cpu();
                }
                *self.turns.insert(c.vueltas)
            }
        };
        let hog = if self.options.vram { p.fill_vram()? } else { Vec::new() };
        let timer = Timer::new();
        let step = if self.options.fps > 0.0 { (1e7 / self.options.fps) as i64 } else { 0 };
        let mut next = now_100ns();
        let (mut second, mut last, mut count, mut worst) = (Instant::now(), Instant::now(), 0u32, Duration::ZERO);
        loop {
            pump_messages();
            if unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) } < 0 {
                return Ok(CLOSED);
            }
            if Instant::now() >= self.end {
                return Ok(0);
            }
            if let Some(v) = hog.get(count as usize % hog.len().max(1)) {
                unsafe { p.context.ClearRenderTargetView(v, &[0.5; 4]) };
            }
            paint(self.start, turns)?;
            count += 1;
            worst = worst.max(last.elapsed());
            last = Instant::now();
            let secs = second.elapsed().as_secs_f64();
            if secs >= 1.0 {
                emit(&Second { hora: unix_ms(), fps: count as f64 / secs, peor_ms: worst.as_secs_f64() * 1000.0 });
                (second, count, worst) = (Instant::now(), 0, Duration::ZERO);
            }
            if step > 0 {
                next = (next + step).max(now_100ns() - step);
                timer.sleep(next - now_100ns());
            }
        }
    }
}

/// Ocupa todos los núcleos hasta que se cierra el programa. El hilo que dibuja queda por encima, para que siga llenando la
/// placa.
fn burn_cpu() {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get()) {
        std::thread::spawn(|| loop {
            std::hint::spin_loop();
        });
    }
}

/// Busca cuántas vueltas del shader hacen que un cuadro tarde `ms`. Sin tope, la fila de cuadros se llena y lo que tarda cada uno
/// es lo que trabaja la placa.
fn calibrate(ms: f64, mut paint: impl FnMut(u32) -> Result<()>) -> Result<Calibrated> {
    let mut measure = |turns: u32, time: f64| -> Result<f64> {
        let (start, mut n) = (Instant::now(), 0);
        while start.elapsed().as_secs_f64() < time || n < 10 {
            pump_messages();
            paint(turns)?;
            n += 1;
        }
        Ok(start.elapsed().as_secs_f64() * 1000.0 / n as f64)
    };
    let base = measure(0, 1.0)?;
    if ms <= base {
        return Ok(Calibrated { vueltas: 0, ms: base });
    }
    let (mut turns, mut took) = (100.0f64, 0.0);
    for _ in 0..10 {
        // Los cuadros de la prueba anterior siguen en la fila: no se cuentan.
        measure(turns as u32, 0.1)?;
        took = measure(turns as u32, 0.4)?;
        if (took / ms - 1.0).abs() < 0.03 {
            break;
        }
        turns = (turns * ((ms - base) / (took - base).max(0.05)).clamp(0.1, 10.0)).max(1.0);
    }
    Ok(Calibrated { vueltas: turns as u32, ms: took })
}

pub fn run(args: &[String]) -> i32 {
    let has = |name: &str| args.iter().any(|a| a == name);
    let value = |name: &str| args.iter().find_map(|a| a.strip_prefix(name)?.strip_prefix('=')?.parse::<f64>().ok());
    let secs: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(60);
    let size = if has("chica") { (640, 360) } else { screen_size() };
    let code = match compile_shader(SHADER) {
        Ok(c) => c,
        Err(e) => {
            println!("ERROR {e}");
            return 1;
        }
    };
    // Que el monitor no se apague en el medio: sin imagen no hay nada que grabar.
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    let hwnd = game_window(size.0, size.1, !has("chica"));
    if has("oculto") {
        if let Err(e) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
            println!("ERROR no se pudo ocultar la ventana: {e}");
            return 1;
        }
    }
    let mut scene = Scene {
        hwnd,
        size,
        options: Options {
            ms: value("ms").unwrap_or(0.0),
            fps: value("fps").unwrap_or(0.0),
            passes: value("pasadas").unwrap_or(16.0).max(1.0) as u32,
            vram: has("vram"),
            cpu: has("cpu"),
        },
        start: Instant::now(),
        end: Instant::now() + Duration::from_secs(secs),
        turns: None,
    };
    loop {
        match scene.play(&code) {
            Ok(code) => return code,
            // Un reinicio del driver: se sigue con otro dispositivo, como hace un juego que lo aguanta.
            Err(e) if Instant::now() < scene.end => {
                println!("# {e}");
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => {
                println!("ERROR {e}");
                return 1;
            }
        }
    }
}

/// Cuelga la placa hasta que Windows corta a este proceso. Sale con 0 si lo cortó.
pub fn hang_gpu() -> i32 {
    let hang = || -> Result<String> {
        let p = Painter::new(&compile_shader(SHADER)?)?;
        let target = p.texture(1024)?;
        let params = Params { t: 0.0, frame: 0, turns: u32::MAX, pad: 0.0, size: [1024.0; 2], pad2: [0.0; 2] };
        let start = Instant::now();
        p.draw(&target, &params, 1)?;
        unsafe { p.context.Flush() };
        while start.elapsed() < Duration::from_secs(30) {
            if let Err(e) = unsafe { p.device.GetDeviceRemovedReason() } {
                return Ok(format!("a los {:.1} s: {e}", start.elapsed().as_secs_f64()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(anyhow!("Windows no cortó el cuelgue en 30 s"))
    };
    match hang() {
        Ok(m) => {
            println!("Windows cortó el cuelgue {m}");
            0
        }
        Err(e) => {
            println!("ERROR {e}");
            1
        }
    }
}
