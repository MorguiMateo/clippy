//! Sonidos de prueba (solo con `devtools`): un programa que hace sonar un tono puro, para que haga de juego, de Discord o de música en
//! las pruebas de las pistas de audio.

use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};

use super::audio::Source;
use crate::mf::{RATE, WAVE_FORMAT};

/// Con CLIPPY_TEST_SOUNDS=<pid>, el escritorio es solo lo que suena en ese proceso y en los que abrió, y Discord y la música se buscan
/// ahí: así una prueba no graba lo que esté sonando en la PC.
pub fn root() -> Option<u32> {
    std::env::var("CLIPPY_TEST_SOUNDS").ok()?.parse().ok()
}

pub fn desktop() -> Option<Source> {
    root().map(Source::Only)
}

/// Con CLIPPY_TEST_GAME=<pid>, ese es el juego para el audio, sin que tape la pantalla.
pub fn game() -> Option<u32> {
    std::env::var("CLIPPY_TEST_GAME").ok()?.parse().ok()
}

/// Con CLIPPY_TEST_MIC=<pid>, el micrófono es lo que suena en ese proceso: el de verdad no se abre.
pub fn mic() -> Option<Source> {
    std::env::var("CLIPPY_TEST_MIC").ok()?.parse().ok().map(Source::Only)
}

/// `--test-tone <hz> <segundos> [volumen 0..1] [salida]`: `salida` es parte del nombre del dispositivo (una sin parlantes, para no
/// molestar); sin decirla, la de siempre. Con CLIPPY_TEST_PAUSES, suena medio segundo sí y medio no.
pub fn tone(args: &[String]) -> i32 {
    let num = |i: usize, d: f64| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    match unsafe { play(num(0, 440.0), num(1, 5.0), num(2, 0.1), args.get(3).map(String::as_str)) } {
        Ok(()) => 0,
        Err(e) => {
            println!("ERROR {e:?}");
            1
        }
    }
}

unsafe fn play(hz: f64, secs: f64, volume: f64, output: Option<&str>) -> Result<()> {
    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let dev = match output {
        None => en.GetDefaultAudioEndpoint(eRender, eConsole)?,
        Some(name) => {
            let all = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let named = |d: &IMMDevice| d.OpenPropertyStore(STGM_READ).and_then(|p| p.GetValue(&PKEY_Device_FriendlyName)).is_ok_and(|n| n.to_string().contains(name));
            (0..all.GetCount()?).filter_map(|i| all.Item(i).ok()).find(named).ok_or_else(|| anyhow!("no hay una salida {name}"))?
        }
    };
    let pauses = std::env::var_os("CLIPPY_TEST_PAUSES").is_some();
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &WAVE_FORMAT, None)?;
    let render: IAudioRenderClient = client.GetService()?;
    let size = client.GetBufferSize()?;
    client.Start()?;
    let (start, mut k, mut noise) = (Instant::now(), 0u64, 1u64);
    while start.elapsed().as_secs_f64() < secs {
        let free = size - client.GetCurrentPadding()?;
        let p = render.GetBuffer(free)? as *mut i16;
        for i in 0..free as usize {
            let on = !pauses || (k / (RATE as u64 / 2)).is_multiple_of(2);
            // Con 0 Hz, ruido: no se parece a sí mismo corrido, así que muestra si algo se corrió.
            let v = if !on { 0 } else if hz == 0.0 { noise = noise.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); ((noise >> 48) as i16 as f64 * volume) as i16 } else { ((k as f64 * hz * std::f64::consts::TAU / RATE as f64).sin() * volume * 32767.0) as i16 };
            *p.add(i * 2) = v;
            *p.add(i * 2 + 1) = v;
            k += 1;
        }
        render.ReleaseBuffer(free, 0)?;
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(client.Stop()?)
}
