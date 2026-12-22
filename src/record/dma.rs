//! Copia de la imagen capturada con el motor de copia de la placa (cola de copia de Direct3D 12), que un juego casi no
//! usa. Windows no entrega la imagen siguiente del monitor hasta que la placa termina con la anterior, y con Direct3D 11 la
//! copia va al motor 3D, detrás de los cuadros del juego: con la placa al 100 % llegaba una imagen cada dos cuadros.
//! Son dos dispositivos más en la placa (unos 50 MB de RAM), así que `Capture` lo usa solo mientras la placa va atrasada. Si
//! algo de esto falta (controladores viejos), se sigue copiando con Direct3D 11.

use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::{anyhow, bail, Result};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, HMODULE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// Copias de la imagen que puede haber a la vez: la que se graba, las que la placa todavía está convirtiendo y la que se
/// está escribiendo. Se crean a medida que hacen falta: sin la placa cargada alcanzan dos o tres.
const RING: usize = 5;

/// Una textura de la placa que ven los dos dispositivos.
struct Copy {
    tex: ID3D11Texture2D,
    dst: ID3D12Resource,
    commands: ID3D12CommandAllocator,
    /// Mientras alguien más tenga una copia de esto, la imagen se está usando y no se puede pisar.
    lease: Rc<()>,
}

pub struct Dma {
    /// Donde se abre la duplicación. Es otro que el de la conversión: en el mismo, la señal de que la imagen está completa
    /// quedaría en la fila detrás de las conversiones.
    device: ID3D11Device,
    context: ID3D11DeviceContext4,
    /// El dispositivo de la conversión.
    target: ID3D11Device,
    d12: ID3D12Device,
    queue: ID3D12CommandQueue,
    list: ID3D12GraphicsCommandList,
    /// La sube el dispositivo de la duplicación cuando la imagen está completa.
    arrived: (ID3D11Fence, ID3D12Fence),
    /// La sube la cola de copia al terminar.
    copied: ID3D12Fence,
    event: HANDLE,
    count: u64,
    ring: Vec<Copy>,
    /// Las texturas de la duplicación (son siempre las mismas) abiertas en Direct3D 12.
    sources: Vec<(ID3D11Texture2D, ID3D12Resource)>,
}

/// Para pasarlo de un hilo a otro. SAFETY: los dispositivos de Direct3D se pueden usar desde cualquier hilo, y lo demás
/// (el contexto, los `Rc`) lo toca un solo hilo por vez: el que lo crea lo entrega y no se queda con nada.
pub struct Handover<T>(pub T);
unsafe impl<T> Send for Handover<T> {}

impl<T> Handover<T> {
    pub fn take(self) -> T {
        self.0
    }
}

/// Un `Dma` que se está creando en otro hilo: tarda más que un cuadro.
pub struct Preparing(Receiver<Handover<Result<Dma>>>);

impl Preparing {
    pub fn start(adapter: &IDXGIAdapter1, target: &ID3D11Device) -> Self {
        let (tx, rx) = mpsc::channel();
        let input = Handover((adapter.clone(), target.clone()));
        std::thread::spawn(move || {
            let (adapter, target) = input.take();
            let _ = tx.send(Handover(Dma::new(&adapter, &target)));
        });
        Self(rx)
    }

    /// None si todavía no está.
    pub fn done(&self) -> Option<Result<Dma>> {
        match self.0.try_recv() {
            Ok(d) => Some(d.take()),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(anyhow!("no se pudo preparar"))),
        }
    }
}

