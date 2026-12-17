//! Keys to the bytes a terminal program expects. Three encodings, chosen per key:
//!
//! - the kitty keyboard protocol (`CSI … u`), when the program pushed kitty flags (`CSI > flags u`). ConPTY passes
//!   these both ways untouched, so a VT-input program (Node TUIs) gets Shift+Enter, Ctrl+Shift chords and releases;
//! - win32-input-mode (`CSI Vk;Sc;Uc;Kd;Cs;Rc _`), while ConPTY asked for it (`CSI ? 9001 h`, sent at its start): it
//!   turns each record back into a real key event, so console programs reading input records (PSReadLine) tell
//!   Shift+Enter from Enter;
//! - xterm's encoding (as Windows Terminal and alacritty send it) otherwise.
//!
//! Only keys that are not plain text are encoded: a printable key with no modifier (or with AltGr) returns `None` and
//! arrives as text through the input handler, so IME, dead keys and Turkish/CJK layouts work (ConPTY makes key events
//! of plain text itself). Kitty's "all keys as escape codes" flag is the exception: there text keys are encoded too.

use alacritty_terminal::term::TermMode;
use gpui_kit::{Keystroke, Modifiers};

/// xterm's modifier parameter: 1 + shift + 2·alt + 4·ctrl.
fn modifier_param(shift: bool, alt: bool, ctrl: bool) -> u8 {
    1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8
}

/// The bytes for a key, or `None` when the key is text (or not something a terminal sends).
pub fn encode(ks: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let m = &ks.modifiers;
    if m.platform {
        return None;
    }
    let (shift, alt, ctrl) = (m.shift, m.alt, m.control);
    let param = modifier_param(shift, alt, ctrl);
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let esc = |s: &str| -> Option<Vec<u8>> { Some(s.as_bytes().to_vec()) };

    // cursor keys and Home/End: CSI 1;m X with modifiers, SS3 X in application cursor mode
    let cursor_letter = match ks.key.as_str() {
        "up" => Some('A'),
        "down" => Some('B'),
        "right" => Some('C'),
        "left" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        _ => None,
    };
    if let Some(letter) = cursor_letter {
        return if param > 1 {
            esc(&format!("\x1b[1;{param}{letter}"))
        } else if app_cursor {
            esc(&format!("\x1bO{letter}"))
        } else {
            esc(&format!("\x1b[{letter}"))
        };
    }

    // CSI n ~ keys
    let tilde = match ks.key.as_str() {
        "insert" => Some(2),
        "delete" => Some(3),
        "pageup" => Some(5),
        "pagedown" => Some(6),
        "f5" => Some(15),
        "f6" => Some(17),
        "f7" => Some(18),
        "f8" => Some(19),
        "f9" => Some(20),
        "f10" => Some(21),
        "f11" => Some(23),
        "f12" => Some(24),
        "f13" => Some(25),
        "f14" => Some(26),
        "f15" => Some(28),
        "f16" => Some(29),
        "f17" => Some(31),
        "f18" => Some(32),
        "f19" => Some(33),
        "f20" => Some(34),
        _ => None,
    };
    if let Some(n) = tilde {
        return if param > 1 { esc(&format!("\x1b[{n};{param}~")) } else { esc(&format!("\x1b[{n}~")) };
    }

    // F1-F4: SS3 P..S, CSI 1;m P..S with modifiers
    let f14 = match ks.key.as_str() {
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(letter) = f14 {
        return if param > 1 { esc(&format!("\x1b[1;{param}{letter}")) } else { esc(&format!("\x1bO{letter}")) };
    }

    match ks.key.as_str() {
        "enter" => {
            return Some(match (alt, ctrl || shift) {
                (false, false) => b"\r".to_vec(),
                (true, false) => b"\x1b\r".to_vec(),
                // shift/ctrl-enter: a line feed, which line editors take as "new line without running"
                (false, true) => b"\n".to_vec(),
                (true, true) => b"\x1b\n".to_vec(),
            });
        }
        "tab" => {
            return match (shift, alt, ctrl) {
                (false, false, false) => esc("\t"),
                (true, false, false) => esc("\x1b[Z"),
                (false, true, false) => esc("\x1b\t"),
                (true, true, false) => esc("\x1b\x1b[Z"),
                // ctrl-tab is the app's (switching tabs)
                _ => None,
            };
        }
        "escape" => return if alt { esc("\x1b\x1b") } else { esc("\x1b") },
        "backspace" => {
            return match (alt, ctrl) {
                (false, false) => esc("\x7f"),
                (false, true) => esc("\x08"),
                (true, false) => esc("\x1b\x7f"),
                (true, true) => esc("\x1b\x08"),
            };
        }
        "space" => {
            return match (alt, ctrl) {
                (false, false) => None, // text
                (false, true) => Some(vec![0]),
                (true, false) => esc("\x1b "),
                (true, true) => Some(vec![0x1b, 0]),
            };
        }
        _ => {}
    }

    // AltGr is ctrl+alt on Windows: when the layout typed a character with it, that character is text (Turkish
    // AltGr+Q is '@', and AltGr+I is 'i'). A real ctrl+alt chord types nothing and is encoded below.
    if ctrl && alt && let Some(kc) = &ks.key_char {
        let mut typed = kc.chars();
        if let (Some(c), None) = (typed.next(), typed.next())
            && !c.is_control()
        {
            return None;
        }
    }

    let mut chars = ks.key.chars();
    let key = chars.next()?;
    if chars.next().is_some() {
        // a named key not handled above (a modifier on its own, "menu", ...)
        return None;
    }

    if ctrl {
        let byte = control_byte(key, shift)?;
        return Some(if alt { vec![0x1b, byte] } else { vec![byte] });
    }
    if alt {
        // meta: ESC then the character the key types (with shift applied)
        let typed = ks.key_char.clone().filter(|s| !s.is_empty() && !s.chars().any(char::is_control));
        let text = typed.unwrap_or_else(|| if shift { key.to_uppercase().collect() } else { key.to_string() });
        let mut out = vec![0x1b];
        out.extend_from_slice(text.as_bytes());
        return Some(out);
    }
    None
}

/// What kind of key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    Press,
    Repeat,
    Release,
}

