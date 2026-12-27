//! Estado de la grabadora para la ventana principal, que corre en otro proceso: con qué codifica, qué juego
//! está grabando y por qué no puede grabar. La bandeja lo escribe en recorder.json solo cuando cambia; la ventana lo relee al
//! enterarse de un cambio en la carpeta de la app.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::log::app_dir;
use crate::record::Device;

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
pub struct Status {
    /// Con qué está grabando (None: en pausa o todavía arrancando).
    pub device: Option<Device>,
    /// Por qué no puede grabar (se reintenta solo).
    pub error: Option<String>,
    /// Juego que detectó la grabadora (lo muestran el tooltip de la bandeja y la ventana principal).
    #[serde(default)]
    pub game: Option<String>,
    /// Por qué los clips no tienen el juego (Windows no le pasa sus imágenes a Clippy; se reintenta solo).
    #[serde(default)]
    pub hidden: Option<String>,
    /// Desde cuándo está grabando de largo (segundos desde 1970).
    #[serde(default)]
    pub recording: Option<u64>,
    /// Por qué no se ve la cámara que se pidió (se reintenta sola).
    #[serde(default)]
    pub camera: Option<String>,
}

fn file() -> PathBuf {
    app_dir().join("recorder.json")
}

pub fn load() -> Status {
    std::fs::read_to_string(file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(s: &Status) {
    let _ = std::fs::create_dir_all(app_dir());
    let _ = std::fs::write(file(), serde_json::to_string_pretty(s).unwrap_or_default());
}
