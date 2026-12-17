//! inal-term: the terminal engine and its GPUI view.
//!
//! - [`engine`](crate::engine): alacritty_terminal's grid and parser, fed from the PTY on a background thread (ConPTY,
//!   created by `conpty` on Windows, with the environment `env` builds); events reach the view through one channel and
//!   a burst of output repaints once.
//! - `TerminalView`: keys (xterm encoding, IME through an input handler), mouse (selection, reports for TUI programs),
//!   smooth scrolling, a gliding and softly blinking cursor, find, links under ctrl.
//! - `TerminalElement`: draws the grid as merged background rectangles and shaped text runs (no element per cell),
//!   box drawing as rectangles on the pixel grid. An idle terminal asks for no frames.
//!
//! Working-folder tracking: the shell reports its folder with OSC 7 or OSC 9;9 (read off the PTY output before the
//! parser, see `osc`). inalterm sets that up where it can be done cleanly (see `shells::launch_command`): a prompt
//! wrapper for PowerShell, `PROMPT` for cmd, `PROMPT_COMMAND` for Git Bash.

mod boxdraw;
mod clip;
mod colors;
#[cfg(windows)]
mod conpty;
mod element;
mod engine;
mod env;
mod keys;
mod layout;
mod links;
mod mouse;
mod osc;
mod shells;
mod status;
mod view;
#[cfg(test)]
mod vt_tests;

use std::path::PathBuf;

pub use osc::{ProgressState, ShellMark};
pub use shells::{ShellProfile, detect_shells, install_wsl_integration, pick_shell};
pub use view::{TerminalView, format_duration};
pub use clip::paste_dir;

/// Terminal actions, for the command palette and key bindings ("Terminal" key context). The usual keys (ctrl-shift-c,
/// ctrl-v, ctrl-shift-f, shift-pageup...) work without binding these.
pub mod actions {
    gpui_kit::actions!(
        terminal,
        [
            /// Copies the selection.
            Copy,
            /// Pastes the clipboard.
            Paste,
            /// Clears the scrollback and the screen.
            Clear,
            /// Opens find (or goes to the next match).
            Find,
            SelectAll,
            ScrollToTop,
            ScrollToBottom,
            /// Jumps to the previous shell prompt (OSC 133).
            PrevPrompt,
            /// Jumps to the next shell prompt (OSC 133).
            NextPrompt,
            /// Copies the output of the last shell command (OSC 133).
            CopyLastOutput,
            /// Exports the terminal scrollback to a log file.
            ExportOutput,
            /// Starts the shell again.
            Restart,
        ]
    );
}

/// Claude Code's working mark, one frame after another: it grows from a dot to a full star and back, as Claude Code
/// draws it in a title. `frame` counts from any start.
pub fn sparkle(frame: u64) -> &'static str {
    const FRAMES: [&str; 10] = ["·", "✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳", "✢"];
    FRAMES[(frame % FRAMES.len() as u64) as usize]
}

/// How long a sparkle frame shows.
pub const SPARKLE_STEP: std::time::Duration = std::time::Duration::from_millis(120);

/// The sparkle frame for now.
pub fn sparkle_now() -> &'static str {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    sparkle((ms / SPARKLE_STEP.as_millis()) as u64)
}

/// Braille spinner frame for non-Claude agents in the window title.
pub fn spinner_now() -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    FRAMES[((ms / SPARKLE_STEP.as_millis()) as usize) % FRAMES.len()]
}

/// The key context the terminal's actions live in.
pub const KEY_CONTEXT: &str = "Terminal";

/// How a terminal starts.
#[derive(Clone, Debug, Default)]
pub struct SpawnOptions {
    /// `None`: the shell the settings name, else the best one found.
    pub shell: Option<ShellProfile>,
    /// `None`: the user's home folder.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables.
    pub env: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TerminalEvent {
    /// `title()` changed (the shell set it, or the program running in it).
    TitleChanged,
    /// The shell reported a new working folder (OSC 7 / OSC 9;9).
    CwdChanged(PathBuf),
    /// The shell ended, with its exit code when known.
    Exited(Option<i32>),
    Bell,
    /// A program asked for a desktop notification (OSC 9 / OSC 777).
    Notify { title: String, body: String },
    /// The program's status (OSC 7501) changed: see `TerminalView::activity`.
    StatusChanged,
    /// OSC 9;4 progress bar changed: see `TerminalView::progress`.
    ProgressChanged,
    /// A shell command finished (OSC 133;D) with its exit code when reported.
    CommandFinished(Option<i32>),
    /// The user ctrl-clicked a path in the output.
    OpenPath(PathBuf),
    /// Right-click in the terminal when `Settings::right_click_menu` is on (window coordinates).
    ContextMenu(gpui_kit::Point<gpui_kit::Pixels>),
    /// The user exported scrollback output to a file.
    Exported(PathBuf),
}

/// What a terminal's tab shows about the program in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Activity {
    /// OSC 7501 `working` (with its progress when it gave one).
    Working(Option<u8>),
    /// OSC 7501 `blocked`: waiting for the user.
    Waiting,
    /// OSC 7501 `done`; `fade` goes from 1 to 0 once the terminal was looked at.
    Done { fade: f32 },
    /// OSC 7501 `error`, fading as `Done` does.
    Error { fade: f32 },
    /// A bell or a notification came while the tab was not looked at (`since`: when, for a pulse).
    Attention { since: std::time::Instant },
}
