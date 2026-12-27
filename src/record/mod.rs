//! Grabación: captura de pantalla y audio, codificación en la GPU, buffer en RAM y guardado de clips.

mod aac;
mod apps;
pub mod audio;
mod camera;
mod capture;
pub mod clock;
mod convert;
mod cursor;
mod dma;
mod encoder;
mod game;
mod mux;
pub mod screen;
mod hook;
#[cfg(feature = "devtools")]
pub mod sounds;
#[cfg(feature = "devtools")]
pub use hook::test as test_hook;
#[cfg(feature = "devtools")]
pub use cursor::{compile as compile_shader, Code as Shader};
mod recording;
mod track;
mod watch;
pub mod recorder;

pub use camera::cameras;
pub use encoder::{Device, CPU_MAX_FPS, CPU_MAX_SHORT};
pub use recording::{free_space, recover};
