//! Páginas de la ventana principal: navegación, Inicio, Clips, Grabación, Cámara, Audio, Atajos y General.
//! Cada ajuste va en una fila `setting` con su nombre, qué hace y el control.

use std::time::{Duration, SystemTime};

use eframe::egui::{self, Align, Layout, Margin, RichText};

use crate::app::autostart;
use crate::app::keys::hotkey_name;
use crate::app::mode::{post_tray, Mode, WM_RECORD};
use crate::app::update;
use crate::config::{
    CameraWhen, CaptureMode, Codec, GlobalAction, Video, MAX_CAMERA, MAX_MBPS, MAX_SECONDS, MIN_CAMERA, MIN_MBPS, MIN_SECONDS, RECORD_VK,
    RESOLUTIONS,
};
use crate::log::app_dir;
use crate::mf::AAC_BYTES_PER_SECOND;
use crate::record::{audio, cameras, screen, Device, CPU_MAX_FPS, CPU_MAX_SHORT};
use crate::ui_kit::sound;
use crate::ui_kit::theme::*;
use crate::ui_kit::window::open_folder;

use super::{Page, SettingsApp, CAPTURE_HINT};

/// Calidades de video de un toque (Mbps): baja, media y alta.
const QUALITY: [u32; 3] = [15, 30, 60];

/// F11 sin nada más: la pantalla completa de los navegadores.
const BROWSER_FULLSCREEN: (u32, u32) = (0x7A, 0);

fn page_title(ui: &mut egui::Ui, title: &str, sub: &str) {
    ui.label(RichText::new(title).family(bold()).size(28.0).color(TEXT));
    ui.label(RichText::new(sub).color(MUTED));
    ui.add_space(18.0);
}

/// Los monitores conectados, como (nombre de Windows, cómo se muestra).
pub(super) fn monitors() -> Vec<(String, String)> {
    screen::monitors().into_iter().map(|m| (m.name, m.label)).collect()
}

/// Ancho de un deslizador que deja lugar a su valor a la derecha.
fn slider_width(ui: &mut egui::Ui, value_w: f32) {
    ui.spacing_mut().slider_width = (ui.available_width() - value_w).max(80.0);
}

impl SettingsApp {
    /// Barra lateral: logo y versión, estado de la grabación, secciones y acceso al editor.
    pub(super) fn nav(&mut self, ui: &mut egui::Ui) {
        // El pie queda fijo; con la ventana baja, lo de arriba se desplaza en vez de quedar tapado.
        egui::TopBottomPanel::bottom("nav_foot").frame(egui::Frame::none()).show_separator_line(false).show_inside(ui, |ui| self.nav_foot(ui));
        egui::ScrollArea::vertical().show(ui, |ui| self.nav_top(ui));
    }

