//! Atajos del editor: acciones, teclas por defecto, detección y la lista editable.

use std::collections::BTreeMap;

use eframe::egui::{self, Align, Layout, RichText};
use serde::{Deserialize, Serialize};

use crate::ui_kit::theme::*;

/// Combinación de teclas del editor (tecla con el nombre de egui, ej. "Space", "D", "ArrowLeft").
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Default)]
pub struct Combo {
    pub key: String,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
}

/// Atajos que el usuario cambió (id de acción -> combinación); el resto usa el de fábrica.
pub type Keys = BTreeMap<String, Combo>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Act {
    PlayPause,
    PrevFrame,
    NextFrame,
    Back,
    Forward,
    ToStart,
    ToEnd,
    Split,
    Duplicate,
    Delete,
    Freeze,
    Marker,
    MuteClip,
    Link,
    Separate,
    Magnet,
    Undo,
    Redo,
    ZoomIn,
    ZoomOut,
    ZoomFit,
    Fullscreen,
    Import,
    Export,
    Shortcuts,
}

pub const ALL: [Act; 25] = [
    Act::PlayPause,
    Act::PrevFrame,
    Act::NextFrame,
    Act::Back,
    Act::Forward,
    Act::ToStart,
    Act::ToEnd,
    Act::Split,
    Act::Duplicate,
    Act::Delete,
    Act::Freeze,
    Act::Marker,
    Act::MuteClip,
    Act::Link,
    Act::Separate,
    Act::Magnet,
    Act::Undo,
    Act::Redo,
    Act::ZoomIn,
    Act::ZoomOut,
    Act::ZoomFit,
    Act::Fullscreen,
    Act::Import,
    Act::Export,
    Act::Shortcuts,
];

/// Grupos de la lista de atajos, en el idioma actual.
pub fn groups() -> [&'static str; 4] {
    [
        "Playback",
        "Editing",
        "View",
        "File",
    ]
}

fn k(key: &str, ctrl: bool, shift: bool) -> Combo {
    Combo { key: key.into(), ctrl, shift, alt: false }
}

impl Act {
    /// Cambia las piezas de la línea de tiempo (sus posiciones o su cantidad).
    pub fn edits_timeline(self) -> bool {
        matches!(self, Act::Split | Act::Duplicate | Act::Delete | Act::Freeze | Act::MuteClip | Act::Link | Act::Separate | Act::Undo | Act::Redo)
    }

    /// Lo que se puede hacer en pantalla completa: moverse por el video (y salir).
    pub fn in_fullscreen(self) -> bool {
        self.group() == groups()[0] || self == Act::Fullscreen
    }

