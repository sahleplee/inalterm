//! Reads the PTY output before the parser for what alacritty_terminal ignores:
//!
//! - working-folder reports: OSC 7 (`file://host/path`), OSC 9;9 (Windows Terminal's `9;9;"C:\path"`) and
//!   OSC 1337;CurrentDir= (iTerm2);
//! - notifications: OSC 9;<text> (not the ConEmu `9;<n>;…` commands), OSC 777;notify;<title>;<body> and kitty's
//!   OSC 99 (title and body, sent in parts or at once);
//! - OSC 7501 program status reports and its query, OSC 133;A prompt marks (they end `working` records);
//! - win32-input-mode on and off (`CSI ? 9001 h/l`, which ConPTY sends) and XTVERSION (`CSI > q`).
//!
//! The bytes go on to the parser unchanged.

use std::path::PathBuf;

use crate::status;

/// An OSC longer than this is dropped (OSC 7501's limit is 4096 for the whole sequence).
const MAX_OSC: usize = 4096;
const MAX_CSI: usize = 64;

/// Windows Terminal / ConEmu progress bar state (`OSC 9;4;<state>;<progress>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressState {
    /// `9;4;0` — clear progress.
    None,
    /// `9;4;1;<0..=100>` — normal progress.
    Normal(u8),
    /// `9;4;2;<0..=100>` — error progress.
    Error(u8),
    /// `9;4;3` — indeterminate spinner/pulse.
    Indeterminate,
    /// `9;4;4;<0..=100>` — warning / paused progress.
    Paused(u8),
}

/// Shell integration semantic prompt marks (`OSC 133;A/B/C/D`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellMark {
    /// `OSC 133;A` — prompt starts.
    PromptStart,
    /// `OSC 133;B` — prompt ends (user command input starts).
    PromptEnd,
    /// `OSC 133;C` — command execution / output starts.
    CommandStart,
    /// `OSC 133;D[;<exit_code>]` — command finished with optional exit code.
    CommandEnd(Option<i32>),
}

/// Something found in the output.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    Cwd(PathBuf),
    /// A Unix path reported by OSC 7 / 1337 that does not map to a Windows drive (e.g. `/home/kali/ctf` in WSL).
    LinuxCwd(String),
    Notify { title: String, body: String },
    /// OSC 9;4 progress report.
    Progress(ProgressState),
    Status(status::Report),
    StatusQuery,
    /// OSC 133;A/B/C/D shell integration mark.
    Shell(ShellMark),
    /// CSI 2 J or CSI 3 J (clear screen / scrollback).
    ClearScreen,
    Win32Input(bool),
    XtVersion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Csi,
    Osc,
    /// ESC seen inside an OSC: a `\` ends it.
    OscEsc,
}

/// A byte-at-a-time scanner; it keeps its state between chunks, so a sequence split across two reads is still found.
#[derive(Debug)]
pub struct OscScanner {
    state: State,
    buf: Vec<u8>,
    overflow: bool,
    /// An OSC 99 notification sent in parts, waiting for its last one.
    kitty: Option<Kitty99>,
}

impl Default for OscScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl OscScanner {
    pub fn new() -> Self {
        Self { state: State::Ground, buf: Vec::new(), overflow: false, kitty: None }
    }