    fn nav_top(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            app_mark(ui, 30.0);
            ui.label(RichText::new("Clippy").family(bold()).size(20.0).color(TEXT));
            badge(ui, concat!("v", env!("CARGO_PKG_VERSION")), MUTED).on_hover_text("The version you have installed");
        });
        ui.add_space(18.0);

        egui::Frame::none().fill(BG).stroke(egui::Stroke::new(1.0_f32, LINE)).rounding(10.0).inner_margin(Margin::same(14.0)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if self.main_running {
                // Si no puede grabar se ve acá, en todas las páginas, con el motivo (la bandeja avisa una sola vez).
                let elapsed = self.recording_for(ui.ctx());
                let working = self.cfg.enabled || elapsed.is_some();
                let error = self.recorder.error.clone().filter(|_| working);
                let hidden = self.recorder.hidden.clone().filter(|_| working && error.is_none());
                ui.horizontal(|ui| {
                    let (txt, dot, col) = if error.is_some() {
                        ("Can't record".to_string(), DANGER, DANGER)
                    } else if hidden.is_some() {
                        ("Can't see the game".into(), DANGER, DANGER)
                    } else if let Some(s) = elapsed {
                        (format!("Recording {}", fmt_clock(s)), REC, TEXT)
                    } else if self.cfg.enabled {
                        ("Clips on".into(), WHITE, TEXT)
                    } else {
                        ("Clips paused".into(), MUTED, MUTED)
                    };
                    status_dot(ui, dot);
                    ui.label(RichText::new(txt).family(bold()).color(col));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        toggle(ui, &mut self.cfg.enabled).on_hover_text(if self.cfg.enabled { "Pause clips" } else { "Resume clips" });
                    });
                });
                let sub = if let Some(e) = error {
                    format!("{e} Clippy keeps trying by itself.")
                } else if let Some(h) = hidden {
                    h
                } else if self.cfg.enabled {
                    let (key, secs) = (hotkey_name(self.cfg.hotkey_vk, self.cfg.hotkey_mods), fmt_secs(self.cfg.seconds));
                    match self.recording_game() {
                        Some(g) => format!("{g} · {key} saves the last {secs}"),
                        None => format!("{key} saves the last {secs}"),
                    }
                } else if elapsed.is_some() {
                    "The last seconds aren't being kept".into()
                } else {
                    "The last seconds aren't being kept. You can still record.".into()
                };
                ui.add(egui::Label::new(RichText::new(sub).size(12.5).color(MUTED)).wrap());
            } else {
                ui.horizontal(|ui| {
                    status_dot(ui, MUTED);
                    ui.label(RichText::new("The recorder is closed").family(bold()).color(TEXT));
                });
                ui.add_space(4.0);
                if wide_button(ui, "Start recorder", Kind::Primary, 34.0).clicked() {
                    Mode::Tray { background: false }.launch();
                }
            }
        });
        ui.add_space(18.0);

        ui.label(RichText::new("SETTINGS").size(11.0).color(MUTED).extra_letter_spacing(1.2));
        ui.add_space(2.0);
        for (page, label) in [
            (Page::Home, "Home"),
            (Page::Clips, "Clips"),
            (Page::Recording, "Recording"),
            (Page::Camera, "Camera"),
            (Page::Audio, "Audio"),
            (Page::Keys, "Shortcuts"),
            (Page::General, "General"),
        ] {
            if nav_item(ui, label, self.page == page).clicked() {
                self.page = page;
                self.quality_changed = None;
                self.end_capture();
                // Al entrar a Clips se vuelven a buscar los monitores (pudo conectarse otro).
                if page == Page::Clips {
                    self.monitors = monitors();
                }
                // Lo mismo con las cámaras.
                self.cameras = None;
            }
        }
    }

    /// Lo de abajo, armado de abajo hacia arriba.
    fn nav_foot(&mut self, ui: &mut egui::Ui) {
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            if wide_button(ui, "Quit Clippy", Kind::Danger, 36.0).on_hover_text("Stops recording and closes everything").clicked() {
                self.confirm_quit = true;
            }
            ui.add_space(14.0);
            divider(ui);
            ui.add_space(14.0);
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let w = ui.available_width();
                if icon_button(ui, Glyph::Folder, "Clips folder", Kind::Secondary, egui::vec2(w, 36.0)).clicked() {
                    open_folder(&self.cfg.output_dir);
                }
                // Un solo botón principal: con la grabadora cerrada, lo principal es abrirla.
                let editor = if self.main_running { Kind::Primary } else { Kind::Secondary };
                if icon_button(ui, Glyph::Film, "Open editor", editor, egui::vec2(w, 42.0)).clicked() {
                    Mode::Editor(None).launch();
                }
                self.update_button(ui);
            });
        });
    }

    pub(super) fn home_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Home", "Clippy is always recording in the background. Press your key and the last seconds become a clip.");
        // Lo primero que se busca: con qué tecla se guarda un clip. Va arriba y se cambia ahí mismo.
        self.clip_key_hero(ui);
        ui.add_space(12.0);
        self.editor_hero(ui);
        ui.add_space(22.0);
        self.summary_section(ui);
    }

    pub(super) fn clips_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Clips", "What gets recorded, how your clips look and where they're saved.");
        self.screen_section(ui);
        self.length_section(ui);
        self.quality_section(ui);
        self.storage_section(ui);
    }

    pub(super) fn recording_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Recording", "Record as long as you want into a single video. You can keep saving clips meanwhile.");
        self.record_hero(ui);
        ui.add_space(22.0);
        self.quality_section(ui);
        self.record_file_section(ui);
    }

    pub(super) fn camera_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Camera", "Put yourself in a corner of your clips and recordings.");
        self.camera_hero(ui);
        ui.add_space(22.0);
        self.camera_section(ui);
    }

    pub(super) fn audio_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Audio", "Which sounds go into your clips and recordings. Each one has its own volume.");
        self.audio_section(ui);
    }

    pub(super) fn keys_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Shortcuts", "Keys that work at any time, even inside a game.");
        self.global_keys_section(ui);
    }

    pub(super) fn general_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "General", "Startup, sounds, updates and app data.");
        self.general_section(ui);
        self.about_section(ui);
    }

    /// Versión nueva: un botón más al pie de la barra lateral, del tamaño de los otros (como en
    /// Discord o Medal), no un cartel. La bandeja ya avisa con una notificación.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        let Some((v, _)) = self.update.clone() else { return };
        let busy = self.update_busy();
        // El pie se arma de abajo hacia arriba: lo primero que se agrega queda abajo del botón.
        if let Some(Err(e)) = self.update_status.lock().unwrap().clone() {
            let msg = format!("Couldn't update: {e}");
            ui.add(egui::Label::new(RichText::new(msg).size(12.0).color(DANGER)).wrap());
        }
        let label = if busy { format!("Downloading {v}…") } else { format!("Update to {v}") };
        let cur = update::current();
        let tip = format!("You have {cur}.");
        let size = egui::vec2(ui.available_width(), 36.0);
        let r = ui.add_enabled_ui(!busy, |ui| icon_button(ui, Glyph::Download, &label, Kind::Secondary, size)).inner;
        // Primero se confirma, viendo qué trae la versión nueva.
        if r.on_hover_text(&tip).on_disabled_hover_text(&tip).clicked() {
            self.confirm_update = Some((v.clone(), update::notes(&v)));
        }
    }

    /// Tarjeta principal: la tecla para guardar clips.
    fn clip_key_hero(&mut self, ui: &mut egui::Ui) {
        let (key, secs) = (hotkey_name(self.cfg.hotkey_vk, self.cfg.hotkey_mods), fmt_secs(self.cfg.seconds));
        let about = match self.recording_game() {
            Some(g) => format!("Recording {g}: press {key} at any time and the last {secs} are saved."),
            None => format!("Press {key} at any time, even in game, and the last {secs} are saved."),
        };
        self.key_hero(ui, GlobalAction::SaveClip, "Your key to save clips", about, |_, _| {});
    }

    /// Tarjeta principal de Grabación: su tecla, cuánto lleva y un botón que hace lo mismo.
    fn record_hero(&mut self, ui: &mut egui::Ui) {
        let elapsed = self.recording_for(ui.ctx());
        let (vk, mods) = self.cfg.hotkey(GlobalAction::Record);
        let title = match elapsed {
            Some(s) => format!("Recording {}", fmt_clock(s)),
            None => "Your key to record".into(),
        };
        let about = if vk == 0 {
            // La de fábrica se deja libre si ya hacía otra cosa.
            match GlobalAction::ALL.into_iter().find(|&a| self.cfg.hotkey(a) == (RECORD_VK, 0)) {
                Some(a) => format!("{} is already your key for “{}”. Pick another one, or use the button.", hotkey_name(RECORD_VK, 0), a.label()),
                None => "Pick a key to start and stop without leaving the game, or use the button.".into(),
            }
        } else if elapsed.is_some() {
            format!("Press {} again to stop. The video is written as you go: if your PC turns off, it isn't lost.", hotkey_name(vk, mods))
        } else {
            format!("Press {0} to start, even in game, and {0} again to stop.", hotkey_name(vk, mods))
        };
        self.key_hero(ui, GlobalAction::Record, &title, about, |app, ui| {
            if !app.main_running {
                return;
            }
            ui.add_space(4.0);
            let on = elapsed.is_some();
            // Ancho fijo: al cambiar el texto no se corre.
            if button_sized(ui, if on { "Stop recording" } else { "Start recording" }, Kind::Secondary, egui::vec2(160.0, 36.0)).clicked() {
                post_tray(WM_RECORD, !on as usize);
            }
        });
    }

    /// La tecla de un atajo dibujada como una tecla, que se toca para cambiarla, con lo que hace al lado. `more`: lo que va debajo.
    fn key_hero(&mut self, ui: &mut egui::Ui, a: GlobalAction, title: &str, about: String, more: impl FnOnce(&mut Self, &mut egui::Ui)) {
        let (vk, mods) = self.cfg.hotkey(a);
        let waiting = self.capturing == Some(a);
        hero_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 22.0;
                let text = if waiting {
                    "Press…".to_string()
                } else if vk == 0 {
                    "Not set".to_string()
                } else {
                    hotkey_name(vk, mods)
                };
                if keycap(ui, &text, waiting).on_hover_text("Click to change the key").clicked() {
                    self.start_capture(a);
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.add_space(4.0);
                    ui.label(RichText::new(title).family(bold()).size(20.0).color(TEXT));
                    let sub = if waiting { format!("Press the new key. {CAPTURE_HINT}") } else { about };
                    ui.add(egui::Label::new(RichText::new(sub).color(MUTED)).wrap());
                    let note = match &self.global_note {
                        Some(n) if !waiting => n.clone(),
                        _ => "Click the key to change it.".to_string(),
                    };
                    ui.label(RichText::new(note).size(12.5).color(MUTED));
                    more(self, ui);
                });
            });
        });
    }

    /// Segundos que lleva la grabación larga, si hay una. Mientras tanto la ventana se repinta una vez por segundo.
    fn recording_for(&self, ctx: &egui::Context) -> Option<u64> {
        let since = self.recorder.recording.filter(|_| self.main_running)?;
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        ctx.request_repaint_after(Duration::from_millis(1001 - now.subsec_millis() as u64));
        Some(now.as_secs().saturating_sub(since))
    }

    /// El juego que se está grabando ahora (solo con la grabadora andando y sin pausa).
    fn recording_game(&self) -> Option<&str> {
        self.recorder.game.as_deref().filter(|_| self.main_running && self.cfg.enabled && self.recorder.error.is_none())
    }

    /// Tarjeta destacada para abrir el editor.
    fn editor_hero(&mut self, ui: &mut egui::Ui) {
        hero_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("Clip editor").family(bold()).size(17.0).color(TEXT));
                    ui.label(RichText::new("Trim, join and export your plays into a single video.").color(MUTED));
                    let info = match self.clips {
                        (0, _) => "No saved clips yet.".to_string(),
                        (n, last) => {
                            let (count, when) = (fmt_count(n), last.map(ago).unwrap_or_default());
                            match n {
                                1 => format!("{count} saved clip · the last one {when}"),
                                _ => format!("{count} saved clips · the last one {when}"),
                            }
                        }
                    };
                    ui.label(RichText::new(info).size(12.5).color(MUTED));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icon_button(ui, Glyph::Film, "Open editor", Kind::Secondary, egui::vec2(150.0, 40.0)).clicked() {
                        Mode::Editor(None).launch();
                    }
                });
            });
        });
    }

    /// Cómo se graba ahora, de un vistazo, con un acceso a cada página.
    fn summary_section(&mut self, ui: &mut egui::Ui) {
        let video = format!("{} · {}", video_label(self.cfg.video), self.monitor_label());
        let record = match self.cfg.hotkey(GlobalAction::Record) {
            (0, _) => "Same quality as your clips · no key set".into(),
            (vk, mods) => format!("Same quality as your clips · {} starts and stops", hotkey_name(vk, mods)),
        };
        let sounds: Vec<&str> = [(self.cfg.game_audio, "game"), (self.cfg.desktop_audio, "desktop"), (self.cfg.mic_audio, "microphone")]
            .into_iter()
            .filter_map(|(on, n)| on.then_some(n))
            .collect();
        let audio = if sounds.is_empty() { "No sound".to_string() } else { format!("Records {}", sounds.join(", ")) };
        let camera = self.camera_label().to_string();
        section(ui, "Right now", |ui| {
            let rows =
                [("Clips", video, Page::Clips), ("Recording", record, Page::Recording), ("Camera", camera, Page::Camera), ("Audio", audio, Page::Audio)];
            for (i, (title, value, page)) in rows.into_iter().enumerate() {
                if i > 0 {
                    divider(ui);
                }
                setting(ui, title, value, |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        if button(ui, "Change", Kind::Secondary).clicked() {
                            self.page = page;
                        }
                    });
                });
            }
        });
    }

    /// Qué monitor se graba, en pocas palabras.
    fn monitor_label(&self) -> String {
        if self.cfg.monitor.is_empty() {
            return "game's monitor".into();
        }
        match self.monitors.iter().find(|(n, _)| *n == self.cfg.monitor) {
            Some((n, _)) => format!("Monitor {}", n.trim_start_matches(|c: char| !c.is_ascii_digit())),
            None => "monitor disconnected".into(),
        }
    }

    pub(super) fn about_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "About", |ui| {
            let about = match &self.check_note {
                Some(note) => note.clone(),
                None => "Clippy also checks by itself once a day and lets you know from the tray.".to_string(),
            };
            setting(ui, concat!("Clippy ", env!("CARGO_PKG_VERSION")), about, |ui| {
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| match self.update.clone() {
                    Some((v, _)) => {
                        let busy = self.update_busy();
                        let label = if busy { "Updating…".to_string() } else { format!("Update to {v}") };
                        if ui.add_enabled_ui(!busy, |ui| button(ui, &label, Kind::Secondary)).inner.clicked() {
                            self.start_update();
                        }
                    }
                    None => {
                        let label = if self.checking { "Checking…" } else { "Check for updates" };
                        // Ancho fijo: al pasar a "Checking…" no se achica ni se corre.
                        let size = egui::vec2(190.0, 0.0);
                        if ui.add_enabled_ui(!self.checking, |ui| button_sized(ui, label, Kind::Secondary, size)).inner.clicked() {
                            self.start_check();
                        }
                    }
                });
            });
            self.finish_check(ui.ctx());
            divider(ui);
            let dir = app_dir().display().to_string();
            setting(ui, "Data and log", format!("Settings and clippy.log, useful if something goes wrong: {dir}"), |ui| {
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    if icon_button(ui, Glyph::Folder, "Open folder", Kind::Secondary, egui::Vec2::ZERO).clicked() {
                        open_folder(&app_dir());
                    }
                });
            });
        });
    }

    /// Qué se graba: toda la pantalla o solo el juego, qué monitor y el cursor.
    fn screen_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Screen", |ui| {
            let about = if self.cfg.capture_mode == CaptureMode::GamesOnly {
                "Records only the fullscreen game. If you minimize it or cover it with another window, that part of the clip goes black and your desktop isn't shown."
            } else {
                "Records everything on the monitor: games, desktop and other windows."
            };
            setting(ui, "What's recorded", about, |ui| {
                let opts = [(CaptureMode::Screen, "Whole screen"), (CaptureMode::GamesOnly, "Games only")];
                seg(ui, &mut self.cfg.capture_mode, &opts);
            });
            divider(ui);
            let about = if self.cfg.monitor.is_empty() {
                "Automatic records the monitor your game is on, and with no game, the one with the window you're using. Pick one to always record that monitor."
            } else {
                "Always records this monitor, even if the game is on another one. Changing it starts the recording again."
            };
            setting(ui, "Monitor", about, |ui| self.monitor_picker(ui));
            // "Solo juegos" graba el juego, y en un juego el cursor no va: ahí no aplica.
            if self.cfg.capture_mode == CaptureMode::Screen {
                divider(ui);
                setting(ui, "Record the cursor", "Draws the mouse pointer in the clip. Only when there's no game on screen: games draw their own.", |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        toggle(ui, &mut self.cfg.cursor);
                    });
                });
            }
        });
    }

    fn monitor_picker(&mut self, ui: &mut egui::Ui) {
        const AUTO: &str = "Automatic (game's monitor)";
        let current = if self.cfg.monitor.is_empty() {
            AUTO.to_string()
        } else {
            self.monitors
                .iter()
                .find(|(n, _)| *n == self.cfg.monitor)
                .map(|(_, l)| l.clone())
                .unwrap_or_else(|| "Disconnected monitor (records automatically)".into())
        };
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, "Refresh", Kind::Secondary).on_hover_text("Look for connected monitors").clicked() {
                    self.monitors = monitors();
                }
                let w = ui.available_width() - 8.0;
                egui::ComboBox::from_id_salt("monitor")
                    .width(w)
                    .truncate()
                    .selected_text(current.clone())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.cfg.monitor, String::new(), AUTO);
                        for (name, label) in self.monitors.clone() {
                            ui.selectable_value(&mut self.cfg.monitor, name, label);
                        }
                    })
                    .response
                    .on_hover_text(current);
            });
        });
    }

    /// Con qué se codifica, mientras graba. Si es el procesador, por qué y qué cambia.
    fn encoder_row(&self, ui: &mut egui::Ui) {
        let Some(d) = self.recorder.device.as_ref().filter(|_| self.main_running) else { return };
        const GPU: &str = "Your graphics card captures, scales and compresses the video, so it barely affects your game. The processor only handles the sound and writing the file.";
        let (label, about) = match d {
            Device::Gpu(Some(v)) => (format!("Graphics card ({v})"), GPU.to_string()),
            Device::Gpu(None) => ("Graphics card".to_string(), GPU.to_string()),
            Device::Cpu => {
                let (p, fps) = (CPU_MAX_SHORT, CPU_MAX_FPS);
                (
                    "Processor".to_string(),
                    format!("Your graphics card has no video encoder or it couldn't be used, so Clippy uses the processor and records up to {p}p at {fps} frames per second so it doesn't slow down your game."),
                )
            }
        };
        divider(ui);
        setting(ui, "Encoding with", about, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                badge(ui, &label, TEXT);
            });
        });
    }

    fn length_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Length", |ui| {
            let max = self.cfg.max_seconds();
            let key = hotkey_name(self.cfg.hotkey_vk, self.cfg.hotkey_mods);
            let mut about = format!("How much is saved when you press {key}: the last {}.", fmt_secs(self.cfg.seconds));
            if max < MAX_SECONDS {
                about += &format!(" With this quality and your PC's RAM, it goes up to {}.", fmt_secs(max));
            }
            setting(ui, "Clip length", about, |ui| {
                slider_width(ui, 70.0);
                ui.add(egui::Slider::new(&mut self.cfg.seconds, MIN_SECONDS..=max).step_by(5.0).custom_formatter(|v, _| fmt_secs(v as u32)));
            });
        });
    }

    /// Cómo se codifica el video. Es la misma para los clips y la grabación larga: va en las dos páginas y lo avisa.
    fn quality_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Video quality", |ui| {
            // Siempre un renglón: al cambiar algo se destaca sin correr lo que hay debajo.
            let (note, col) = match self.quality_changed {
                None => ("Shared by clips and recordings: changing it changes both.", MUTED),
                Some(Some(t)) if self.main_running && self.recorder.recording == Some(t) => {
                    ("Changed for clips and recordings, once this recording ends.", TEXT)
                }
                Some(_) => ("Changed for clips and recordings.", TEXT),
            };
            ui.label(RichText::new(note).family(bold()).size(13.0).color(col));
            divider(ui);
            let before = self.cfg.video;
            self.video_rows(ui);
            if self.cfg.video != before {
                self.quality_changed = Some(self.recorder.recording);
                // Más calidad, menos segundos entran en la RAM: se recorta en el mismo cuadro.
                self.cfg.seconds = self.cfg.seconds.min(self.cfg.max_seconds());
            }
            self.encoder_row(ui);
        });
    }

    /// Las filas que eligen la calidad, la resolución, los cuadros por segundo y el formato.
    fn video_rows(&mut self, ui: &mut egui::Ui) {
        const COST: &str = "Higher quality makes bigger files and lets fewer seconds fit in a clip.";
        let v = &mut self.cfg.video;
        let by_hand = self.custom_quality || !QUALITY.contains(&v.bitrate_mbps);
        let about = if by_hand {
            format!("At 1080p and 60 fps, 40 to 60 Mbps already looks great; at 1440p or 4K, go for 80 or more. {COST}")
        } else {
            format!("How sharp the video looks. {COST}")
        };
        setting(ui, "Quality", about, |ui| {
            // 0 = "Personalizada": se elige el bitrate a mano.
            let mut q = if by_hand { 0 } else { v.bitrate_mbps };
            let opts = [(QUALITY[0], "Low"), (QUALITY[1], "Medium"), (QUALITY[2], "High"), (0, "Custom")];
            if seg(ui, &mut q, &opts) {
                self.custom_quality = q == 0;
                if q != 0 {
                    v.bitrate_mbps = q;
                }
            }
            if by_hand {
                slider_width(ui, 90.0);
                ui.add(egui::Slider::new(&mut v.bitrate_mbps, MIN_MBPS..=MAX_MBPS).suffix(" Mbps"));
            }
        });
        divider(ui);
        setting(
            ui,
            "Resolution",
            "Keeps your monitor's shape: if you play stretched, the video comes out stretched just as you see it. Lower resolution, lighter files.",
            |ui| {
                let labels = RESOLUTIONS.map(|r| if r == 0 { "Native".to_string() } else { format!("{r}p") });
                let opts: Vec<(u32, &str)> = RESOLUTIONS.iter().zip(&labels).map(|(&r, l)| (r, l.as_str())).collect();
                seg(ui, &mut v.resolution, &opts);
            },
        );
        divider(ui);
        setting(
            ui,
            "Frames per second",
            "60 looks smooth in most games. 120 is smoother in fast games but makes bigger files; 30 makes the lightest ones.",
            |ui| {
                seg(ui, &mut v.fps, &[(30, "30"), (60, "60"), (120, "120")]);
            },
        );
        divider(ui);
        let about = match v.codec {
            Codec::H264 => "MP4 video (H.264): plays on any PC, phone, Discord or WhatsApp.",
            Codec::Hevc => "MP4 video (H.265): the same image in files a third lighter. Some PCs need “HEVC Video Extensions” (Microsoft Store) to play it, and Discord or WhatsApp may not play it. If your graphics card doesn't support it, it records in H.264.",
        };
        setting(ui, "Format", about, |ui| {
            let opts = [(Codec::H264, Codec::H264.label()), (Codec::Hevc, Codec::Hevc.label())];
            seg(ui, &mut v.codec, &opts);
        });
    }

    /// Cuándo se ve la cámara, en pocas palabras.
    fn camera_label(&self) -> &'static str {
        match self.cfg.camera.when {
            CameraWhen::Off => "Off",
            CameraWhen::Recording => "While recording",
            CameraWhen::Always => "Always, in clips and recordings",
        }
    }

    /// Tarjeta principal de Cámara: en qué parte del video va.
    fn camera_hero(&mut self, ui: &mut egui::Ui) {
        /// Lo que se muestra al lado de la pantalla, si entra.
        const TEXT_W: f32 = 240.0;
        let error = self.recorder.camera.clone().filter(|_| self.main_running);
        let cam = &mut self.cfg.camera;
        hero_card(ui, |ui| {
            let total = ui.available_width();
            let wide = total >= 600.0;
            let screen = ui.input(|i| i.viewport().monitor_size).filter(|s| s.y > 0.0).map_or(16.0 / 9.0, |s| s.x / s.y);
            let mut picker = |ui: &mut egui::Ui, w: f32| {
                // Casi todas las cámaras son 16:9.
                let h = cam.size as f32 / 100.0;
                placer(ui, w, screen, egui::vec2(h * 16.0 / 9.0 / screen, h), "Camera", &mut cam.x, &mut cam.y).on_hover_text("Drag it anywhere");
            };
            let text = |ui: &mut egui::Ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.label(RichText::new("Where your camera goes").family(bold()).size(20.0).color(TEXT));
                let about = "Drag the box. The camera becomes part of the video: it can't be moved or taken out later.";
                ui.add(egui::Label::new(RichText::new(about).color(MUTED)).wrap());
                if let Some(e) = error {
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(RichText::new(format!("{e} Clippy keeps trying by itself.")).size(12.5).color(DANGER)).wrap());
                }
            };
            if wide {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 24.0;
                    picker(ui, (total - TEXT_W - 24.0).min(460.0));
                    ui.vertical(text);
                });
            } else {
                text(ui);
                ui.add_space(12.0);
                picker(ui, total);
            }
        });
    }

    fn camera_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Settings", |ui| {
            let about = match self.cfg.camera.when {
                CameraWhen::Off => "Your camera stays off: Clippy doesn't open it.",
                CameraWhen::Recording => "It turns on when you start recording and off when you stop. Clips you save meanwhile have it too.",
                CameraWhen::Always => "Clips are made of the last seconds, so your camera and its light stay on the whole time. Pausing clips turns it off.",
            };
            setting(ui, "Show your camera", about, |ui| {
                let opts = [(CameraWhen::Off, "Off"), (CameraWhen::Recording, "While recording"), (CameraWhen::Always, "Always")];
                seg(ui, &mut self.cfg.camera.when, &opts);
            });
            divider(ui);
            setting(ui, "Camera", "Which camera to use. Automatic takes the first one Windows finds.", |ui| self.camera_picker(ui));
            divider(ui);
            setting(ui, "Size", "How much of the video's height it takes.", |ui| {
                slider_width(ui, 70.0);
                ui.add(egui::Slider::new(&mut self.cfg.camera.size, MIN_CAMERA..=MAX_CAMERA).suffix(" %"));
            });
        });
    }

    fn camera_picker(&mut self, ui: &mut egui::Ui) {
        const AUTO: &str = "Automatic";
        // Se buscan recién acá: no prende ninguna.
        let found = self.cameras.get_or_insert_with(cameras).clone();
        let current = if found.is_empty() {
            "No camera connected".to_string()
        } else if self.cfg.camera.device.is_empty() {
            AUTO.to_string()
        } else {
            found.iter().find(|(id, _)| *id == self.cfg.camera.device).map_or_else(|| "Camera disconnected".into(), |(_, n)| n.clone())
        };
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, "Refresh", Kind::Secondary).on_hover_text("Look for connected cameras").clicked() {
                    self.cameras = None;
                }
                let w = ui.available_width() - 8.0;
                egui::ComboBox::from_id_salt("camera")
                    .width(w)
                    .truncate()
                    .selected_text(current.clone())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.cfg.camera.device, String::new(), AUTO);
                        for (id, name) in found {
                            ui.selectable_value(&mut self.cfg.camera.device, id, name);
                        }
                    })
                    .response
                    .on_hover_text(current);
            });
        });
    }

    /// Dónde quedan las grabaciones y cuánto ocupan.
    fn record_file_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "File", |ui| {
            let v = self.cfg.video;
            let hour = (v.codec.bitrate(v.bitrate_mbps) / 8 + AAC_BYTES_PER_SECOND) as f64 * 3600.0;
            let mut about = String::from("At most, with everything moving: a still screen takes much less.");
            if let Some(free) = self.free {
                let left = (free as f64 / hour * 60.0) as u32;
                let left = if left < 60 { format!("{left} min") } else { format!("{} h", left / 60) };
                about += &format!(" With {} free on this disk, at least {left} fit. It stops by itself before the disk fills up.", fmt_bytes(free as f64));
            }
            setting(ui, "Size", about, |ui| {
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    badge(ui, &format!("Up to {} per hour", fmt_bytes(hour)), TEXT);
                });
            });
            divider(ui);
            let path = self.cfg.output_dir.display().to_string();
            setting(ui, "Folder", format!("Recordings are saved with your clips, in the game's folder: {path}"), |ui| {
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    if icon_button(ui, Glyph::Folder, "Open", Kind::Secondary, egui::Vec2::ZERO).clicked() {
                        open_folder(&self.cfg.output_dir);
                    }
                });
            });
        });
    }

    /// Dónde se guardan los clips y cuánta memoria ocupa grabar.
    fn storage_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Storage", |ui| {
            let path = self.cfg.output_dir.display().to_string();
            setting(ui, "Clips folder", format!("Where clips are saved: {path}"), |ui| {
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    if button(ui, "Change", Kind::Secondary).clicked() {
                        if let Some(p) = rfd::FileDialog::new().set_title("Folder for clips").set_directory(&self.cfg.output_dir).pick_folder() {
                            self.cfg.output_dir = p;
                        }
                    }
                    if icon_button(ui, Glyph::Folder, "Open", Kind::Ghost, egui::Vec2::ZERO).clicked() {
                        open_folder(&self.cfg.output_dir);
                    }
                });
            });
            divider(ui);
            setting(
                ui,
                "Memory",
                "The last seconds are kept in RAM, never on disk, until you save. Approximate, as Task Manager shows it: it goes up a bit with more seconds, higher quality or lots of motion.",
                |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        badge(ui, &format!("About {}", fmt_bytes(self.cfg.typical_ram_mb() as f64 * 1e6)), TEXT);
                    });
                },
            );
        });
    }

    pub(super) fn global_keys_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Global shortcuts", |ui| {
            for a in GlobalAction::ALL {
                // Guardar clip siempre tiene tecla; los demás se pueden quitar.
                let optional = a != GlobalAction::SaveClip;
                if optional {
                    divider(ui);
                }
                let (vk, mods) = self.cfg.hotkey(a);
                let mut about = a.about().to_string();
                if (vk, mods) == BROWSER_FULLSCREEN {
                    about += " While Clippy is open, F11 won't put your browser in full screen.";
                }
                setting(ui, a.label(), about, |ui| {
                    let capturing = self.capturing == Some(a);
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        if optional && vk != 0 && !capturing && button(ui, "Remove", Kind::Ghost).clicked() {
                            let (v, m) = self.cfg.hotkey_mut(a);
                            *v = 0;
                            *m = 0;
                        }
                        let text = if capturing {
                            "Press a key…".to_string()
                        } else if vk == 0 {
                            "Not set".to_string()
                        } else {
                            hotkey_name(vk, mods)
                        };
                        let kind = if capturing { Kind::Selected } else { Kind::Secondary };
                        let w = ui.available_width();
                        if button_sized(ui, &text, kind, egui::vec2(w, 34.0)).on_hover_text("Click, then press the new key").clicked() {
                            self.start_capture(a);
                        }
                    });
                });
            }
        });
        let note = if self.capturing.is_some() {
            CAPTURE_HINT.to_string()
        } else if let Some(n) = &self.global_note {
            n.clone()
        } else {
            "Editor shortcuts are changed from the editor, in “Editor settings” (the gear).".to_string()
        };
        ui.label(RichText::new(note).size(12.5).color(MUTED));
    }

    fn audio_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Sources", |ui| {
            let about = if self.cfg.game_audio {
                "The sound of the game you have in fullscreen, detected automatically. While there isn't one, everything goes to Desktop."
            } else {
                "Muted: the game won't be heard in clips."
            };
            volume_setting(ui, "Game", about, &mut self.cfg.game_audio, &mut self.cfg.game_volume, 100);
            divider(ui);
            let about = if self.cfg.desktop_audio {
                "Everything else you hear: Discord, music, the browser."
            } else {
                "Muted: Discord, music and other apps won't be heard in clips."
            };
            volume_setting(ui, "Desktop", about, &mut self.cfg.desktop_audio, &mut self.cfg.desktop_volume, 100);
            divider(ui);
            let about = if self.cfg.mic_audio {
                "Your voice is mixed into the clip. You can also turn it on or off from the tray icon."
            } else {
                "Off: your voice isn't in clips."
            };
            volume_setting(ui, "Microphone", about, &mut self.cfg.mic_audio, &mut self.cfg.mic_volume, 200);
            if self.cfg.mic_audio {
                divider(ui);
                setting(ui, "Microphone device", "Which microphone records your voice. Windows default follows the one set in Windows sound settings.", |ui| {
                    self.mic_picker(ui);
                });
            }
        });
        section(ui, "Tracks", |ui| {
            let about = if self.cfg.separate_audio {
                "Clips and recordings also keep the game, Discord, music, your microphone and everything else on their own tracks, so you can remove any of them later in the editor. Music means an app like Spotify: what plays in the browser goes with everything else."
            } else {
                "Off: all the sound is mixed into one track, and nothing can be removed from it later."
            };
            setting(ui, "Separate audio tracks", about, |ui| {
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    toggle(ui, &mut self.cfg.separate_audio);
                });
            });
        });
    }

    fn mic_picker(&mut self, ui: &mut egui::Ui) {
        let default = "Windows default";
        let current = if self.cfg.mic_device.is_empty() {
            default.to_string()
        } else {
            self.mics
                .iter()
                .find(|(id, _)| *id == self.cfg.mic_device)
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| "Microphone disconnected".into())
        };
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, "Refresh", Kind::Secondary).on_hover_text("Look for connected microphones").clicked() {
                    self.mics = audio::capture_devices();
                }
                let w = ui.available_width() - 8.0;
                egui::ComboBox::from_id_salt("mic")
                    .width(w)
                    .truncate()
                    .selected_text(current.clone())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.cfg.mic_device, String::new(), default);
                        for (id, name) in self.mics.clone() {
                            ui.selectable_value(&mut self.cfg.mic_device, id, name);
                        }
                    })
                    .response
                    .on_hover_text(current);
            });
        });
    }

    pub(super) fn general_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Preferences", |ui| {
            setting(ui, "Start with Windows", "Opens Clippy in the tray when you turn on your PC, so it's always ready to save a clip.", |ui| {
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    let mut a = self.autostart;
                    if toggle(ui, &mut a).changed() {
                        autostart::set(a);
                        self.autostart = autostart::enabled();
                    }
                });
            });
            divider(ui);
            setting(
                ui,
                "Sound on save",
                "Plays a short sound when a clip is saved and when a recording starts or stops, so you know it worked without leaving the game. It isn't heard in the video.",
                |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        toggle(ui, &mut self.cfg.sound_on_save);
                        if button(ui, "Test sound", Kind::Ghost).clicked() {
                            sound::play_saved();
                        }
                    });
                },
            );
            divider(ui);
            setting(
                ui,
                "Notification on save",
                "Shows a Windows notification with each saved clip or recording: click it to open the editor. While you play in full screen, Windows may keep it in the notification center.",
                |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        toggle(ui, &mut self.cfg.notify_on_save);
                    });
                },
            );
        });
    }
}