    pub fn id(self) -> &'static str {
        match self {
            Act::PlayPause => "play_pause",
            Act::PrevFrame => "prev_frame",
            Act::NextFrame => "next_frame",
            Act::Back => "back_1s",
            Act::Forward => "forward_1s",
            Act::ToStart => "to_start",
            Act::ToEnd => "to_end",
            Act::Split => "split",
            Act::Duplicate => "duplicate",
            Act::Delete => "delete",
            Act::Freeze => "freeze",
            Act::Marker => "marker",
            Act::MuteClip => "mute_clip",
            Act::Link => "link_audio",
            Act::Separate => "separate_audio",
            Act::Magnet => "magnet",
            Act::Undo => "undo",
            Act::Redo => "redo",
            Act::ZoomIn => "zoom_in",
            Act::ZoomOut => "zoom_out",
            Act::ZoomFit => "zoom_fit",
            Act::Fullscreen => "fullscreen",
            Act::Import => "import",
            Act::Export => "export",
            Act::Shortcuts => "shortcuts",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Act::PlayPause => "Play / pause",
            Act::PrevFrame => "Previous frame",
            Act::NextFrame => "Next frame",
            Act::Back => "Back 1 second",
            Act::Forward => "Forward 1 second",
            Act::ToStart => "Go to start",
            Act::ToEnd => "Go to end",
            Act::Split => "Split at playhead",
            Act::Duplicate => "Duplicate clip",
            Act::Delete => "Delete clip or audio track",
            Act::Freeze => "Freeze frame at playhead",
            Act::Marker => "Add or remove a marker",
            Act::MuteClip => "Mute or unmute the clip",
            Act::Link => "Unlink or link audio and video",
            Act::Separate => "Separate or join audio tracks",
            Act::Magnet => "Magnet: snap clips together",
            Act::Undo => "Undo",
            Act::Redo => "Redo",
            Act::ZoomIn => "Zoom in timeline",
            Act::ZoomOut => "Zoom out timeline",
            Act::ZoomFit => "Fit whole timeline",
            Act::Fullscreen => "Fullscreen",
            Act::Import => "Import videos",
            Act::Export => "Export video",
            Act::Shortcuts => "Help and shortcuts",
        }
    }

    pub fn group(self) -> &'static str {
        groups()[match self {
            Act::PlayPause | Act::PrevFrame | Act::NextFrame | Act::Back | Act::Forward | Act::ToStart | Act::ToEnd => 0,
            Act::Split | Act::Duplicate | Act::Delete | Act::Freeze | Act::Marker | Act::MuteClip | Act::Link | Act::Separate | Act::Magnet | Act::Undo | Act::Redo => 1,
            Act::ZoomIn | Act::ZoomOut | Act::ZoomFit | Act::Fullscreen => 2,
            Act::Import | Act::Export | Act::Shortcuts => 3,
        }]
    }

    pub fn default_combo(self) -> Combo {
        match self {
            Act::PlayPause => k("Space", false, false),
            Act::PrevFrame => k("Left", false, false),
            Act::NextFrame => k("Right", false, false),
            Act::Back => k("Left", false, true),
            Act::Forward => k("Right", false, true),
            Act::ToStart => k("Home", false, false),
            Act::ToEnd => k("End", false, false),
            Act::Split => k("S", false, false),
            Act::Duplicate => k("D", true, false),
            Act::Delete => k("Delete", false, false),
            Act::Freeze => k("F", false, false),
            Act::Marker => k("M", false, false),
            Act::MuteClip => k("M", false, true),
            Act::Link => k("L", true, false),
            Act::Separate => k("L", true, true),
            Act::Magnet => k("N", false, false),
            Act::Undo => k("Z", true, false),
            Act::Redo => k("Y", true, false),
            Act::ZoomIn => k("Plus", true, false),
            Act::ZoomOut => k("Minus", true, false),
            Act::ZoomFit => k("0", true, false),
            Act::Fullscreen => k("F11", false, false),
            Act::Import => k("I", true, false),
            Act::Export => k("E", true, false),
            Act::Shortcuts => k("F1", false, false),
        }
    }

    /// Acciones que se repiten si se mantiene la tecla apretada.
    fn repeats(self) -> bool {
        matches!(self, Act::PrevFrame | Act::NextFrame | Act::Back | Act::Forward | Act::ZoomIn | Act::ZoomOut)
    }
}

pub fn binding(keys: &Keys, a: Act) -> Combo {
    keys.get(a.id()).cloned().unwrap_or_else(|| a.default_combo())
}

/// Texto para mostrar una combinación ("Ctrl + D", "Espacio", "Sin asignar").
pub fn label(c: &Combo) -> String {
    if c.key.is_empty() {
        return "Not set".into();
    }
    let key = match c.key.as_str() {
        "Left" => "←",
        "Right" => "→",
        "Up" => "↑",
        "Down" => "↓",
        "Space" => "Space",
        "Delete" => "Delete",
        "Backspace" => "Backspace",
        "Home" => "Home",
        "End" => "End",
        "PageUp" => "Page Up",
        "PageDown" => "Page Down",
        "Escape" => "Esc",
        "Plus" => "+",
        "Minus" => "−",
        "Equals" => "=",
        other => other,
    };
    let mut s = String::new();
    if c.ctrl {
        s += "Ctrl + ";
    }
    if c.shift {
        s += "Shift + ";
    }
    if c.alt {
        s += "Alt + ";
    }
    s + key
}

pub fn short(keys: &Keys, a: Act) -> String {
    label(&binding(keys, a))
}

