//! inalterm's own settings (`%APPDATA%\inalterm\settings.toml`). A `Settings` global holds them; the look watcher
//! reloads the file when it changes on disk, and `Settings::update` saves what the settings page changes.
//!
//! The look keys ("theme", "backdrop", "animations") say "inherit" to follow rustyfiles' settings.

use std::collections::BTreeMap;

use gpui_kit::{App, Global};
use serde::{Deserialize, Serialize};

use crate::look::rf_settings::{Animations, Backdrop, ThemePref};
use crate::look::resolve::Overrides;

pub const INHERIT: &str = "inherit";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// "inherit", "system", "light", "dark" or "black".
    pub theme: String,
    /// "inherit", "glass" (HyperGlass), "mica", "micaalt", "acrylic" or "solid".
    pub backdrop: String,
    /// "inherit", "system", "on" or "off".
    pub animations: String,
    /// "inherit" (what rustyfiles passed with --lang, else Windows'), "en" or "tr".
    pub language: String,
    /// The terminal font; the fallbacks in `theme::Fonts` follow it.
    pub font_family: String,
    pub font_size: f32,
    /// Line height as a multiple of the font size.
    pub line_height: f32,
    /// The interface font; empty is the system's.
    pub ui_font_family: String,
    /// How much of the terminal's background is painted over the window material (0 shows all of the glass, 1 none).
    pub terminal_opacity: f32,
    /// Id of the shell new terminals start (`inal_term::ShellProfile::id`); empty picks the best one found.
    pub default_shell: String,
    /// "block", "bar" or "underline".
    pub cursor_style: String,
    pub cursor_blink: bool,
    pub copy_on_select: bool,
    /// Lines of history each terminal keeps.
    pub scrollback: u32,
    /// The file tree is open when a window starts (off by default: the logo or Ctrl+Shift+B opens it).
    pub show_file_tree: bool,
    /// The file tree follows the active terminal's folder.
    pub follow_cwd: bool,
    /// The file tree shows hidden and system files (dimmed).
    pub show_hidden: bool,
    /// The applied Zed theme ("" for none: rustyfiles' look).
    pub zed_theme: String,
    /// The applied Zed icon theme ("" for the built-in icons).
    pub zed_icon_theme: String,
    /// The accent as "#RRGGBB"; empty takes the theme's (or rustyfiles', or Windows').
    pub accent: String,
    /// How much colour lies over a see-through backdrop, 0..=100 (rustyfiles' "surface wash"); -1 follows rustyfiles.
    pub tint: i32,
    /// Show a context menu on right-click in the terminal (false copies selection or pastes).
    pub right_click_menu: bool,
    /// Ask for confirmation before closing a tab with a running process or active agent.
    pub confirm_close_busy: bool,
    /// Ask for confirmation before pasting multiple lines into the terminal.
    pub confirm_multiline_paste: bool,
    /// Notification sound preset: "off", "chime", "ping", "bell" or "system".
    pub notification_sound: String,
    /// Play a sound when an agent finishes a task (OSC 7501 done/error).
    pub sound_on_done: bool,
    /// Play a sound when an agent waits for input or approval (OSC 7501 blocked).
    pub sound_on_waiting: bool,
    /// Play a sound on terminal bell or notification (BEL / OSC 9 / 777 / 99).
    pub sound_on_notify: bool,
    /// Only play notification sounds when the window or tab is not active.
    pub sound_only_background: bool,
    /// Custom keybindings: action id -> GPUI keystroke (e.g. "new_tab" -> "ctrl-t"); empty string unbinds.
    pub keybindings: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: INHERIT.into(),
            backdrop: INHERIT.into(),
            animations: INHERIT.into(),
            language: INHERIT.into(),
            font_family: "Cascadia Mono".into(),
            font_size: 13.0,
            line_height: 1.3,
            ui_font_family: String::new(),
            terminal_opacity: 0.72,
            default_shell: String::new(),
            cursor_style: "bar".into(),
            cursor_blink: true,
            copy_on_select: false,
            scrollback: 10_000,
            show_file_tree: false,
            follow_cwd: true,
            show_hidden: true,
            zed_theme: String::new(),
            zed_icon_theme: String::new(),
            accent: String::new(),
            tint: -1,
            right_click_menu: true,
            confirm_close_busy: true,
            confirm_multiline_paste: true,
            notification_sound: "chime".into(),
            sound_on_done: true,
            sound_on_waiting: true,
            sound_on_notify: true,
            sound_only_background: false,
            keybindings: BTreeMap::new(),
        }
    }
}

impl Global for Settings {}

impl Settings {
    /// Reads the file. A key that can't be read keeps its default and the rest still apply; a file that isn't TOML is
    /// an error (most likely written right now).
    pub fn parse(text: &str) -> Result<Settings, String> {
        let user: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
        let mut good = toml::Table::new();
        for (k, v) in user {
            let mut trial = good.clone();
            trial.insert(k.clone(), v);
            if trial.clone().try_into::<Settings>().is_ok() {
                good = trial;
            } else {
                log::warn!("settings.toml: `{k}` has a value that can't be read; using the default");
            }
        }
        good.try_into::<Settings>().map(Settings::sanitized).map_err(|e| e.to_string())
    }

