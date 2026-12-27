#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
#[cfg(feature = "devtools")]
mod bench;
mod clipcache;
mod config;
#[cfg(feature = "devtools")]
mod devtools;
mod editor;
mod log;
mod mf;
mod mp4;
#[cfg(feature = "devtools")]
mod perf;
mod record;
mod settings;
mod ui_kit;

use app::mode::Mode;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(feature = "devtools")]
    if let Some(code) = devtools::run(&args) {
        std::process::exit(code);
    }
    // Aplica el idioma elegido antes de abrir cualquier ventana (sus títulos ya van traducidos).
    config::load();
    match Mode::parse(&args) {
        Mode::ApplyUpdate(target) => std::process::exit(app::update::apply(&target)),
        Mode::Settings => settings::run(),
        Mode::Editor(file) => editor::run(file),
        Mode::Tray { background } => app::tray::run(background),
    }
}
