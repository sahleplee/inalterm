//! The app's actions and customizable keybindings (Windows Terminal and VS Code habits by default).
//!
//! Workspace bindings live in the "Workspace" key context (the main window's root), so a focused terminal still gets
//! every key that is not bound here. Users can override any binding in `settings.toml` (`[keybindings]`) or from
//! Settings › Shortcuts; `apply_keybindings` rebinds live without restarting.

use std::collections::HashSet;
use std::sync::Mutex;

use gpui_kit::{App, KeyBinding, Keystroke, NoAction};
use inal_ui::Settings;

gpui_kit::actions!(
    inalterm,
    [
        NewTab,
        ReopenTab,
        NewWindow,
        ClosePane,
        CloseSplit,
        SplitRight,
        SplitDown,
        SplitLeft,
        SplitUp,
        FocusLeft,
        FocusRight,
        FocusUp,
        FocusDown,
        NextTab,
        PrevTab,
        Tab1,
        Tab2,
        Tab3,
        Tab4,
        Tab5,
        Tab6,
        Tab7,
        Tab8,
        Tab9,
        MoveTabLeft,
        MoveTabRight,
        ToggleZoom,
        Equalize,
        ToggleSidebar,
        FocusFileTree,
        OpenSettings,
        OpenExtensions,
        CommandPalette,
        SelectTheme,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        InstallWslIntegration,
        Quit,
    ]
);

pub const CONTEXT: &str = "Workspace";

/// One customizable shortcut.
pub struct BindingSpec {
    /// Stable id saved in `settings.toml` under `[keybindings]`.
    pub id: &'static str,
    /// Human-readable English label (translated via `t!` in the UI).
    pub label: &'static str,
    /// Primary default keystroke (GPUI spelling, e.g. `"ctrl-shift-t"`). Empty means unbound by default.
    pub default_key: &'static str,
    /// Extra default keystrokes (layout aliases or secondary bindings) active when the user has not overridden `id`.
    pub extra_defaults: &'static [&'static str],
    /// Key context (`CONTEXT` or `inal_term::KEY_CONTEXT`).
    pub context: &'static str,
    /// Builds the GPUI `KeyBinding` for this action on `key`.
    pub bind: fn(&'static str, Option<&'static str>) -> KeyBinding,
}

macro_rules! spec {
    ($id:expr, $label:expr, $default:expr, [$($extra:expr),*], $ctx:expr, $act:ty) => {
        BindingSpec {
            id: $id,
            label: $label,
            default_key: $default,
            extra_defaults: &[$($extra),*],
            context: $ctx,
            bind: |k, ctx| KeyBinding::new(k, <$act>::default(), ctx),
        }
    };
}