fn combo_of(key: egui::Key, m: egui::Modifiers) -> Combo {
    Combo { key: key.name().to_string(), ctrl: m.ctrl || m.command, shift: m.shift, alt: m.alt }
}

/// Acciones disparadas por las teclas apretadas en este cuadro.
pub fn pressed(ctx: &egui::Context, keys: &Keys) -> Vec<Act> {
    let mut out = Vec::new();
    ctx.input(|i| {
        for e in &i.events {
            if let egui::Event::Key { key, pressed: true, repeat, modifiers, .. } = e {
                let c = combo_of(*key, *modifiers);
                if let Some(a) = ALL.iter().copied().find(|&a| binding(keys, a) == c) {
                    if !*repeat || a.repeats() {
                        out.push(a);
                    }
                }
            }
        }
    });
    out
}

/// Mientras se elige una tecla: Some(Some(c)) = elegida, Some(None) = cancelado con Esc.
pub fn capture(ctx: &egui::Context) -> Option<Option<Combo>> {
    ctx.input(|i| {
        i.events.iter().find_map(|e| match e {
            egui::Event::Key { key: egui::Key::Escape, pressed: true, .. } => Some(None),
            egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. } => Some(Some(combo_of(*key, *modifiers))),
            _ => None,
        })
    })
}

/// Estado de la lista editable.
#[derive(Default)]
pub struct Editor {
    pub capturing: Option<Act>,
    pub note: Option<String>,
}

impl Editor {
    /// Llamar antes de dibujar: aplica la tecla elegida. Devuelve true si cambiaron los atajos.
    pub fn poll(&mut self, ctx: &egui::Context, keys: &mut Keys) -> bool {
        let Some(a) = self.capturing else { return false };
        let Some(res) = capture(ctx) else { return false };
        self.capturing = None;
        let Some(c) = res else { return false };
        // Si otra acción ya usaba esa tecla, queda sin asignar.
        self.note = None;
        for other in ALL {
            if other != a && binding(keys, other) == c {
                keys.insert(other.id().into(), Combo::default());
                let (name, key) = (other.label(), label(&c));
                self.note = Some(format!("“{name}” no longer has a key because it used {key}."));
            }
        }
        if c == a.default_combo() {
            keys.remove(a.id());
        } else {
            keys.insert(a.id().into(), c);
        }
        true
    }

    pub fn reset(&mut self, keys: &mut Keys) {
        keys.clear();
        self.capturing = None;
        self.note = Some("The original shortcuts were restored.".into());
    }

    /// Lista de acciones con su tecla, en dos columnas por grupo. Tocar una empieza a esperar la
    /// tecla nueva, que aplica `poll`.
    pub fn ui(&mut self, ui: &mut egui::Ui, keys: &Keys) {
        let draw_group = |ui: &mut egui::Ui, g: &str, this: &mut Self| {
            ui.label(RichText::new(g).family(bold()).size(13.5).color(TEXT));
            for a in ALL.iter().copied().filter(|a| a.group() == g) {
                ui.horizontal(|ui| {
                    ui.set_min_height(32.0);
                    // Primero la tecla (a la derecha); el nombre usa lo que sobra y se corta si no entra.
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let capturing = this.capturing == Some(a);
                        let text = if capturing { "Press a key…".to_string() } else { short(keys, a) };
                        let kind = if capturing { Kind::Selected } else { Kind::Secondary };
                        if button_fit(ui, None, &text, kind, egui::vec2(150.0, 30.0)).on_hover_text("Click to change · Esc cancels").clicked() {
                            this.capturing = if capturing { None } else { Some(a) };
                            this.note = None;
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(a.label()).color(MUTED)).truncate());
                        });
                    });
                });
            }
            ui.add_space(8.0);
        };
        ui.columns(2, |cols| {
            let g = groups();
            draw_group(&mut cols[0], g[0], self);
            draw_group(&mut cols[0], g[2], self);
            draw_group(&mut cols[1], g[1], self);
            draw_group(&mut cols[1], g[3], self);
        });
        if let Some(n) = &self.note {
            ui.label(RichText::new(n).size(12.5).color(MUTED));
        }
    }
}