    /// Scans a chunk and calls `found` with what it finds.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn feed(&mut self, bytes: &[u8], mut found: impl FnMut(Found)) {
        self.feed_with_offset(bytes, |f, _| found(f));
    }

    /// Scans a chunk and calls `found(item, end_byte_offset)` where `end_byte_offset` is the index right after
    /// the sequence's terminator in `bytes`.
    pub fn feed_with_offset(&mut self, bytes: &[u8], mut found: impl FnMut(Found, usize)) {
        let mut i = 0;
        while i < bytes.len() {
            if self.state == State::Ground {
                // most output is text: jump to the next escape
                match bytes[i..].iter().position(|&b| b == 0x1b) {
                    Some(at) => {
                        i += at + 1;
                        self.state = State::Esc;
                    }
                    None => return,
                }
                continue;
            }
            let b = bytes[i];
            i += 1;
            match self.state {
                State::Ground => {}
                State::Esc => match b {
                    b']' => self.start(State::Osc),
                    b'[' => self.start(State::Csi),
                    0x1b => {}
                    _ => self.state = State::Ground,
                },
                State::Csi => match b {
                    0x20..=0x3f => {
                        if self.buf.len() < MAX_CSI {
                            self.buf.push(b);
                        } else {
                            self.overflow = true;
                        }
                    }
                    0x40..=0x7e => {
                        self.state = State::Ground;
                        if !self.overflow {
                            finish_csi(&self.buf, b, &mut |f| found(f, i));
                        }
                    }
                    0x1b => self.state = State::Esc,
                    // C0 controls inside a CSI are executed and the CSI goes on; CAN/SUB cancel it
                    0x18 | 0x1a => self.state = State::Ground,
                    _ => {}
                },
                State::Osc => match b {
                    0x07 => self.finish(&mut |f| found(f, i)),
                    0x1b => self.state = State::OscEsc,
                    // a control character that cannot be in an OSC: it was cut off
                    0x18 | 0x1a => self.state = State::Ground,
                    _ => self.push(b),
                },
                State::OscEsc => {
                    if b == b'\\' {
                        self.finish(&mut |f| found(f, i));
                    } else if b == b']' {
                        // ESC ] again: a new OSC starts
                        self.start(State::Osc);
                    } else if b == b'[' {
                        self.start(State::Csi);
                    } else {
                        self.state = State::Ground;
                    }
                }
            }
        }
    }

    fn start(&mut self, state: State) {
        self.state = state;
        self.buf.clear();
        self.overflow = false;
    }

    fn push(&mut self, b: u8) {
        if self.buf.len() < MAX_OSC {
            self.buf.push(b);
        } else {
            self.overflow = true;
        }
    }

    fn finish(&mut self, found: &mut impl FnMut(Found)) {
        self.state = State::Ground;
        if self.overflow {
            return;
        }
        let Ok(text) = std::str::from_utf8(&self.buf) else { return };
        if let Some(path) = parse_cwd_osc(text) {
            found(Found::Cwd(path));
        } else if let Some(linux) = parse_linux_cwd_osc(text) {
            found(Found::LinuxCwd(linux));
        } else if let Some(prog) = parse_progress(text) {
            found(Found::Progress(prog));
        } else if let Some(rest) = text.strip_prefix("99;") {
            let rest = rest.to_string();
            if let Some(n) = self.kitty_part(&rest) {
                found(n);
            }
        } else if let Some(n) = parse_notify(text) {
            found(n);
        } else if let Some(rest) = text.strip_prefix("7501;") {
            if rest.trim() == "?" {
                found(Found::StatusQuery);
            } else if let Some(r) = status::parse(rest) {
                found(Found::Status(r));
            }
        } else if let Some(mark) = parse_shell_mark(text) {
            found(Found::Shell(mark));
        }
    }
}

/// A kitty notification being put together: its id, title and body.
#[derive(Debug, Default)]
struct Kitty99 {
    id: String,
    title: String,
    body: String,
}

impl OscScanner {
    /// One OSC 99 (kitty's desktop notification): `99;<key=value:…>;<payload>`. `p=title` (the default) or `p=body`
    /// says which the payload is, `e=1` that it is base64, `d=0` that more parts of the same `i` follow. Icons, buttons
    /// and queries (`p=icon`, `p=?`…) are not shown. Returns the notification once its last part is in.
    fn kitty_part(&mut self, rest: &str) -> Option<Found> {
        let (meta, payload) = rest.split_once(';').unwrap_or((rest, ""));
        let (mut id, mut done, mut body, mut base64) = (String::new(), true, false, false);
        for kv in meta.split(':').filter(|kv| !kv.is_empty()) {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            match k {
                "i" => id = v.chars().take(64).collect(),
                "d" => done = v != "0",
                "e" => base64 = v == "1",
                "p" => match v {
                    "title" => body = false,
                    "body" => body = true,
                    _ => return None,
                },
                _ => {}
            }
        }
        let text = if base64 { crate::status::text(payload, 8192, 4096)? } else { payload.chars().filter(|c| !c.is_control()).take(4096).collect() };
        let mut n = match self.kitty.take() {
            Some(k) if k.id == id => k,
            _ => Kitty99 { id, ..Default::default() },
        };
        if body { n.body.push_str(&text) } else { n.title.push_str(&text) }
        if !done {
            self.kitty = Some(n);
            return None;
        }
        (!n.title.is_empty() || !n.body.is_empty()).then_some(Found::Notify { title: n.title, body: n.body })
    }
}