    /// Numbers inside the range that makes sense.
    pub fn sanitized(mut self) -> Settings {
        let d = Settings::default();
        let fix = |v: f32, lo: f32, hi: f32, dflt: f32| if v.is_finite() { v.clamp(lo, hi) } else { dflt };
        self.font_size = fix(self.font_size, 6.0, 72.0, d.font_size);
        self.line_height = fix(self.line_height, 0.8, 3.0, d.line_height);
        self.terminal_opacity = fix(self.terminal_opacity, 0.0, 1.0, d.terminal_opacity);
        self.scrollback = self.scrollback.min(1_000_000);
        self.tint = self.tint.clamp(-1, 100);
        if self.accent_color().is_none() {
            self.accent.clear();
        }
        if self.font_family.trim().is_empty() {
            self.font_family = d.font_family;
        }
        if !matches!(self.notification_sound.as_str(), "off" | "chime" | "ping" | "bell" | "system") {
            self.notification_sound = d.notification_sound;
        }
        self.keybindings.retain(|k, _| !k.trim().is_empty());
        self
    }

    /// The accent the user chose, as 0xRRGGBB.
    pub fn accent_color(&self) -> Option<u32> {
        let h = self.accent.trim().trim_start_matches('#');
        (h.len() == 6).then(|| u32::from_str_radix(h, 16).ok()).flatten()
    }

    /// The tint the user chose (`None` follows rustyfiles).
    pub fn own_tint(&self) -> Option<u8> {
        u8::try_from(self.tint).ok()
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    /// The file's contents, `None` when there is none.
    pub fn load() -> Option<Result<Settings, String>> {
        let path = crate::paths::settings_file();
        match std::fs::read_to_string(&path) {
            Ok(text) => Some(Settings::parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(Err(e.to_string())),
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        crate::paths::write_atomic(&crate::paths::settings_file(), self.to_toml().as_bytes())
    }

    /// The look keys as overrides of rustyfiles' settings.
    pub fn overrides(&self) -> Overrides {
        fn own(v: &str) -> Option<&str> {
            let v = v.trim();
            (!v.eq_ignore_ascii_case(INHERIT) && !v.is_empty()).then_some(v)
        }
        Overrides {
            theme: own(&self.theme).map(ThemePref::from_setting),
            backdrop: own(&self.backdrop).and_then(Backdrop::parse),
            animations: own(&self.animations).and_then(Animations::parse),
        }
    }

    pub fn get(cx: &App) -> &Settings {
        cx.global::<Settings>()
    }

    /// Changes the settings, saves them (on a background thread) and tells every observer of the global. The theme is
    /// re-resolved by `theme::init`'s observer.
    pub fn update(cx: &mut App, f: impl FnOnce(&mut Settings)) {
        let mut next = cx.global::<Settings>().clone();
        f(&mut next);
        let next = next.sanitized();
        if &next == cx.global::<Settings>() {
            return;
        }
        // Saves run on threads; a newer change makes an older, still waiting save a no-op, so the file always ends
        // with the last value even when changes come fast (a slider being dragged).
        static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let copy = next.clone();
        std::thread::spawn(move || {
            let _one_at_a_time = WRITING.lock();
            if GENERATION.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
            if let Err(e) = copy.save() {
                log::warn!("saving settings.toml: {e}");
            }
        });
        cx.set_global(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_defaults() {
        assert_eq!(Settings::parse("").unwrap(), Settings::default());
    }

    #[test]
    fn a_bad_key_keeps_its_default_only() {
        let s = Settings::parse("font_size = \"big\"\nfont_family = \"Consolas\"\nunknown = 3").unwrap();
        assert_eq!(s.font_size, Settings::default().font_size);
        assert_eq!(s.font_family, "Consolas");
    }

    #[test]
    fn numbers_are_clamped() {
        let s = Settings::parse("font_size = 500.0\nterminal_opacity = -1.0").unwrap();
        assert_eq!((s.font_size, s.terminal_opacity), (72.0, 0.0));
    }

    #[test]
    fn accent_and_tint_are_checked() {
        let s = Settings::parse("accent = \"#12AB4f\"\ntint = 400").unwrap();
        assert_eq!(s.accent_color(), Some(0x12AB4F));
        assert_eq!(s.own_tint(), Some(100));
        let s = Settings::parse("accent = \"teal\"\ntint = -9").unwrap();
        assert_eq!((s.accent.as_str(), s.own_tint()), ("", None));
    }

    #[test]
    fn round_trip() {
        let s = Settings { backdrop: "glass".into(), font_size: 15.0, ..Settings::default() };
        assert_eq!(Settings::parse(&s.to_toml()).unwrap(), s);
    }

    #[test]
    fn inherit_means_no_override() {
        assert_eq!(Settings::default().overrides(), Overrides::default());
        let s = Settings { backdrop: "glass".into(), theme: "dark".into(), animations: "off".into(), ..Default::default() };
        let o = s.overrides();
        assert_eq!(o.backdrop, Some(Backdrop::Glass));
        assert_eq!(o.theme, Some(ThemePref::Dark));
        assert_eq!(o.animations, Some(Animations::Off));
    }
}