/// The bytes for a key event in the encoding the program wants (see the module comment). `win32`: ConPTY asked for
/// win32-input-mode. A release gives bytes only in kitty mode with event reporting and in win32-input-mode.
pub fn encode_event(ks: &Keystroke, mode: TermMode, win32: bool, event: KeyEvent) -> Option<Vec<u8>> {
    if ks.modifiers.platform {
        return None;
    }
    if mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL) {
        return kitty(ks, mode, event);
    }
    if win32 {
        let legacy = encode(ks, mode);
        return win32_record(ks, legacy.as_deref(), event != KeyEvent::Release);
    }
    match event {
        KeyEvent::Release => None,
        _ => encode(ks, mode),
    }
}

/// A character key's base (unshifted) character and whether shift is part of it: GPUI reports Shift+1 as "!" with no
/// shift, the layout knows it is shift + '1'.
fn base_key(c: char) -> (char, bool) {
    #[cfg(windows)]
    if let Some((vk, shift)) = platform::vk_for_char(c)
        && shift
        && let Some(base) = platform::char_for_vk(vk)
    {
        return (base, true);
    }
    (c, false)
}

// ---- kitty ------------------------------------------------------------------------------------------------------------

/// A key in the kitty protocol: `CSI code ; mods[:event] [; text] u`, or the legacy-shaped `CSI 1 ; mods X` /
/// `CSI n ; mods ~` for the functional keys.
fn kitty(ks: &Keystroke, mode: TermMode, event: KeyEvent) -> Option<Vec<u8>> {
    let all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    let alternates = mode.contains(TermMode::REPORT_ALTERNATE_KEYS);
    let with_text = mode.contains(TermMode::REPORT_ASSOCIATED_TEXT);
    if event == KeyEvent::Release && !events {
        return None;
    }
    // without event reporting a held key's repeats are plain presses (the kitty spec): before, a held arrow went out
    // as `CSI ; 1 B` after the first `CSI B`, which Claude Code does not read, so the cursor moved only once
    let event = if event == KeyEvent::Repeat && !events { KeyEvent::Press } else { event };
    let m = &ks.modifiers;
    let (mut shift, alt, ctrl) = (m.shift, m.alt, m.control);
    let key = ks.key.as_str();
    let ev = match event {
        KeyEvent::Press => 1,
        KeyEvent::Repeat => 2,
        KeyEvent::Release => 3,
    };
    let csi = |code: &str, mods: u8, tail: char, text: Option<&str>| -> Vec<u8> {
        let mut s = format!("\x1b[{code}");
        if mods > 1 || ev > 1 || text.is_some() {
            s.push_str(&format!(";{mods}"));
            if events && ev > 1 {
                s.push_str(&format!(":{ev}"));
            }
        }
        if let Some(t) = text {
            let cps: Vec<String> = t.chars().map(|c| (c as u32).to_string()).collect();
            s.push(';');
            s.push_str(&cps.join(":"));
        }
        s.push(tail);
        s.into_bytes()
    };
    // functional keys
    let special: Option<(&str, char)> = match key {
        "up" => Some(("1", 'A')),
        "down" => Some(("1", 'B')),
        "right" => Some(("1", 'C')),
        "left" => Some(("1", 'D')),
        "home" => Some(("1", 'H')),
        "end" => Some(("1", 'F')),
        "f1" => Some(("1", 'P')),
        "f2" => Some(("1", 'Q')),
        "f4" => Some(("1", 'S')),
        "insert" => Some(("2", '~')),
        "delete" => Some(("3", '~')),
        "pageup" => Some(("5", '~')),
        "pagedown" => Some(("6", '~')),
        "f3" => Some(("13", '~')),
        "f5" => Some(("15", '~')),
        "f6" => Some(("17", '~')),
        "f7" => Some(("18", '~')),
        "f8" => Some(("19", '~')),
        "f9" => Some(("20", '~')),
        "f10" => Some(("21", '~')),
        "f11" => Some(("23", '~')),
        "f12" => Some(("24", '~')),
        _ => None,
    };
    let mods = |shift: bool| modifier_param(shift, alt, ctrl);
    if let Some((code, tail)) = special {
        let p = mods(shift);
        if p == 1 && ev == 1 {
            // unmodified presses keep their legacy form (cursor keys follow DECCKM)
            return encode(ks, mode);
        }
        let code = if tail != '~' && p == 1 && !(events && ev > 1) { "" } else { code };
        return Some(csi(code, p, tail, None));
    }
    // Enter, Tab, Backspace, Escape, Space and the character keys
    let (code, text): (u32, Option<String>) = match key {
        "enter" => (13, None),
        "tab" => (9, None),
        "backspace" => (127, None),
        "escape" => (27, None),
        "space" => (32, Some(" ".into())),
        _ => {
            let mut chars = key.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                // a named key with no kitty code here (menu, browser keys, a modifier alone)
                return None;
            }
            let (base, shifted) = base_key(c);
            shift |= shifted;
            (base.to_lowercase().next().unwrap_or(base) as u32, ks.key_char.clone())
        }
    };
    let p = mods(shift);
    let typed_text = text.filter(|t| !t.is_empty() && !t.chars().any(char::is_control));
    let altgr_text = ctrl && alt && typed_text.is_some() && code != 32;
    if !all {
        match key {
            // legacy bytes unless modified
            "enter" | "tab" | "backspace" if p == 1 => return if ev == 3 { None } else { encode(ks, mode) },
            "escape" => {}
            // text (and AltGr text) stays text, and its release is not reported
            _ if p == 1 || (p == 2 && typed_text.is_some()) || altgr_text => return None,
            _ => {}
        }
    }
    let mut code_s = code.to_string();
    if alternates && shift && let Some(t) = &typed_text {
        let mut tc = t.chars();
        if let (Some(sc), None) = (tc.next(), tc.next())
            && sc as u32 != code
        {
            code_s = format!("{code}:{}", sc as u32);
        }
    }
    let text = if all && with_text && ev != 3 && !ctrl && !(alt && !altgr_text) { typed_text.as_deref() } else { None };
    Some(csi(&code_s, p, 'u', text))
}