/// A CSI's parameters (and intermediates) and final byte.
fn finish_csi(params: &[u8], fin: u8, found: &mut impl FnMut(Found)) {
    match fin {
        b'h' | b'l' if params.first() == Some(&b'?') => {
            if params[1..].split(|&b| b == b';').any(|p| p == b"9001") {
                found(Found::Win32Input(fin == b'h'));
            }
        }
        b'q' if params == b">" || params == b">0" => found(Found::XtVersion),
        b'J' if params == b"2" || params == b"3" => found(Found::ClearScreen),
        _ => {}
    }
}

/// OSC 9;4;<state>[;<progress>] (Windows Terminal / ConEmu progress bar).
pub fn parse_progress(body: &str) -> Option<ProgressState> {
    let rest = body.strip_prefix("9;4;")?;
    let mut parts = rest.split(';');
    let state: u8 = parts.next()?.trim().parse().ok()?;
    let pct: u8 = parts.next().and_then(|s| s.trim().parse::<u8>().ok()).unwrap_or(0).min(100);
    match state {
        0 => Some(ProgressState::None),
        1 => Some(ProgressState::Normal(pct)),
        2 => Some(ProgressState::Error(pct)),
        3 => Some(ProgressState::Indeterminate),
        4 => Some(ProgressState::Paused(pct)),
        _ => None,
    }
}

/// OSC 133;A / B / C / D[;<exit_code>] (FinalTerm / Windows Terminal / iTerm2 shell integration).
pub fn parse_shell_mark(body: &str) -> Option<ShellMark> {
    let rest = body.strip_prefix("133;")?;
    let mut parts = rest.split(';');
    match parts.next()? {
        "A" => Some(ShellMark::PromptStart),
        "B" => Some(ShellMark::PromptEnd),
        "C" => Some(ShellMark::CommandStart),
        "D" => {
            let code = parts.next().and_then(|s| s.trim().parse::<i32>().ok());
            Some(ShellMark::CommandEnd(code))
        }
        _ => None,
    }
}

/// Extracts a raw Unix absolute path from OSC 7 or OSC 1337 when it is not a Windows drive or `/mnt/<drive>` path
/// (used to track WSL Linux directories like `/home/kali/ctf` as `\\wsl.localhost\<distro>\...`).
pub fn parse_linux_cwd_osc(body: &str) -> Option<String> {
    let raw = if let Some(rest) = body.strip_prefix("7;") {
        let rest = rest.strip_prefix("file://")?;
        let slash = rest.find('/')?;
        percent_decode(&rest[slash..])
    } else if let Some(rest) = body.strip_prefix("1337;CurrentDir=") {
        rest.trim().to_string()
    } else {
        return None;
    };
    if raw.starts_with('/') && normalize(&raw).is_none() {
        Some(raw)
    } else {
        None
    }
}

/// OSC 9;<text> (a notification unless it is one of ConEmu's numbered commands) and OSC 777;notify;<title>;<body>.
fn parse_notify(body: &str) -> Option<Found> {
    if let Some(rest) = body.strip_prefix("777;notify;") {
        let (title, text) = rest.split_once(';').unwrap_or(("", rest));
        return Some(Found::Notify { title: title.to_string(), body: text.to_string() });
    }
    let rest = body.strip_prefix("9;")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && (digits == rest.len() || rest.as_bytes()[digits] == b';') {
        return None;
    }
    Some(Found::Notify { title: String::new(), body: rest.to_string() })
}