/// All customizable shortcuts in display order.
pub const SPECS: &[BindingSpec] = &[
    spec!("new_tab", "New tab", "ctrl-shift-t", [], CONTEXT, NewTab),
    spec!("reopen_tab", "Reopen closed tab", "ctrl-shift-r", [], CONTEXT, ReopenTab),
    spec!("new_window", "New window", "ctrl-shift-n", [], CONTEXT, NewWindow),
    spec!("close_tab", "Close tab", "ctrl-shift-w", ["ctrl-w"], CONTEXT, ClosePane),
    spec!("close_pane", "Close pane", "", [], CONTEXT, CloseSplit),
    spec!(
        "split_right",
        "Split right",
        "alt-shift-=",
        ["alt-shift-+", "alt-+", "ctrl-shift-d"],
        CONTEXT,
        SplitRight
    ),
    spec!(
        "split_down",
        "Split down",
        "alt-shift--",
        ["alt-shift-_", "alt-_"],
        CONTEXT,
        SplitDown
    ),
    spec!("split_left", "Split left", "", [], CONTEXT, SplitLeft),
    spec!("split_up", "Split up", "", [], CONTEXT, SplitUp),
    spec!("focus_left", "Focus pane on the left", "alt-left", [], CONTEXT, FocusLeft),
    spec!("focus_right", "Focus pane on the right", "alt-right", [], CONTEXT, FocusRight),
    spec!("focus_up", "Focus pane above", "alt-up", [], CONTEXT, FocusUp),
    spec!("focus_down", "Focus pane below", "alt-down", [], CONTEXT, FocusDown),
    spec!("next_tab", "Next tab", "ctrl-tab", ["ctrl-pagedown"], CONTEXT, NextTab),
    spec!("prev_tab", "Previous tab", "ctrl-shift-tab", ["ctrl-pageup"], CONTEXT, PrevTab),
    spec!("tab_1", "Go to tab 1", "ctrl-1", [], CONTEXT, Tab1),
    spec!("tab_2", "Go to tab 2", "ctrl-2", [], CONTEXT, Tab2),
    spec!("tab_3", "Go to tab 3", "ctrl-3", [], CONTEXT, Tab3),
    spec!("tab_4", "Go to tab 4", "ctrl-4", [], CONTEXT, Tab4),
    spec!("tab_5", "Go to tab 5", "ctrl-5", [], CONTEXT, Tab5),
    spec!("tab_6", "Go to tab 6", "ctrl-6", [], CONTEXT, Tab6),
    spec!("tab_7", "Go to tab 7", "ctrl-7", [], CONTEXT, Tab7),
    spec!("tab_8", "Go to tab 8", "ctrl-8", [], CONTEXT, Tab8),
    spec!("tab_9", "Go to tab 9", "ctrl-9", [], CONTEXT, Tab9),
    spec!("move_tab_left", "Move tab left", "ctrl-shift-pageup", [], CONTEXT, MoveTabLeft),
    spec!("move_tab_right", "Move tab right", "ctrl-shift-pagedown", [], CONTEXT, MoveTabRight),
    spec!("toggle_zoom", "Maximize pane", "ctrl-shift-enter", [], CONTEXT, ToggleZoom),
    spec!("equalize", "Even out panes", "", [], CONTEXT, Equalize),
    spec!("toggle_sidebar", "Toggle file tree", "ctrl-shift-b", ["ctrl-b"], CONTEXT, ToggleSidebar),
    spec!("focus_file_tree", "Focus file tree", "ctrl-shift-e", [], CONTEXT, FocusFileTree),
    spec!("command_palette", "Command palette", "ctrl-shift-p", ["f1"], CONTEXT, CommandPalette),
    spec!("select_theme", "Select theme…", "", [], CONTEXT, SelectTheme),
    spec!("open_settings", "Settings", "ctrl-,", [], CONTEXT, OpenSettings),
    spec!("open_extensions", "Extensions", "ctrl-shift-x", [], CONTEXT, OpenExtensions),
    spec!("zoom_in", "Bigger font", "ctrl-=", ["ctrl-+", "ctrl-shift-="], CONTEXT, ZoomIn),
    spec!("zoom_out", "Smaller font", "ctrl--", [], CONTEXT, ZoomOut),
    spec!("zoom_reset", "Reset font size", "ctrl-0", [], CONTEXT, ZoomReset),
    spec!("find", "Find in terminal", "ctrl-shift-f", [], inal_term::KEY_CONTEXT, inal_term::actions::Find),
    spec!("copy", "Copy", "ctrl-shift-c", [], inal_term::KEY_CONTEXT, inal_term::actions::Copy),
    spec!("paste", "Paste", "ctrl-shift-v", [], inal_term::KEY_CONTEXT, inal_term::actions::Paste),
    spec!("clear", "Clear terminal", "", [], inal_term::KEY_CONTEXT, inal_term::actions::Clear),
    spec!("select_all", "Select all", "", [], inal_term::KEY_CONTEXT, inal_term::actions::SelectAll),
    spec!("prev_prompt", "Previous command", "ctrl-shift-up", [], inal_term::KEY_CONTEXT, inal_term::actions::PrevPrompt),
    spec!("next_prompt", "Next command", "ctrl-shift-down", [], inal_term::KEY_CONTEXT, inal_term::actions::NextPrompt),
    spec!("copy_last_output", "Copy last command output", "", [], inal_term::KEY_CONTEXT, inal_term::actions::CopyLastOutput),
    spec!("export_output", "Export terminal output", "", [], inal_term::KEY_CONTEXT, inal_term::actions::ExportOutput),
    spec!("restart", "Restart shell", "", [], inal_term::KEY_CONTEXT, inal_term::actions::Restart),
];

/// Keys previously bound by us, so we can unbind them (via `NoAction`) before rebinding.
static ACTIVE_KEYS: Mutex<Vec<(&'static str, &'static str)>> = Mutex::new(Vec::new());

/// Interns a keystroke string as `'static` (deduplicated) for GPUI's `KeyBinding::new`.
fn intern_key(s: &str) -> &'static str {
    static POOL: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let mut guard = POOL.lock().unwrap();
    let set = guard.get_or_insert_with(HashSet::new);
    if let Some(&existing) = set.get(s) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.to_string().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// Keys that belong to the program running inside a terminal unless the user explicitly binds them there.
const TERMINAL_PASSTHROUGH: &[&str] = &["ctrl-w", "tab", "shift-tab", "ctrl-c", "ctrl-b", "f1"];

