// Dibujo de íconos sin dependencias (lo usa también build.rs para el ícono del .exe).
#![allow(dead_code)]

/// Lo que muestra el ícono de la bandeja.
#[derive(Clone, Copy, PartialEq)]
pub enum Light {
    /// En pausa o sin poder grabar: anillo gris.
    Off,
    /// Guardando los últimos segundos: disco blanco con punto negro.
    On,
    /// Grabando de largo: disco blanco con punto rojo, más grande.
    Recording,
}

/// Ícono de estado (bandeja). RGBA sin premultiplicar.
pub fn status_rgba(size: u32, light: Light) -> Vec<u8> {
    let s = size as f32;
    let c = s / 2.0;
    let r_out = s * 0.46;
    let border = (s / 16.0).max(1.0);
    let recording = light == Light::Recording;
    let r_dot = s * if recording { 0.26 } else { 0.17 };
    let mut v = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let d = dist(x, y, c);
            let cov = |r: f32| (r - d + 0.5).clamp(0.0, 1.0);
            let (rgb, a) = if light == Light::Off {
                ([150; 3], cov(r_out) * (1.0 - cov(r_out - border * 2.0)))
            } else {
                let dot = cov(r_dot);
                let lum = 20.0 + 225.0 * cov(r_out - border) * (1.0 - dot);
                let red = if recording { 210.0 * dot } else { 0.0 };
                ([(lum + red).min(255.0) as u8, lum as u8, lum as u8], cov(r_out))
            };
            put(&mut v, size, x, y, rgb, a);
        }
    }
    v
}

/// Ícono de la app: azulejo negro redondeado con el símbolo de grabación en blanco.
pub fn app_rgba(size: u32) -> Vec<u8> {
    let s = size as f32;
    let c = s / 2.0;
    let radius = s * 0.22;
    let half = s * 0.47;
    let ring_out = s * 0.30;
    let ring_in = s * 0.30 - (s * 0.065).max(1.2);
    let dot = s * 0.15;
    let mut v = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5 - c;
            let py = y as f32 + 0.5 - c;
            // Distancia a un rectángulo redondeado.
            let qx = (px.abs() - (half - radius)).max(0.0);
            let qy = (py.abs() - (half - radius)).max(0.0);
            let rd = (qx * qx + qy * qy).sqrt() - radius;
            let tile = (0.5 - rd).clamp(0.0, 1.0);
            let edge = (0.5 - (rd + (s / 64.0).max(1.0))).clamp(0.0, 1.0);
            let d = (px * px + py * py).sqrt();
            let cov = |r: f32| (r - d + 0.5).clamp(0.0, 1.0);
            let white = (cov(ring_out) * (1.0 - cov(ring_in)) + cov(dot)).min(1.0);
            // Borde sutil gris oscuro, fondo casi negro, símbolo blanco.
            let base = 14.0 + (52.0 - 14.0) * (tile - edge).max(0.0);
            let lum = base + (245.0 - base) * white;
            put(&mut v, size, x, y, [lum as u8; 3], tile);
        }
    }
    v
}

fn dist(x: u32, y: u32, c: f32) -> f32 {
    let dx = x as f32 + 0.5 - c;
    let dy = y as f32 + 0.5 - c;
    (dx * dx + dy * dy).sqrt()
}

fn put(v: &mut [u8], size: u32, x: u32, y: u32, rgb: [u8; 3], a: f32) {
    let i = ((y * size + x) * 4) as usize;
    v[i..i + 3].copy_from_slice(&rgb);
    v[i + 3] = (a * 255.0).round() as u8;
}