// ---- win32-input-mode ---------------------------------------------------------------------------------------------

const SHIFT_PRESSED: u32 = 0x10;
const LEFT_CTRL_PRESSED: u32 = 0x08;
const LEFT_ALT_PRESSED: u32 = 0x02;
const ENHANCED_KEY: u32 = 0x100;

/// The virtual-key code for a GPUI key name, and whether it is an "enhanced" key (the navigation block).
fn named_vk(key: &str) -> Option<(u16, bool)> {
    Some(match key {
        "backspace" => (0x08, false),
        "tab" => (0x09, false),
        "enter" => (0x0d, false),
        "escape" => (0x1b, false),
        "space" => (0x20, false),
        "pageup" => (0x21, true),
        "pagedown" => (0x22, true),
        "end" => (0x23, true),
        "home" => (0x24, true),
        "left" => (0x25, true),
        "up" => (0x26, true),
        "right" => (0x27, true),
        "down" => (0x28, true),
        "insert" => (0x2d, true),
        "delete" => (0x2e, true),
        "menu" => (0x5d, true),
        _ => {
            let n: u16 = key.strip_prefix('f')?.parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            (0x70 + n - 1, false)
        }
    })
}

/// A key as Windows Terminal sends it in win32-input-mode: `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`. `legacy` is what the
/// xterm encoding gives for the key (`None`: the key is text and goes as text). Ctrl/Alt chords the xterm encoding has
/// nothing for (Ctrl+.) are still sent, as real key events.
fn win32_record(ks: &Keystroke, legacy: Option<&[u8]>, down: bool) -> Option<Vec<u8>> {
    let m = &ks.modifiers;
    let (mut shift, alt, ctrl) = (m.shift, m.alt, m.control);
    let key = ks.key.as_str();
    let altgr_text = ctrl && alt && ks.key_char.as_ref().is_some_and(|t| t.chars().count() == 1 && !t.chars().any(char::is_control));
    if legacy.is_none() && (!(ctrl || alt) || altgr_text) {
        return None;
    }
    let (vk, enhanced, uc) = if let Some((vk, enhanced)) = named_vk(key) {
        let uc: u16 = match key {
            "enter" => if ctrl { 0x0a } else { 0x0d },
            "backspace" => if ctrl { 0x7f } else { 0x08 },
            "tab" => 0x09,
            "escape" => 0x1b,
            "space" => 0x20,
            _ => 0,
        };
        (vk, enhanced, uc)
    } else {
        let mut chars = key.chars();
        let c = chars.next()?;
        if chars.next().is_some() {
            return None;
        }
        let (base, shifted) = base_key(c);
        shift |= shifted;
        let vk = vk_of(base)?;
        // the character the key makes: a control byte with ctrl, the typed character otherwise
        let uc = match legacy {
            Some([b]) => *b as u16,
            Some([0x1b, b]) => *b as u16,
            _ => ks.key_char.as_ref().and_then(|t| t.encode_utf16().next()).unwrap_or(0),
        };
        (vk, false, uc)
    };
    let mut cs = 0u32;
    if shift {
        cs |= SHIFT_PRESSED;
    }
    if ctrl {
        cs |= LEFT_CTRL_PRESSED;
    }
    if alt {
        cs |= LEFT_ALT_PRESSED;
    }
    if enhanced {
        cs |= ENHANCED_KEY;
    }
    cs |= lock_state();
    let sc = scan_code(vk);
    Some(format!("\x1b[{vk};{sc};{uc};{};{cs};1_", down as u8).into_bytes())
}