/// The folder an OSC body (what is between `ESC ]` and the terminator) reports, if it is a folder report.
pub fn parse_cwd_osc(body: &str) -> Option<PathBuf> {
    if let Some(rest) = body.strip_prefix("7;") {
        return parse_file_url(rest);
    }
    if let Some(rest) = body.strip_prefix("9;9;") {
        let rest = rest.trim();
        let rest = rest.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(rest);
        return normalize(rest);
    }
    if let Some(rest) = body.strip_prefix("1337;CurrentDir=") {
        return normalize(rest);
    }
    None
}

/// `file://host/path` (or `file:///path`) to a path; the path is percent-decoded.
fn parse_file_url(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    // the host runs to the first slash; a Windows path written raw (`file://host/C:\x`) has its slash before the drive
    let slash = rest.find('/')?;
    let path = percent_decode(&rest[slash..]);
    normalize(&path)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// A reported path as a path of this system. On Windows: `/C:/x` and `C:/x` become `C:\x`, Git Bash's `/c/x` and
/// WSL's `/mnt/c/x` become `C:\x`; a Unix path with no drive is not a Windows folder and gives `None`.
pub fn normalize(path: &str) -> Option<PathBuf> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    #[cfg(windows)]
    {
        let bytes = path.as_bytes();
        let drive_at = |i: usize| {
            bytes.len() > i + 1
                && bytes[i].is_ascii_alphabetic()
                && bytes[i + 1] == b':'
                && (bytes.len() == i + 2 || bytes[i + 2] == b'/' || bytes[i + 2] == b'\\')
        };
        let fix = |drive: u8, rest: &str| -> PathBuf {
            let rest = rest.replace('/', "\\");
            let rest = if rest.starts_with('\\') { rest } else { format!("\\{rest}") };
            PathBuf::from(format!("{}:{}", (drive as char).to_ascii_uppercase(), rest))
        };
        if drive_at(0) {
            return Some(fix(bytes[0], &path[2..]));
        }
        if bytes[0] == b'/' && drive_at(1) {
            return Some(fix(bytes[1], &path[3..]));
        }
        // Git Bash / MSYS: /c or /c/...
        if bytes.len() >= 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && (bytes.len() == 2 || bytes[2] == b'/')
        {
            return Some(fix(bytes[1], &path[2..]));
        }
        // WSL: /mnt/c/...
        if let Some(rest) = path.strip_prefix("/mnt/") {
            let rb = rest.as_bytes();
            if !rb.is_empty() && rb[0].is_ascii_alphabetic() && (rb.len() == 1 || rb[1] == b'/') {
                return Some(fix(rb[0], &rest[1..]));
            }
        }
        // UNC
        if path.starts_with("\\\\") || path.starts_with("//") {
            return Some(PathBuf::from(path.replace('/', "\\")));
        }
        None
    }
    #[cfg(not(windows))]
    {
        path.starts_with('/').then(|| PathBuf::from(path))
    }
}

#[cfg(test)]
mod tests {
    use super::{Found, OscScanner, ProgressState, ShellMark, parse_cwd_osc, parse_linux_cwd_osc, parse_progress, parse_shell_mark};
    use std::path::PathBuf;

    fn found(chunks: &[&[u8]]) -> Vec<Found> {
        let mut s = OscScanner::new();
        let mut out = Vec::new();
        for c in chunks {
            s.feed(c, |f| out.push(f));
        }
        out
    }

    fn scan(chunks: &[&[u8]]) -> Vec<PathBuf> {
        found(chunks).into_iter().filter_map(|f| if let Found::Cwd(p) = f { Some(p) } else { None }).collect()
    }