/// The primary keystroke currently active for `id` (`None` if unbound).
pub fn effective_key(id: &str, settings: &Settings) -> Option<String> {
    if let Some(custom) = settings.keybindings.get(id) {
        let trimmed = custom.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    SPECS
        .iter()
        .find(|s| s.id == id)
        .filter(|s| !s.default_key.is_empty())
        .map(|s| s.default_key.to_string())
}

/// Effective keystroke read from the global `Settings`.
pub fn hint_for(id: &str, cx: &App) -> Option<String> {
    effective_key(id, Settings::get(cx))
}

/// Whether `id` has a custom override in `settings`.
pub fn is_customized(id: &str, settings: &Settings) -> bool {
    settings.keybindings.contains_key(id)
}

/// Finds another action whose effective primary key matches `key` (in the same or overlapping context).
pub fn find_conflict(id: &str, key: &str, settings: &Settings) -> Option<&'static BindingSpec> {
    if key.is_empty() {
        return None;
    }
    SPECS.iter().find(|s| {
        s.id != id
            && effective_key(s.id, settings).as_deref().is_some_and(|k| k.eq_ignore_ascii_case(key))
    })
}

/// Binds (or rebinds) all workspace and terminal shortcuts from the current `Settings`.
pub fn apply_keybindings(cx: &mut App) {
    let settings = Settings::get(cx).clone();
    let mut prev = ACTIVE_KEYS.lock().unwrap();

    // 1. Clear our previously bound keys so removed/changed shortcuts stop firing.
    if !prev.is_empty() {
        let clear: Vec<KeyBinding> = prev
            .drain(..)
            .map(|(k, ctx)| KeyBinding::new(k, NoAction, Some(ctx)))
            .collect();
        cx.bind_keys(clear);
    }

    // 2. Bind all active shortcuts from SPECS + user overrides.
    let mut bindings = Vec::new();
    let mut custom_terminal_keys: Vec<String> = Vec::new();
    for spec in SPECS {
        let keys: Vec<&'static str> = match settings.keybindings.get(spec.id) {
            Some(custom) => {
                let k = custom.trim();
                if k.is_empty() {
                    Vec::new()
                } else {
                    vec![intern_key(k)]
                }
            }
            None => {
                let mut v = Vec::new();
                if !spec.default_key.is_empty() {
                    v.push(spec.default_key);
                }
                for &extra in spec.extra_defaults {
                    v.push(extra);
                }
                v
            }
        };
        for k in keys {
            if spec.context == inal_term::KEY_CONTEXT {
                custom_terminal_keys.push(k.to_ascii_lowercase());
            }
            bindings.push((spec.bind)(k, Some(spec.context)));
            prev.push((k, spec.context));
        }
    }

    // 3. Re-apply terminal passthrough keys (unless the user explicitly bound one in Terminal context).
    let t = Some(inal_term::KEY_CONTEXT);
    for &k in TERMINAL_PASSTHROUGH {
        if !custom_terminal_keys.iter().any(|ck| ck == k) {
            bindings.push(KeyBinding::new(k, NoAction, t));
        }
    }

    cx.bind_keys(bindings);
}

/// Initial bind called at startup (alias for `apply_keybindings`).
pub fn bind_keys(cx: &mut App) {
    apply_keybindings(cx);
}

/// Turns a GPUI `Keystroke` pressed in the shortcut recorder into a GPUI keybinding string (e.g. `"ctrl-shift-k"`).
/// Returns `None` for bare modifier keys so the user can hold Ctrl/Shift/Alt before pressing the actual key.
pub fn format_keystroke(ks: &Keystroke) -> Option<String> {
    let key = ks.key.as_str();
    if key.is_empty()
        || matches!(
            key,
            "control" | "ctrl" | "shift" | "alt" | "platform" | "meta" | "super" | "command" | "win" | "capslock"
        )
    {
        return None;
    }
    let m = ks.modifiers;
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if m.control {
        parts.push("ctrl");
    }
    if m.alt {
        parts.push("alt");
    }
    if m.shift {
        parts.push("shift");
    }
    if m.platform {
        parts.push("cmd");
    }
    parts.push(key);
    Some(parts.join("-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_key_uses_default_override_or_unbind() {
        let mut s = Settings::default();
        assert_eq!(effective_key("new_tab", &s).as_deref(), Some("ctrl-shift-t"));
        s.keybindings.insert("new_tab".into(), "ctrl-t".into());
        assert_eq!(effective_key("new_tab", &s).as_deref(), Some("ctrl-t"));
        s.keybindings.insert("new_tab".into(), String::new());
        assert_eq!(effective_key("new_tab", &s), None);
    }

    #[test]
    fn conflict_detection_finds_duplicate_keys() {
        let mut s = Settings::default();
        assert!(find_conflict("new_tab", "ctrl-shift-t", &s).is_none());
        assert_eq!(find_conflict("new_tab", "ctrl-shift-n", &s).map(|b| b.id), Some("new_window"));
        s.keybindings.insert("new_window".into(), "ctrl-alt-n".into());
        assert!(find_conflict("new_tab", "ctrl-shift-n", &s).is_none());
    }
}