fn vk_of(c: char) -> Option<u16> {
    let up = c.to_ascii_uppercase();
    if up.is_ascii_uppercase() || up.is_ascii_digit() {
        return Some(up as u16);
    }
    #[cfg(windows)]
    {
        platform::vk_for_char(c).map(|(vk, _)| vk)
    }
    #[cfg(not(windows))]
    None
}

fn scan_code(vk: u16) -> u16 {
    #[cfg(windows)]
    {
        platform::scan_code(vk)
    }
    #[cfg(not(windows))]
    {
        let _ = vk;
        0
    }
}

/// Whether the Alt key is physically pressed right now (fallback when a mouse event's modifier state lags).
pub fn alt_is_down() -> bool {
    #[cfg(all(windows, not(test)))]
    {
        platform::alt_is_down()
    }
    #[cfg(any(not(windows), test))]
    false
}

/// Caps lock, num lock and scroll lock as control-key-state flags.
fn lock_state() -> u32 {
    #[cfg(all(windows, not(test)))]
    {
        platform::lock_state()
    }
    #[cfg(any(not(windows), test))]
    0
}

#[cfg(windows)]
mod platform {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC, MapVirtualKeyW, VkKeyScanW};

    /// The virtual key that types `c` on the current layout, and whether shift is needed.
    pub fn vk_for_char(c: char) -> Option<(u16, bool)> {
        let mut buf = [0u16; 2];
        let units = c.encode_utf16(&mut buf);
        if units.len() != 1 {
            return None;
        }
        let r = unsafe { VkKeyScanW(units[0]) };
        if r == -1 {
            return None;
        }
        let vk = (r as u16) & 0xff;
        let state = ((r as u16) >> 8) & 0xff;
        Some((vk, state & 1 != 0))
    }

    /// The unshifted character of a virtual key, lower case.
    pub fn char_for_vk(vk: u16) -> Option<char> {
        let c = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_CHAR) } & 0xffff;
        char::from_u32(c).filter(|c| *c != '\0').map(|c| c.to_lowercase().next().unwrap_or(c))
    }

    pub fn scan_code(vk: u16) -> u16 {
        unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 }
    }

    #[cfg_attr(test, allow(dead_code))]
    pub fn alt_is_down() -> bool {
        unsafe { GetKeyState(0x12) < 0 } // VK_MENU
    }

    #[cfg_attr(test, allow(dead_code))]
    pub fn lock_state() -> u32 {
        let on = |vk: i32| unsafe { GetKeyState(vk) } & 1 != 0;
        let mut s = 0;
        if on(0x90) {
            s |= 0x20; // NUMLOCK_ON
        }
        if on(0x91) {
            s |= 0x40; // SCROLLLOCK_ON
        }
        if on(0x14) {
            s |= 0x80; // CAPSLOCK_ON
        }
        s
    }
}