    #[test]
    fn modes_notifications_and_status_are_found() {
        // what ConPTY sends at its start and end, split across reads
        let out = found(&[b"\x1b[c\x1b[?1004h\x1b[?90", b"01h hi \x1b[?1004;9001l"]);
        assert_eq!(out, vec![Found::Win32Input(true), Found::Win32Input(false)]);
        assert_eq!(found(&[b"\x1b[>q\x1b[>0q\x1b[>1q"]), vec![Found::XtVersion, Found::XtVersion]);
        let kitty = found(&[b"\x1b]99;;Done\x1b\\\x1b]99;i=1:d=0;Claude\x07\x1b]99;i=1:p=body;Needs you\x07\x1b]99;p=icon;x\x07"]);
        assert_eq!(
            kitty,
            vec![
                Found::Notify { title: "Done".into(), body: String::new() },
                Found::Notify { title: "Claude".into(), body: "Needs you".into() },
            ]
        );
        let out = found(&[b"\x1b]9;Build done\x07\x1b]9;4;1;50\x07\x1b]777;notify;Agent;Needs you\x1b\\"]);
        assert_eq!(
            out,
            vec![
                Found::Notify { title: String::new(), body: "Build done".into() },
                Found::Progress(ProgressState::Normal(50)),
                Found::Notify { title: "Agent".into(), body: "Needs you".into() },
            ]
        );
        let out = found(&[b"\x1b]7501;?\x1b\\\x1b]7501;state=working\x07\x1b]133;A\x07\x1b]133;D;2\x07\x1b]7501;state=bogus\x07"]);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], Found::StatusQuery);
        assert!(matches!(out[1], Found::Status(_)));
        assert_eq!(out[2], Found::Shell(ShellMark::PromptStart));
        assert_eq!(out[3], Found::Shell(ShellMark::CommandEnd(Some(2))));
        assert_eq!(parse_progress("9;4;0"), Some(ProgressState::None));
        assert_eq!(parse_progress("9;4;3"), Some(ProgressState::Indeterminate));
        assert_eq!(parse_shell_mark("133;C"), Some(ShellMark::CommandStart));
        assert_eq!(parse_linux_cwd_osc("7;file://kali/home/kali/ctf"), Some("/home/kali/ctf".into()));
    }

    #[cfg(windows)]
    #[test]
    fn finds_both_reports_in_conpty_output() {
        // what ConPTY really sends for cmd with a PROMPT that reports the folder
        let out = scan(&[b"x\x1b]0;title\x07\x1b]9;9;C:\\Windows\x1b\\\x1b]7;file://host/C:\\Windows\x1b\\C:\\Windows>"]);
        assert_eq!(out, vec![PathBuf::from("C:\\Windows"), PathBuf::from("C:\\Windows")]);
    }

    #[cfg(windows)]
    #[test]
    fn a_report_split_across_reads_is_still_found() {
        let out = scan(&[b"\x1b]9;9;\"C:\\Us", b"ers\\x\"", b"\x07"]);
        assert_eq!(out, vec![PathBuf::from("C:\\Users\\x")]);
    }

    #[cfg(windows)]
    #[test]
    fn unix_style_paths_map_to_drives() {
        assert_eq!(parse_cwd_osc("7;file://pc/c/Users/a%20b"), Some(PathBuf::from("C:\\Users\\a b")));
        assert_eq!(parse_cwd_osc("7;file:///C:/Users/x"), Some(PathBuf::from("C:\\Users\\x")));
        assert_eq!(parse_cwd_osc("7;file://pc/mnt/d/src"), Some(PathBuf::from("D:\\src")));
        assert_eq!(parse_cwd_osc("7;file://pc/home/me"), None);
        assert_eq!(parse_cwd_osc("1337;CurrentDir=C:\\x"), Some(PathBuf::from("C:\\x")));
        assert_eq!(parse_cwd_osc("9;9;C:\\"), Some(PathBuf::from("C:\\")));
    }

    #[test]
    fn other_sequences_are_ignored() {
        assert!(scan(&[b"\x1b]0;title\x07\x1b[31mred\x1b]8;;http://x\x1b\\"]).is_empty());
        assert_eq!(parse_cwd_osc("2;hello"), None);
    }

    #[test]
    fn an_endless_osc_is_dropped() {
        let mut long = b"\x1b]9;9;C:\\".to_vec();
        long.extend(std::iter::repeat_n(b'a', 10_000));
        long.push(0x07);
        assert!(scan(&[&long]).is_empty());
    }
}