/// Un video en pocas palabras: "1080p · 60 fps · 30 Mbps · H.264".
fn video_label(v: Video) -> String {
    let res = match v.resolution {
        0 => "Native resolution".to_string(),
        r => format!("{r}p"),
    };
    format!("{res} · {} fps · {} Mbps · {}", v.fps, v.bitrate_mbps, v.codec.label())
}

/// Ajuste de audio: interruptor y volumen (hasta `max` %).
fn volume_setting(ui: &mut egui::Ui, title: &str, about: &str, on: &mut bool, vol: &mut u32, max: u32) {
    setting(ui, title, about, |ui| {
        ui.horizontal(|ui| {
            toggle(ui, on).on_hover_text(if *on { "Mute" } else { "Unmute" });
            ui.add_space(8.0);
            ui.add_enabled_ui(*on, |ui| {
                slider_width(ui, 70.0);
                ui.add(egui::Slider::new(vol, 0..=max).suffix(" %"));
            });
        });
    });
}

fn ago(t: SystemTime) -> String {
    let s = SystemTime::now().duration_since(t).map(|d| d.as_secs()).unwrap_or(0);
    // La unidad en singular y plural.
    let ago = |n: u64, [one, many]: [&str; 2]| {
        let unit = if n == 1 { one } else { many };
        format!("{n} {unit} ago")
    };
    match s {
        0..=59 => "a moment ago".into(),
        60..=3599 => ago(s / 60, ["min", "min"]),
        3600..=86_399 => ago(s / 3600, ["h", "h"]),
        86_400..=172_799 => "yesterday".into(),
        172_800..=604_799 => ago(s / 86_400, ["day", "days"]),
        604_800..=2_591_999 => ago(s / 604_800, ["week", "weeks"]),
        2_592_000..=31_535_999 => ago(s / 2_592_000, ["month", "months"]),
        _ => ago(s / 31_536_000, ["year", "years"]),
    }
}
