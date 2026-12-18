//! User settings (persisted to %APPDATA%\Mackup\settings.ini) and the colour palette and
//! fonts derived from them.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, FontId};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemeMode {
    Dark,
    Light,
}

pub const DARK_LEVELS: [(&str, u8); 4] = [("Midnight", 0x0B), ("Charcoal", 0x12), ("Graphite", 0x1A), ("Slate", 0x24)];
pub const LIGHT_LEVELS: [(&str, u8); 4] = [("Paper", 0xF5), ("Mist", 0xE8), ("Silver", 0xDA), ("Ash", 0xC8)];

pub const ACCENT_PRESETS: [Color32; 7] = [
    Color32::from_rgb(0x00, 0x77, 0xB6),
    Color32::from_rgb(0x22, 0xAA, 0xDD),
    Color32::from_rgb(0xE0, 0x8A, 0x1E),
    Color32::from_rgb(0x2E, 0x9E, 0x6B),
    Color32::from_rgb(0x7A, 0x5C, 0xE0),
    Color32::from_rgb(0xD6, 0x45, 0x6E),
    Color32::from_rgb(0x6B, 0x72, 0x80),
];

/// A font the user can pick: display name, regular file and bold file in C:\Windows\Fonts.
pub struct FontChoice {
    pub name: &'static str,
    regular: &'static str,
    bold: &'static str,
}

pub const BUILT_IN: &str = "Built-in";

const FONTS: &[FontChoice] = &[
    FontChoice { name: "Segoe UI", regular: "segoeui.ttf", bold: "seguisb.ttf" },
    FontChoice { name: "Arial", regular: "arial.ttf", bold: "arialbd.ttf" },
    FontChoice { name: "Calibri", regular: "calibri.ttf", bold: "calibrib.ttf" },
    FontChoice { name: "Verdana", regular: "verdana.ttf", bold: "verdanab.ttf" },
    FontChoice { name: "Tahoma", regular: "tahoma.ttf", bold: "tahomabd.ttf" },
    FontChoice { name: "Trebuchet MS", regular: "trebuc.ttf", bold: "trebucbd.ttf" },
    FontChoice { name: "Georgia", regular: "georgia.ttf", bold: "georgiab.ttf" },
    FontChoice { name: "Consolas", regular: "consola.ttf", bold: "consolab.ttf" },
    FontChoice { name: BUILT_IN, regular: "", bold: "" },
];

fn fonts_dir() -> PathBuf {
    let win = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    win.join("Fonts")
}

/// Fonts that are actually installed on this machine.
pub fn available_fonts() -> Vec<&'static str> {
    let dir = fonts_dir();
    FONTS.iter().filter(|f| f.regular.is_empty() || dir.join(f.regular).is_file()).map(|f| f.name).collect()
}

/// The family used for headings and emphasis.
pub fn bold_family() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn bold(size: f32) -> FontId {
    FontId::new(size, bold_family())
}

pub fn apply_fonts(ctx: &egui::Context, name: &str) {
    let mut defs = FontDefinitions::default();
    let fallback = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut regular = fallback.clone();
    let mut heavy = fallback.clone();
    if let Some(f) = FONTS.iter().find(|f| f.name == name && !f.regular.is_empty()) {
        let dir = fonts_dir();
        if let Ok(bytes) = std::fs::read(dir.join(f.regular)) {
            defs.font_data.insert("user-regular".into(), Arc::new(FontData::from_owned(bytes)));
            regular.insert(0, "user-regular".into());
            let bold_bytes = std::fs::read(dir.join(f.bold)).ok();
            if let Some(b) = bold_bytes {
                defs.font_data.insert("user-bold".into(), Arc::new(FontData::from_owned(b)));
                heavy.insert(0, "user-bold".into());
            } else {
                heavy.insert(0, "user-regular".into());
            }
        }
    }
    defs.families.insert(FontFamily::Proportional, regular);
    defs.families.insert(bold_family(), heavy);
    ctx.set_fonts(defs);
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub radius: f32,
    pub gap: f32,
    pub accent: Color32,
    pub theme: ThemeMode,
    pub dark_level: usize,
    pub light_level: usize,
    pub output: Option<PathBuf>,
    pub font: String,
    pub font_size: f32,
    pub ui_scale: f32,
    pub tile: f32,
    pub detailed: bool,
    /// The left panel is shown (it can be collapsed from the main view).
    pub sidebar: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            radius: 20.0,
            gap: 16.0,
            accent: ACCENT_PRESETS[0],
            theme: ThemeMode::Dark,
            dark_level: 1,
            light_level: 1,
            output: None,
            font: "Segoe UI".into(),
            font_size: 14.0,
            ui_scale: 1.0,
            tile: 150.0,
            detailed: true,
            sidebar: true,
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Mackup").join("settings.ini"))
}

fn hex(c: Color32) -> String {
    format!("#{:02X}{:02X}{:02X}", c.r(), c.g(), c.b())
}