/// The control character ctrl+`key` makes, as xterm does it.
fn control_byte(key: char, shift: bool) -> Option<u8> {
    let k = key.to_ascii_lowercase();
    Some(match k {
        'a'..='z' => k as u8 - b'a' + 1,
        '@' | '2' | ' ' => 0,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '7' | '/' => 0x1f,
        '-' if shift => 0x1f,
        '8' | '?' => 0x7f,
        _ => return None,
    })
}

/// Text pasted into the terminal: line ends as the shell expects them (CR), wrapped in bracketed-paste markers when the
/// program asked for them. Escape characters inside are removed so a paste cannot end the bracket early.
pub fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let clean: String = normalized.chars().filter(|&c| c != '\x1b' && c != '\u{9b}').collect();
        let mut out = b"\x1b[200~".to_vec();
        out.extend_from_slice(clean.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

/// Bytes that clear the current shell command line: Escape (`RevertLine`) for PowerShell and cmd, or Ctrl+X Ctrl+K
/// (`kill-buffer` for zsh multi-line buffers) followed by Ctrl+E Ctrl+U (for bash/readline/reedline).
pub fn clear_line_bytes(use_escape: bool, mode: TermMode, win32: bool) -> Vec<u8> {
    let push_key = |out: &mut Vec<u8>, key: &str, control: bool| {
        let ks = Keystroke {
            modifiers: Modifiers { control, ..Modifiers::default() },
            key: key.into(),
            key_char: None,
        };
        if let Some(bytes) = encode_event(&ks, mode, win32, KeyEvent::Press) {
            out.extend_from_slice(&bytes);
        }
        if win32 && let Some(bytes) = encode_event(&ks, mode, win32, KeyEvent::Release) {
            out.extend_from_slice(&bytes);
        }
    };
    let mut out = Vec::new();
    if use_escape {
        push_key(&mut out, "escape", false);
    } else {
        push_key(&mut out, "x", true);
        push_key(&mut out, "k", true);
        push_key(&mut out, "e", true);
        push_key(&mut out, "u", true);
    }
    out
}

/// Encodes `delta.abs()` left (`delta < 0`) or right (`delta > 0`) arrow presses to move the shell cursor.
pub fn move_cursor_bytes(delta: i32, mode: TermMode, win32: bool) -> Vec<u8> {
    let steps = delta.unsigned_abs().min(512) as usize;
    if steps == 0 {
        return Vec::new();
    }
    let ks = Keystroke {
        modifiers: Modifiers::default(),
        key: if delta < 0 { "left" } else { "right" }.into(),
        key_char: None,
    };
    let mut single = Vec::new();
    if let Some(bytes) = encode_event(&ks, mode, win32, KeyEvent::Press) {
        single.extend_from_slice(&bytes);
    }
    if win32 && let Some(bytes) = encode_event(&ks, mode, win32, KeyEvent::Release) {
        single.extend_from_slice(&bytes);
    }
    let mut out = Vec::with_capacity(single.len() * steps);
    for _ in 0..steps {
        out.extend_from_slice(&single);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{KeyEvent, clear_line_bytes, encode, encode_event, paste_bytes};
    use alacritty_terminal::term::TermMode;
    use gpui_kit::{Keystroke, Modifiers};

    fn ks(key: &str, mods: &str, key_char: Option<&str>) -> Keystroke {
        Keystroke {
            modifiers: Modifiers {
                control: mods.contains('c'),
                alt: mods.contains('a'),
                shift: mods.contains('s'),
                platform: mods.contains('p'),
                function: false,
            },
            key: key.into(),
            key_char: key_char.map(Into::into),
        }
    }

    fn enc(key: &str, mods: &str) -> Option<Vec<u8>> {
        encode(&ks(key, mods, None), TermMode::empty())
    }

    #[test]
    fn plain_text_is_left_to_the_input_handler() {
        assert_eq!(encode(&ks("a", "", Some("a")), TermMode::empty()), None);
        assert_eq!(encode(&ks("a", "s", Some("A")), TermMode::empty()), None);
        assert_eq!(enc("space", ""), None);
    }

    #[test]
    fn control_keys() {
        assert_eq!(enc("c", "c"), Some(vec![3]));
        assert_eq!(enc("a", "c"), Some(vec![1]));
        assert_eq!(enc("[", "c"), Some(vec![0x1b]));
        assert_eq!(enc("space", "c"), Some(vec![0]));
        assert_eq!(enc("backspace", ""), Some(vec![0x7f]));
        assert_eq!(enc("backspace", "c"), Some(vec![0x08]));
        assert_eq!(enc("enter", ""), Some(b"\r".to_vec()));
        assert_eq!(enc("tab", "s"), Some(b"\x1b[Z".to_vec()));
        assert_eq!(enc("tab", "c"), None);
    }

    #[test]
    fn alt_is_meta() {
        assert_eq!(encode(&ks("b", "a", Some("b")), TermMode::empty()), Some(b"\x1bb".to_vec()));
        assert_eq!(encode(&ks("b", "as", Some("B")), TermMode::empty()), Some(b"\x1bB".to_vec()));
        assert_eq!(enc("backspace", "a"), Some(b"\x1b\x7f".to_vec()));
    }

    #[test]
    fn altgr_types_its_character() {
        // AltGr+Q on a Turkish keyboard is '@'
        assert_eq!(encode(&ks("q", "ca", Some("@")), TermMode::empty()), None);
        assert_eq!(encode(&ks("i", "ca", Some("i")), TermMode::empty()), None);
        // a ctrl+alt chord that types nothing is meta + control
        assert_eq!(encode(&ks("b", "ca", None), TermMode::empty()), Some(vec![0x1b, 2]));
    }

    #[test]
    fn cursor_keys_follow_the_mode_and_modifiers() {
        assert_eq!(enc("up", ""), Some(b"\x1b[A".to_vec()));
        assert_eq!(encode(&ks("up", "", None), TermMode::APP_CURSOR), Some(b"\x1bOA".to_vec()));
        assert_eq!(enc("left", "c"), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(enc("right", "s"), Some(b"\x1b[1;2C".to_vec()));
        assert_eq!(enc("home", ""), Some(b"\x1b[H".to_vec()));
        assert_eq!(enc("end", "ca"), Some(b"\x1b[1;7F".to_vec()));
    }

    #[test]
    fn function_and_editing_keys() {
        assert_eq!(enc("f1", ""), Some(b"\x1bOP".to_vec()));
        assert_eq!(enc("f1", "s"), Some(b"\x1b[1;2P".to_vec()));
        assert_eq!(enc("f5", ""), Some(b"\x1b[15~".to_vec()));
        assert_eq!(enc("f12", "c"), Some(b"\x1b[24;5~".to_vec()));
        assert_eq!(enc("delete", ""), Some(b"\x1b[3~".to_vec()));
        assert_eq!(enc("pageup", "a"), Some(b"\x1b[5;3~".to_vec()));
    }

    #[test]
    fn the_windows_key_is_not_sent() {
        assert_eq!(enc("a", "p"), None);
    }

    #[test]
    fn paste_brackets_and_normalizes() {
        assert_eq!(paste_bytes("a\r\nb\n", TermMode::empty()), b"a\rb\r".to_vec());
        assert_eq!(paste_bytes("x\x1b[201~y", TermMode::BRACKETED_PASTE), b"\x1b[200~x[201~y\x1b[201~".to_vec());
    }

    fn kitty(key: &str, mods: &str, key_char: Option<&str>, flags: TermMode, ev: KeyEvent) -> Option<String> {
        encode_event(&ks(key, mods, key_char), flags, true, ev).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn kitty_disambiguate() {
        let f = TermMode::DISAMBIGUATE_ESC_CODES;
        let p = KeyEvent::Press;
        assert_eq!(kitty("enter", "s", None, f, p).as_deref(), Some("\x1b[13;2u"), "shift+enter is its own key");
        assert_eq!(kitty("enter", "", None, f, p).as_deref(), Some("\r"));
        assert_eq!(kitty("escape", "", None, f, p).as_deref(), Some("\x1b[27u"));
        assert_eq!(kitty("c", "c", None, f, p).as_deref(), Some("\x1b[99;5u"));
        assert_eq!(kitty("c", "cs", None, f, p).as_deref(), Some("\x1b[99;6u"), "ctrl+shift+c differs from ctrl+c");
        assert_eq!(kitty("backspace", "", None, f, p).as_deref(), Some("\x7f"));
        assert_eq!(kitty("backspace", "c", None, f, p).as_deref(), Some("\x1b[127;5u"));
        assert_eq!(kitty("a", "", Some("a"), f, p), None, "text stays text");
        assert_eq!(kitty("a", "s", Some("A"), f, p), None);
        assert_eq!(kitty("q", "ca", Some("@"), f, p), None, "AltGr text stays text");
        assert_eq!(kitty("up", "", None, f, p).as_deref(), Some("\x1b[A"));
        assert_eq!(kitty("up", "s", None, f, p).as_deref(), Some("\x1b[1;2A"));
        assert_eq!(kitty("f5", "c", None, f, p).as_deref(), Some("\x1b[15;5~"));
        assert_eq!(kitty("space", "c", None, f, p).as_deref(), Some("\x1b[32;5u"));
        assert_eq!(kitty("enter", "s", None, f, KeyEvent::Release), None, "no releases without event reporting");
    }

    #[test]
    fn kitty_events_and_all_keys() {
        let f = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_EVENT_TYPES;
        assert_eq!(kitty("enter", "s", None, f, KeyEvent::Release).as_deref(), Some("\x1b[13;2:3u"));
        assert_eq!(kitty("up", "", None, f, KeyEvent::Repeat).as_deref(), Some("\x1b[1;1:2A"));
        // without event reporting (Claude Code asks for flags 5) a repeat is the same as a press
        assert_eq!(kitty("down", "", None, TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALTERNATE_KEYS, KeyEvent::Repeat), kitty("down", "", None, TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALTERNATE_KEYS, KeyEvent::Press));
        assert_eq!(kitty("left", "c", None, TermMode::DISAMBIGUATE_ESC_CODES, KeyEvent::Repeat).as_deref(), Some("\x1b[1;5D"));
        let all = f | TermMode::REPORT_ALL_KEYS_AS_ESC | TermMode::REPORT_ASSOCIATED_TEXT;
        assert_eq!(kitty("a", "", Some("a"), all, KeyEvent::Press).as_deref(), Some("\x1b[97;1;97u"));
        assert_eq!(kitty("a", "", Some("a"), all, KeyEvent::Release).as_deref(), Some("\x1b[97;1:3u"));
        assert_eq!(kitty("enter", "", None, all, KeyEvent::Press).as_deref(), Some("\x1b[13u"));
    }

    fn win32(key: &str, mods: &str, key_char: Option<&str>, ev: KeyEvent) -> Option<String> {
        encode_event(&ks(key, mods, key_char), TermMode::empty(), true, ev).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn win32_input_records() {
        let p = KeyEvent::Press;
        // Vk ; Sc ; Uc ; Kd ; Cs ; Rc _
        assert_eq!(win32("enter", "s", None, p).as_deref(), Some("\x1b[13;28;13;1;16;1_"), "shift+enter keeps shift");
        assert_eq!(win32("enter", "s", None, KeyEvent::Release).as_deref(), Some("\x1b[13;28;13;0;16;1_"));
        assert_eq!(win32("enter", "", None, p).as_deref(), Some("\x1b[13;28;13;1;0;1_"));
        assert_eq!(win32("c", "c", None, p).as_deref(), Some("\x1b[67;46;3;1;8;1_"), "ctrl+c carries ^C");
        assert_eq!(win32("backspace", "", None, p).as_deref(), Some("\x1b[8;14;8;1;0;1_"));
        assert_eq!(win32("backspace", "c", None, p).as_deref(), Some("\x1b[8;14;127;1;8;1_"));
        assert_eq!(win32("up", "", None, p).as_deref(), Some("\x1b[38;72;0;1;256;1_"), "arrows are enhanced keys");
        assert_eq!(win32("v", "a", Some("v"), p).as_deref(), Some("\x1b[86;47;118;1;2;1_"), "alt+v goes as a key");
        // text is left to the input handler; AltGr text too
        assert_eq!(win32("a", "", Some("a"), p), None);
        assert_eq!(win32("q", "ca", Some("@"), p), None);
    }

    #[test]
    fn legacy_backspace_is_del_and_ctrl_backspace_is_bs() {
        assert_eq!(encode_event(&ks("backspace", "", None), TermMode::empty(), false, KeyEvent::Press), Some(vec![0x7f]));
        assert_eq!(encode_event(&ks("backspace", "c", None), TermMode::empty(), false, KeyEvent::Press), Some(vec![0x08]));
        assert_eq!(encode_event(&ks("backspace", "", None), TermMode::empty(), false, KeyEvent::Release), None);
    }

    #[test]
    fn clear_line_uses_escape_or_ctrl_e_u() {
        assert_eq!(clear_line_bytes(true, TermMode::empty(), false), b"\x1b".to_vec());
        assert_eq!(clear_line_bytes(false, TermMode::empty(), false), b"\x18\x0b\x05\x15".to_vec());
        let esc_win32 = String::from_utf8(clear_line_bytes(true, TermMode::empty(), true)).unwrap();
        assert_eq!(esc_win32, "\x1b[27;1;27;1;0;1_\x1b[27;1;27;0;0;1_");
        let posix_win32 = String::from_utf8(clear_line_bytes(false, TermMode::empty(), true)).unwrap();
        assert!(posix_win32.starts_with("\x1b[88;"));
        assert!(posix_win32.contains(";24;1;8;1_\x1b[88;"));
        assert!(posix_win32.contains("\x1b[75;"));
        assert!(posix_win32.contains(";11;1;8;1_\x1b[75;"));
        assert!(posix_win32.contains("\x1b[69;"));
        assert!(posix_win32.contains(";5;1;8;1_\x1b[69;"));
        assert!(posix_win32.contains("\x1b[85;"));
        assert!(posix_win32.contains(";21;1;8;1_\x1b[85;"));
    }
}