impl Dma {
    fn new(adapter: &IDXGIAdapter1, target: &ID3D11Device) -> Result<Self> {
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.ok_or_else(|| anyhow!("sin dispositivo D3D11"))?;
            let context = context.ok_or_else(|| anyhow!("sin contexto D3D11"))?.cast()?;
            let mut d12: Option<ID3D12Device> = None;
            D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut d12)?;
            let d12 = d12.ok_or_else(|| anyhow!("sin dispositivo D3D12"))?;
            let kind = D3D12_COMMAND_LIST_TYPE_COPY;
            let queue = d12.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() })?;
            let commands: ID3D12CommandAllocator = d12.CreateCommandAllocator(kind)?;
            let list: ID3D12GraphicsCommandList = d12.CreateCommandList(0, kind, &commands, None)?;
            list.Close()?;
            let arrived: ID3D12Fence = d12.CreateFence(0, D3D12_FENCE_FLAG_SHARED)?;
            let handle = d12.CreateSharedHandle(&arrived, None, GENERIC_ALL.0, PCWSTR::null())?;
            let mut same: Option<ID3D11Fence> = None;
            let opened = device.cast::<ID3D11Device5>().and_then(|d| d.OpenSharedFence(handle, &mut same));
            let _ = CloseHandle(handle);
            opened?;
            Ok(Self {
                device,
                context,
                target: target.clone(),
                queue,
                list,
                arrived: (same.ok_or_else(|| anyhow!("sin señal compartida"))?, arrived),
                copied: d12.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                d12,
                event: CreateEventW(None, false, false, None)?,
                count: 0,
                ring: Vec::new(),
                sources: Vec::new(),
            })
        }
    }

    /// Abre la duplicación de `output` para copiar sus imágenes. Las anteriores pueden ser de otro tamaño: se sueltan.
    pub fn duplicate(&mut self, output: &IDXGIOutput1) -> Result<IDXGIOutputDuplication> {
        self.reset()?;
        Ok(unsafe { output.DuplicateOutput(&self.device)? })
    }

    /// Donde se abre la duplicación, para saber si se perdió.
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    fn reset(&mut self) -> Result<()> {
        self.wait(1000)?;
        self.ring.clear();
        self.sources.clear();
        Ok(())
    }

    /// Hay dónde copiar otra imagen.
    pub fn has_room(&self) -> bool {
        self.ring.len() < RING || self.ring.iter().any(|c| Rc::strong_count(&c.lease) == 1)
    }

    /// Manda a copiar `frame`. Devuelve en qué lugar queda; la imagen está cuando `wait` lo dice.
    pub fn start(&mut self, frame: &ID3D11Texture2D) -> Result<usize> {
        unsafe {
            if !self.sources.iter().any(|(t, _)| t == frame) {
                if self.sources.len() >= 4 {
                    self.sources.clear();
                }
                self.sources.push((frame.clone(), self.open(frame)?));
            }
            let i = match self.ring.iter().position(|c| Rc::strong_count(&c.lease) == 1) {
                Some(i) => i,
                None => {
                    self.ring.push(self.copy_like(frame)?);
                    self.ring.len() - 1
                }
            };
            let src = &self.sources.iter().find(|(t, _)| t == frame).ok_or_else(|| anyhow!("sin imagen"))?.1;
            let to = &self.ring[i];
            self.count += 1;
            // La placa puede estar escribiendo todavía la imagen que entregó Windows.
            self.context.Signal(&self.arrived.0, self.count)?;
            self.context.Flush();
            self.queue.Wait(&self.arrived.1, self.count)?;
            to.commands.Reset()?;
            self.list.Reset(&to.commands, None)?;
            self.list.CopyResource(&to.dst, src);
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            self.queue.Signal(&self.copied, self.count)?;
            Ok(i)
        }
    }

    /// Espera hasta `ms` a que termine la última copia.
    pub fn wait(&self, ms: u32) -> Result<bool> {
        unsafe {
            if self.copied.GetCompletedValue() < self.count && ms > 0 {
                self.copied.SetEventOnCompletion(self.count, self.event)?;
                if WaitForSingleObject(self.event, ms) != WAIT_OBJECT_0 {
                    return Ok(false);
                }
            }
            // Con la placa perdida la señal queda en el máximo.
            match self.copied.GetCompletedValue() {
                u64::MAX => bail!("se perdió el dispositivo de copia"),
                v => Ok(v >= self.count),
            }
        }
    }

    /// La imagen que se copió en el lugar `i`, y lo que hay que tener mientras se la use.
    pub fn image(&self, i: usize) -> (ID3D11Texture2D, Rc<()>) {
        (self.ring[i].tex.clone(), self.ring[i].lease.clone())
    }

    unsafe fn open(&self, tex: &ID3D11Texture2D) -> Result<ID3D12Resource> {
        let handle = tex.cast::<IDXGIResource1>()?.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0, PCWSTR::null())?;
        let mut r = None;
        let opened = self.d12.OpenSharedHandle(handle, &mut r);
        let _ = CloseHandle(handle);
        opened?;
        r.ok_or_else(|| anyhow!("sin textura en D3D12"))
    }

    unsafe fn copy_like(&self, frame: &ID3D11Texture2D) -> Result<Copy> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        frame.GetDesc(&mut d);
        d.MipLevels = 1;
        d.ArraySize = 1;
        d.Usage = D3D11_USAGE_DEFAULT;
        d.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        d.CPUAccessFlags = 0;
        d.MiscFlags = (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32;
        let mut t = None;
        self.target.CreateTexture2D(&d, None, Some(&mut t))?;
        let tex = t.ok_or_else(|| anyhow!("sin textura de captura"))?;
        Ok(Copy { dst: self.open(&tex)?, tex, commands: self.d12.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?, lease: Rc::new(()) })
    }
}

impl Drop for Dma {
    fn drop(&mut self) {
        // Direct3D 12 no cuida lo que la placa todavía usa: se espera a la última copia.
        let _ = self.wait(1000);
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}