fn parse_hex(s: &str) -> Option<Color32> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some(Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Settings::default();
        let Some(text) = settings_path().and_then(|p| std::fs::read_to_string(p).ok()) else { return s };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            let f = || v.parse::<f32>().ok();
            match k.trim() {
                "radius" => s.radius = f().unwrap_or(s.radius).clamp(0.0, 28.0),
                "gap" => s.gap = f().unwrap_or(s.gap).clamp(0.0, 32.0),
                "accent" => s.accent = parse_hex(v).unwrap_or(s.accent),
                "theme" => s.theme = if v == "light" { ThemeMode::Light } else { ThemeMode::Dark },
                "dark_level" => s.dark_level = v.parse().unwrap_or(s.dark_level).min(DARK_LEVELS.len() - 1),
                "light_level" => s.light_level = v.parse().unwrap_or(s.light_level).min(LIGHT_LEVELS.len() - 1),
                "output" => s.output = (!v.is_empty()).then(|| PathBuf::from(v)),
                "font" => s.font = v.to_string(),
                "font_size" => s.font_size = f().unwrap_or(s.font_size).clamp(10.0, 22.0),
                "ui_scale" => s.ui_scale = f().unwrap_or(s.ui_scale).clamp(0.75, 2.0),
                "tile" => s.tile = f().unwrap_or(s.tile).clamp(100.0, 260.0),
                "detailed" => s.detailed = v != "false",
                "sidebar" => s.sidebar = v != "false",
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) {
        let Some(p) = settings_path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text = format!(
            "radius={}\ngap={}\naccent={}\ntheme={}\ndark_level={}\nlight_level={}\noutput={}\nfont={}\nfont_size={}\nui_scale={}\ntile={}\ndetailed={}\nsidebar={}\n",
            self.radius,
            self.gap,
            hex(self.accent),
            if self.theme == ThemeMode::Light { "light" } else { "dark" },
            self.dark_level,
            self.light_level,
            self.output.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            self.font,
            self.font_size,
            self.ui_scale,
            self.tile,
            self.detailed,
            self.sidebar
        );
        let _ = std::fs::write(p, text);
    }

    // Corner radii derived from the one "border radius" setting.
    pub fn r_panel(&self) -> u8 {
        self.radius.round() as u8
    }
    pub fn r_bar(&self) -> u8 {
        (self.radius * 0.85).round() as u8
    }
    pub fn r_tile(&self) -> u8 {
        (self.radius * 0.75).round() as u8
    }
    pub fn r_thumb(&self) -> u8 {
        (self.radius * 0.55).round() as u8
    }
    pub fn r_ctrl(&self) -> u8 {
        (self.radius * 0.5).round() as u8
    }
    pub fn r_seg(&self) -> u8 {
        (self.radius * 0.42).round() as u8
    }
}

/// Every colour the UI paints, derived from the theme, its level and the accent.
#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// Window background.
    pub bg: Color32,
    /// Docked panels (sidebar, header, main, footer).
    pub panel: Color32,
    /// Buttons, inputs and other controls on a panel.
    pub control: Color32,
    /// The active segment of a segmented control.
    pub raised: Color32,
    /// Photo cards.
    pub tile: Color32,
    /// Recessed wells behind segmented controls.
    pub well: Color32,
    /// Row hover.
    pub hover: Color32,
    pub border: Color32,
    pub shadow: Color32,
    pub fg: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub accent: Color32,
    /// Accent-coloured text on the panel background.
    pub accent_text: Color32,
    /// A translucent accent for pills and selected cards.
    pub accent_soft: Color32,
    /// Cautionary text, such as the WPD fallback indicator.
    pub warn: Color32,
    pub danger: Color32,
}

fn warm(v: i32) -> Color32 {
    let c = |x: i32| x.clamp(0, 255) as u8;
    Color32::from_rgb(c(v), c(v - 1), c(v - 2))
}

fn grey(v: i32) -> Color32 {
    let v = v.clamp(0, 255) as u8;
    Color32::from_rgb(v, v, v)
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

impl Palette {
    pub fn from(s: &Settings) -> Self {
        let a = s.accent;
        let soft = Color32::from_rgba_unmultiplied(a.r(), a.g(), a.b(), 40);
        match s.theme {
            ThemeMode::Dark => {
                let v = DARK_LEVELS[s.dark_level].1 as i32;
                Palette {
                    dark: true,
                    bg: warm(v),
                    panel: warm(v + 9),
                    control: warm(v + 19),
                    raised: warm(v + 33),
                    tile: warm(v + 15),
                    well: Color32::from_white_alpha(13),
                    hover: Color32::from_white_alpha(15),
                    border: Color32::from_white_alpha(18),
                    shadow: Color32::from_black_alpha(90),
                    fg: Color32::from_rgb(0xE6, 0xE9, 0xEF),
                    muted: Color32::from_rgb(0xA8, 0xA2, 0x9A),
                    faint: Color32::from_rgb(0x6A, 0x66, 0x60),
                    accent: a,
                    accent_text: mix(a, Color32::WHITE, 0.45),
                    accent_soft: soft,
                    warn: Color32::from_rgb(0xE8, 0xA3, 0x3D),
                    danger: Color32::from_rgb(0xE0, 0x5A, 0x5A),
                }
            }
            ThemeMode::Light => {
                let v = LIGHT_LEVELS[s.light_level].1 as i32;
                let panel = (v + 12).min(255);
                Palette {
                    dark: false,
                    bg: grey(v),
                    panel: grey(panel),
                    control: grey(panel - 14),
                    raised: grey((panel + 10).min(255)),
                    tile: grey(panel - 8),
                    well: Color32::from_black_alpha(13),
                    hover: Color32::from_black_alpha(12),
                    border: Color32::from_black_alpha(16),
                    shadow: Color32::from_black_alpha(22),
                    fg: Color32::from_rgb(0x25, 0x25, 0x25),
                    muted: Color32::from_rgb(0x5E, 0x5E, 0x5E),
                    faint: Color32::from_rgb(0x9A, 0x9A, 0x9A),
                    accent: a,
                    accent_text: mix(a, Color32::BLACK, 0.2),
                    accent_soft: soft,
                    warn: Color32::from_rgb(0x9A, 0x5B, 0x00),
                    danger: Color32::from_rgb(0xB0, 0x30, 0x30),
                }
            }
        }
    }
}
