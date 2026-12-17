//! `TerminalView`: one terminal. It owns the engine, turns keys, mouse and IME text into bytes for the shell, keeps the
//! motion state (cursor glide and blink, smooth scrolling, fades), and prepares each frame for `TerminalElement`.

use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use alacritty_terminal::event::Event;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexSearch};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::{ClearMode, CursorShape, CursorStyle as TermCursorStyle, Handler};
use futures::StreamExt as _;
use futures::channel::mpsc::UnboundedReceiver;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use inal_ui::motion::{Clock, Fade, Motion, Spring, springs};
use inal_ui::{Settings, Theme, t};

use crate::element::{CursorKind, CursorPaint, Frame, FrameCache, ShapedRun, TerminalElement};
use crate::engine::{Engine, EngineEvent, GridSize, Launch};
use crate::layout::{self, GridLayout};
use crate::links::{self, Candidate};
use crate::shells::{ShellProfile, launch_command, pick_shell};
use crate::{Activity, ProgressState, ShellMark, SpawnOptions, TerminalEvent, actions, keys, mouse};

/// Space between the view's edge and the grid.
pub(crate) const PAD_X: f32 = 12.0;
pub(crate) const PAD_Y: f32 = 8.0;
/// The cursor's glide: critically damped and quick (about 70 ms to settle), so it never overshoots a cell.
const CURSOR_SPRING: Spring = Spring::critical(55.0);
/// Smooth scrolling for wheel notches and keyboard paging.
const SCROLL_SPRING: Spring = Spring::critical(30.0);
/// Blink cycle: on, fade out, off, fade in.
const BLINK_ON: f32 = 0.55;
const BLINK_FADE: f32 = 0.16;
const BLINK_OFF: f32 = 0.28;
/// After this long without typing the cursor stops blinking (no frames for an idle window).
const BLINK_IDLE: Duration = Duration::from_secs(20);
/// Time between frames while the blink fades.
const BLINK_FADE_STEP: Duration = Duration::from_millis(33);
const SCROLLBAR_LINGER: Duration = Duration::from_millis(1100);
/// A new grid size is given to the PTY once it has held this long: a window drag or the sidebar's and splits' springs
/// would otherwise reflow the scrollback and resize ConPTY every frame. The old size is drawn meanwhile.
const RESIZE_SETTLE: Duration = Duration::from_millis(140);

/// Where the grid was drawn in the last frame, to map the mouse to cells.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Geometry {
    pub bounds: Bounds<Pixels>,
    /// Top left of row 0, scroll shift included.
    pub origin: Point<Pixels>,
    pub cell: Size<Pixels>,
    pub cols: usize,
    pub rows: usize,
    pub display_offset: usize,
    pub scrollbar: Option<Bounds<Pixels>>,
}

#[derive(Clone, Debug, PartialEq)]
enum LinkTarget {
    Url(String),
    Path(PathBuf),
}

#[derive(Clone, Debug)]
struct HoverLink {
    start: GridPoint,
    end: GridPoint,
    target: LinkTarget,
}

struct Drag {
    anchor: GridPoint,
    side: Side,
    ty: SelectionType,
    /// Whether the selection exists yet (it starts on the first move, so a click only clears).
    started: bool,
}

struct FindState {
    query: String,
    case_sensitive: bool,
    use_regex: bool,
    regex_invalid: bool,
    regex: Option<RegexSearch>,
    current: Option<Match>,
    /// Total matches in scrollback + screen (capped at 1000 for speed) and 1-based index of `current`.
    total_matches: usize,
    current_index: Option<usize>,
    /// The query matched nothing.
    missing: bool,
    generation: u64,
    /// Matches in the viewport, cached for (content generation, offset, query generation).
    visible: (u64, usize, u64, Vec<Match>),
}

/// Why a clipboard paste is waiting for user confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PasteWarning {
    Multiline(usize),
    TrailingNewline,
    Dangerous(&'static str),
}

#[derive(Clone, Debug)]
struct PendingPaste {
    text: String,
    warning: PasteWarning,
}

/// A shell command block tracked via OSC 133;A/B/C/D, storing absolute line indices (`history_size + line`).
#[derive(Clone, Debug)]
struct CommandBlock {
    prompt_abs: usize,
    output_start_abs: Option<usize>,
    output_end_abs: Option<usize>,
    exit_code: Option<i32>,
    started_at: Option<Instant>,
}

pub struct TerminalView {
    pub(crate) focus_handle: FocusHandle,
    opts: SpawnOptions,
    shell: Option<ShellProfile>,
    title: SharedString,
    /// User-defined tab name (overrides automatic title when set).
    custom_title: Option<SharedString>,
    /// Automatic foreground child process name detected under the shell (e.g. "Antigravity", "ssh").
    proc_title: Option<SharedString>,
    /// Optional accent colour tag set by the user for this tab.
    tab_color: Option<Hsla>,
    cwd: Option<PathBuf>,
    font_size: Option<f32>,

    engine: Option<Engine>,
    spawn_error: Option<String>,
    pending_input: Vec<u8>,
    /// Clipboard text waiting for user confirmation before pasting (multiline, trailing Enter, or dangerous).
    pending_paste: Option<PendingPaste>,
    exited: Option<Option<i32>>,
    exit_reported: bool,
    _events: Option<Task<()>>,
    _proc_poll: Option<Task<()>>,
    _spawn_fallback: Option<Task<()>>,

    pub(crate) geometry: Option<Geometry>,
    cell_px: (u16, u16),
    cache: Option<Rc<FrameCache>>,
    /// Bumped by everything that changes what the grid shows (output, theme, size, font).
    content_gen: u64,
    /// Last `engine.shared.dirty_gen` observed on the UI thread (guarantees no missed redraws).
    last_dirty_gen: u64,
    scratch: GridLayout,

    clock: Clock,
    last_frame: f64,
    scroll: Motion,
    last_offset: usize,
    wheel_rest: f32,
    cursor_x: Motion,
    cursor_y: Motion,
    cursor_cell: Option<(i32, usize)>,
    blink_epoch: Instant,
    selection_fade: Fade,
    bell: Fade,
    scrollbar: Fade,
    scrollbar_until: Option<Instant>,
    scrollbar_hover: bool,
    scrollbar_drag: Option<f32>,
    overlay: Motion,
    find_anim: Motion,
    wake_at: Option<Instant>,
    _wake: Option<Task<()>>,
    /// A size the grid should get once it holds (see `RESIZE_SETTLE`).
    pending_resize: Option<(GridSize, Instant)>,

    drag: Option<Drag>,
    autoscroll: f32,
    mouse_button: Option<mouse::Button>,
    last_report_cell: Option<(usize, usize)>,
    last_mouse: Option<Point<Pixels>>,
    ctrl_held: bool,
    alt_held: bool,
    hover: Option<HoverLink>,
    hover_cache: Option<(String, Option<LinkTarget>)>,
    /// A relative path under the mouse that is not in the terminal's folder, to be looked for below it.
    search_below: Option<String>,

    marked_text: Option<String>,
    /// Keys whose press went to the program: only their releases are sent.
    keys_down: Vec<String>,
    /// OSC 7501 records.
    status: crate::status::Store,
    /// When a `done`/`error` status was first looked at (it fades from then).
    status_seen: Option<Instant>,
    /// A bell or notification not looked at yet.
    attention: Option<Instant>,
    /// Inferred working state for agents that don't emit OSC 7501 (set true on output, cleared after 1.8s idle).
    agent_working: bool,
    /// True while the shell is idle at its prompt (OSC 133;A seen, no command submitted yet).
    at_prompt: bool,
    /// Exact `(abs_line, col)` where user input starts after the prompt (from OSC 133;B).
    prompt_end: Option<(usize, usize)>,
    /// True after Ctrl+A selects the current command line so Backspace/Delete/typing/paste clears it.
    command_selected: bool,
    _agent_idle: Option<Task<()>>,
    /// OSC 9;4 progress bar state.
    progress: ProgressState,
    /// OSC 133 command blocks for prompt navigation and copying last command output.
    commands: Vec<CommandBlock>,
    /// Exit code reported by the last OSC 133;D mark.
    last_exit_code: Option<i32>,
    /// Elapsed wall-clock duration of the last finished shell command.
    last_command_duration: Option<Duration>,
    /// Recently copied command block `(prompt_abs, when)` to briefly show a check mark.
    copied_block: Option<(usize, Instant)>,
    find: Option<FindState>,
    find_gen: u64,

    _subs: Vec<Subscription>,
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

static TURKISH: &[(&str, &str)] = &[
    ("Process exited", "İşlem sona erdi"),
    ("Process exited with code {code}", "İşlem {code} koduyla sona erdi"),
    ("Could not start {shell}", "{shell} başlatılamadı"),
    ("Restart", "Yeniden başlat"),
    ("Close", "Kapat"),
    ("Find", "Bul"),
    ("No results", "Sonuç yok"),
    ("Previous match", "Önceki eşleşme"),
    ("Next match", "Sonraki eşleşme"),
    ("Close find", "Aramayı kapat"),
    ("Terminal", "Terminal"),
    ("Copy", "Kopyala"),
    ("Paste", "Yapıştır"),
    ("Clear", "Temizle"),
    ("Select all", "Tümünü seç"),
    ("Copy output", "Çıktıyı kopyala"),
    ("Match case", "Büyük/küçük harf duyarlı"),
    ("Use regex", "Regex kullan"),
    ("Invalid regex", "Geçersiz regex"),
    ("Paste {n} lines?", "{n} satır yapıştırılsın mı?"),
    ("Dangerous command ({pat}) — paste?", "Tehlikeli komut ({pat}) — yapıştırılsın mı?"),
    ("Command ends with Enter — paste?", "Komut Enter ile bitiyor — yapıştırılsın mı?"),
    ("Paste without Enter", "Enter'sız yapıştır"),
    ("Paste as-is", "Olduğu gibi"),
    ("Cancel", "Vazgeç"),
];

impl TerminalView {
    pub fn new(opts: SpawnOptions, window: &mut Window, cx: &mut Context<Self>) -> Self {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            inal_ui::i18n::add_turkish(TURKISH);
            crate::clip::clean_old_pastes();
        });

        let shell = opts.shell.clone().or_else(|| pick_shell(&Settings::get(cx).default_shell));
        let is_wsl = shell.as_ref().is_some_and(|s| s.id == "wsl" || s.id.starts_with("wsl:"));
        let title: SharedString = shell.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| t!("Terminal").to_string()).into();
        let cwd = opts.cwd.clone().filter(|p| p.is_dir()).or_else(|| (!is_wsl).then(home_dir).flatten());
        let focus_handle = cx.focus_handle();
        let subs = vec![
            cx.observe_global::<Theme>(|this, cx| {
                if let Some(e) = &this.engine {
                    *e.shared.theme.lock().unwrap() = Some(Theme::get(cx).terminal);
                }
                this.content_gen += 1;
                cx.notify();
            }),
            cx.observe_global::<Settings>(|this, cx| {
                this.apply_settings(cx);
                this.content_gen += 1;
                cx.notify();
            }),
            cx.on_focus(&focus_handle, window, |this, _, cx| this.focus_changed(true, cx)),
            cx.on_blur(&focus_handle, window, |this, _, cx| this.focus_changed(false, cx)),
        ];
        // a terminal not drawn yet (a tab in the background) still starts its shell
        let fallback = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(400)).await;
            let _ = this.update(cx, |this, cx| {
                if this.engine.is_none() && this.exited.is_none() && this.spawn_error.is_none() {
                    this.spawn_engine(GridSize { cols: 100, rows: 30 }, cx);
                }
            });
        });
        let now = Instant::now();
        Self {
            focus_handle,
            opts,
            shell,
            title,
            custom_title: None,
            proc_title: None,
            tab_color: None,
            cwd,
            font_size: None,
            engine: None,
            spawn_error: None,
            pending_input: Vec::new(),
            pending_paste: None,
            exited: None,
            exit_reported: false,
            _events: None,
            _proc_poll: None,
            _spawn_fallback: Some(fallback),
            geometry: None,
            cell_px: (8, 16),
            cache: None,
            content_gen: 1,
            last_dirty_gen: 0,
            scratch: GridLayout::default(),
            clock: Clock::new(),
            last_frame: 0.0,
            scroll: Motion::at(SCROLL_SPRING, 0.0),
            last_offset: 0,
            wheel_rest: 0.0,
            cursor_x: Motion::at(CURSOR_SPRING, 0.0),
            cursor_y: Motion::at(CURSOR_SPRING, 0.0),
            cursor_cell: None,
            blink_epoch: now,
            selection_fade: Fade::at(1.0, now),
            bell: Fade::at(0.0, now),
            scrollbar: Fade::at(0.0, now),
            scrollbar_until: None,
            scrollbar_hover: false,
            scrollbar_drag: None,
            overlay: Motion::at(springs::LIVELY, 0.0),
            find_anim: Motion::at(springs::LIVELY, 0.0),
            wake_at: None,
            _wake: None,
            pending_resize: None,
            drag: None,
            autoscroll: 0.0,
            mouse_button: None,
            last_report_cell: None,
            last_mouse: None,
            ctrl_held: false,
            alt_held: false,
            hover: None,
            hover_cache: None,
            search_below: None,
            marked_text: None,
            keys_down: Vec::new(),
            status: Default::default(),
            status_seen: None,
            attention: None,
            agent_working: false,
            at_prompt: false,
            prompt_end: None,
            command_selected: false,
            _agent_idle: None,
            progress: ProgressState::None,
            commands: Vec::new(),
            last_exit_code: None,
            last_command_duration: None,
            copied_block: None,
            find: None,
            find_gen: 0,
            _subs: subs,
        }
    }

    // ---- public API ------------------------------------------------------------------------------------------------

    /// What the tab shows: user custom title, else the detected foreground child process (when the shell's own title
    /// is still the generic shell name), else the shell's title.
    pub fn title(&self) -> SharedString {
        if let Some(custom) = &self.custom_title {
            return custom.clone();
        }
        if let Some(proc) = &self.proc_title {
            let shell_name = self.shell.as_ref().map(|s| s.name.as_str()).unwrap_or("");
            if self.title.is_empty() || self.title.as_ref() == shell_name {
                return proc.clone();
            }
        }
        self.title.clone()
    }

    pub fn custom_title(&self) -> Option<&str> {
        self.custom_title.as_deref()
    }

    pub fn set_custom_title(&mut self, title: Option<String>, cx: &mut Context<Self>) {
        let next = title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).map(SharedString::from);
        if self.custom_title != next {
            self.custom_title = next;
            cx.emit(TerminalEvent::TitleChanged);
            cx.notify();
        }
    }

    pub fn tab_color(&self) -> Option<Hsla> {
        self.tab_color
    }

    pub fn set_tab_color(&mut self, color: Option<Hsla>, cx: &mut Context<Self>) {
        if self.tab_color != color {
            self.tab_color = color;
            cx.emit(TerminalEvent::TitleChanged);
            cx.notify();
        }
    }

    /// Whether a program or agent appears to be actively running inside this terminal.
    pub fn is_busy(&self) -> bool {
        if self.exited.is_some() {
            return false;
        }
        self.proc_title.is_some()
            || self.mode().contains(TermMode::ALT_SCREEN)
            || self.progress != ProgressState::None
            || matches!(self.activity(), Some(Activity::Working(_) | Activity::Waiting))
    }

    /// Short human-readable label of what is running when `is_busy()` is true.
    pub fn busy_label(&self) -> SharedString {
        self.proc_title.clone().unwrap_or_else(|| self.title())
    }

    /// The shell's working folder as last reported (the start folder until it reports one).
    pub fn cwd(&self) -> Option<PathBuf> {
        self.cwd.clone()
    }

    /// The shell this terminal runs.
    pub fn shell(&self) -> Option<&ShellProfile> {
        self.shell.as_ref()
    }

    /// The grid's columns and rows as last laid out (`None` before the first paint).
    pub fn grid_size(&self) -> Option<(usize, usize)> {
        self.geometry.map(|g| (g.cols, g.rows))
    }

    /// Pastes text as the user would (bracketed paste when the program asked for it).
    pub fn paste(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.command_selected {
            self.clear_command_line(cx);
        }
        let bytes = keys::paste_bytes(text, self.mode());
        self.input(bytes, cx);
    }

    /// Writes text to the shell as if typed (no bracketing): `send_text("cd C:\\x\r")`.
    pub fn send_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input(text.as_bytes().to_vec(), cx);
    }

    /// Clears the scrollback and the screen (the shell redraws its prompt).
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else { return };
        let alt = {
            let mut term = engine.term.lock();
            term.clear_screen(ClearMode::Saved);
            term.selection = None;
            term.mode().contains(TermMode::ALT_SCREEN)
        };
        self.commands.clear();
        self.copied_block = None;
        self.prompt_end = None;
        self.command_selected = false;
        if !alt && self.exited.is_none() {
            // the shell clears its own screen, so ConPTY's copy of it stays in step
            let id = self.shell.as_ref().map(|s| s.id.as_str()).unwrap_or("");
            if id == "cmd" {
                engine.write(b"\x1bcls\r".as_slice());
            } else {
                engine.write(b"\x0c".as_slice());
            }
        }
        self.scroll = Motion::at(SCROLL_SPRING, 0.0);
        self.last_offset = 0;
        self.content_gen += 1;
        cx.notify();
    }

    /// This terminal's font size; `None` goes back to the settings' size.
    pub fn set_font_size(&mut self, size: Option<f32>, cx: &mut Context<Self>) {
        self.font_size = size.map(|s| s.clamp(6.0, 72.0));
        self.content_gen += 1;
        cx.notify();
    }

    pub fn font_size(&self, cx: &App) -> f32 {
        self.font_size.unwrap_or(Theme::get(cx).fonts.mono_size)
    }

    /// Copies the selection to the clipboard; false when nothing is selected.
    pub fn copy(&mut self, cx: &mut Context<Self>) -> bool {
        let text = self.engine.as_ref().and_then(|e| e.term.lock().selection_to_string());
        match text {
            Some(text) if !text.is_empty() => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                true
            }
            _ => false,
        }
    }

    /// Pastes the clipboard: its text; else an image as the path of a PNG made from it (encoded off the UI thread),
    /// or copied files as their paths.
    pub fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let confirm = Settings::get(cx).confirm_multiline_paste;
            if let Some(warning) = classify_paste(&text, confirm) {
                self.pending_paste = Some(PendingPaste { text, warning });
                cx.notify();
                return;
            }
            self.paste(&text, cx);
            return;
        }
        let is_wsl = self.is_wsl();
        match crate::clip::read_other() {
            Some(crate::clip::Other::Files(paths)) => self.paste(&crate::clip::quote_paths_for(&paths, is_wsl), cx),
            Some(image) => {
                let started = Instant::now();
                let task = cx.background_executor().spawn(async move { crate::clip::save_png(image) });
                cx.spawn(async move |this, cx| match task.await {
                    Ok(path) => {
                        log::info!("pasted image saved in {:?}: {}", started.elapsed(), path.display());
                        let _ = this.update(cx, |this, cx| {
                            let wsl = this.is_wsl();
                            this.paste(&crate::clip::quote_paths_for(&[path], wsl), cx);
                        });
                    }
                    Err(e) => log::warn!("could not paste the image: {e}"),
                })
                .detach();
            }
            None => {}
        }
    }

    pub fn has_selection(&self) -> bool {
        self.engine.as_ref().is_some_and(|e| e.term.lock().selection.as_ref().is_some_and(|s| !s.is_empty()))
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.command_selected = false;
        if let Some(engine) = &self.engine {
            let mut term = engine.term.lock();
            let (top, bottom) = (term.grid().topmost_line(), term.grid().bottommost_line());
            let last = term.grid().last_column();
            let mut sel = Selection::new(SelectionType::Lines, GridPoint::new(top, Column(0)), Side::Left);
            sel.update(GridPoint::new(bottom, last), Side::Right);
            term.selection = Some(sel);
        }
        self.selection_fade = fade_in(cx);
        cx.notify();
    }

    /// Selects the current shell command line (after the OSC 133;B prompt end when known, else the wrapped logical
    /// line at the cursor) so Backspace, Delete, typing or pasting clears/replaces the whole command.
    pub fn select_command_line(&mut self, cx: &mut Context<Self>) {
        let mut selected = false;
        if let Some(engine) = &self.engine {
            let mut term = engine.term.lock();
            let grid = term.grid();
            let cursor = grid.cursor.point;
            let history = grid.history_size() as i32;
            let top = grid.topmost_line().0;
            let bottom = grid.bottommost_line().0;
            let last_col = grid.last_column().0;

            let line_last_non_space = |line: i32, min_col: usize| -> Option<usize> {
                let row = &grid[Line(line)];
                for c in (min_col..=last_col).rev() {
                    let ch = row[Column(c)].c;
                    if ch != ' ' && ch != '\0' {
                        return Some(c);
                    }
                }
                None
            };

            let prompt_start = self.prompt_end.and_then(|(pe_abs, pe_col)| {
                let pe_line = pe_abs as i32 - history;
                if pe_line >= top && pe_line <= cursor.line.0 && pe_col <= last_col {
                    Some(GridPoint::new(Line(pe_line), Column(pe_col)))
                } else {
                    None
                }
            });
            let osc_prompt_line = if prompt_start.is_none() && self.at_prompt {
                self.commands.last().and_then(|c| {
                    let pl = c.prompt_abs as i32 - history;
                    (pl >= top && pl <= cursor.line.0).then_some(pl)
                })
            } else {
                None
            };

            let start = match prompt_start {
                Some(pt) => pt,
                None => match osc_prompt_line {
                    Some(pl) => GridPoint::new(Line(pl), Column(0)),
                    None => {
                        let mut start_line = cursor.line.0;
                        while start_line > top
                            && grid[Line(start_line - 1)][Column(last_col)].flags.contains(Flags::WRAPLINE)
                        {
                            start_line -= 1;
                        }
                        GridPoint::new(Line(start_line), Column(0))
                    }
                },
            };

            let allow_multiline = prompt_start.is_some() || osc_prompt_line.is_some();
            let mut end_line = cursor.line.0;
            while end_line < bottom {
                let wraps = grid[Line(end_line)][Column(last_col)].flags.contains(Flags::WRAPLINE);
                let multiline_cont = allow_multiline && line_last_non_space(end_line + 1, 0).is_some();
                if wraps || multiline_cont {
                    end_line += 1;
                } else {
                    break;
                }
            }

            let min_col = if end_line == start.line.0 { start.column.0 } else { 0 };
            let text_end = line_last_non_space(end_line, min_col);
            let cursor_end = (end_line == cursor.line.0 && cursor.column.0 > min_col).then(|| cursor.column.0 - 1);
            if let Some(end_col) = text_end.into_iter().chain(cursor_end).max() {
                let end = GridPoint::new(Line(end_line), Column(end_col.min(last_col)));
                if end >= start {
                    let mut sel = Selection::new(SelectionType::Simple, start, Side::Left);
                    sel.update(end, Side::Right);
                    term.selection = Some(sel);
                    selected = true;
                }
            }
        }
        self.command_selected = true;
        if selected {
            self.selection_fade = fade_in(cx);
        }
        self.scroll_to(0.0, cx);
        cx.notify();
    }

    /// Whether the active shell uses Windows console line-editing (`pwsh`, `powershell`, `cmd`) rather than POSIX
    /// readline/zle/reedline (`wsl`, `git-bash`, `bash`, `zsh`, `nu`).
    fn is_windows_console_shell(&self) -> bool {
        if let Some(proc_name) = self.proc_title.as_deref() {
            matches!(proc_name.to_ascii_lowercase().as_str(), "cmd" | "pwsh" | "powershell")
        } else {
            self.shell.as_ref().is_some_and(|s| matches!(s.id.as_str(), "pwsh" | "powershell" | "cmd"))
        }
    }

    /// Sends the shell's clear-current-line sequence (`Escape` for PowerShell/cmd, `Ctrl+X Ctrl+K` + `Ctrl+E Ctrl+U`
    /// for POSIX/nu).
    pub fn clear_command_line(&mut self, cx: &mut Context<Self>) {
        self.command_selected = false;
        let use_escape = self.is_windows_console_shell();
        // WSL reads VT input directly; sending compact raw control bytes avoids ConPTY win32-record overhead.
        let use_win32 = self.win32_input() && !self.is_wsl();
        let bytes = keys::clear_line_bytes(use_escape, self.mode(), use_win32);
        self.input(bytes, cx);
    }

    /// The shell ended: `Some(code)` (the code when known). The view then offers a restart.
    /// What the tab shows about the program: its OSC 7501 status, else an unseen bell or notification.
    pub fn activity(&self) -> Option<Activity> {
        use crate::status::State;
        const FADE: f32 = 1.2;
        let fade = || self.status_seen.map_or(1.0, |t| 1.0 - t.elapsed().as_secs_f32() / FADE);
        let from_status = self.status.summary().and_then(|r| match r.state {
            State::Working => Some(Activity::Working(r.progress)),
            State::Blocked => Some(Activity::Waiting),
            State::Done => (fade() > 0.0).then(|| Activity::Done { fade: fade() }),
            State::Error => (fade() > 0.0).then(|| Activity::Error { fade: fade() }),
            State::Idle => None,
        });
        let from_progress = match self.progress {
            ProgressState::None => None,
            ProgressState::Normal(p) | ProgressState::Paused(p) => Some(Activity::Working(Some(p))),
            ProgressState::Indeterminate => Some(Activity::Working(None)),
            ProgressState::Error(_) => Some(Activity::Error { fade: 1.0 }),
        };
        let from_agent_fallback = if self.exited.is_none() && self.is_agent() {
            if self.agent_working {
                Some(Activity::Working(None))
            } else {
                Some(Activity::Waiting)
            }
        } else {
            None
        };
        from_status
            .or(from_progress)
            .or(self.attention.map(|since| Activity::Attention { since }))
            .or(from_agent_fallback)
    }

    /// Whether the program currently running in this terminal is a known coding agent.
    /// Requires either an active OSC 7501 status or a live detected agent child process so the badge clears as soon as
    /// the agent exits back to the shell.
    pub fn is_agent(&self) -> bool {
        let check = |s: &str| {
            let l = s.to_ascii_lowercase();
            l.contains("claude")
                || l.contains("antigravity")
                || l.contains("codex")
                || l.contains("gemini")
                || l.contains("aider")
                || l.contains("opencode")
        };
        if self.status.summary().and_then(|r| r.app.as_deref()).is_some_and(check) {
            return true;
        }
        self.proc_title.as_deref().is_some_and(check)
    }

    /// Whether this terminal runs inside WSL.
    pub fn is_wsl(&self) -> bool {
        self.shell.as_ref().is_some_and(|s| s.id == "wsl" || s.id.starts_with("wsl:"))
    }

    /// The WSL distribution name when known (e.g. `"kali-linux"` for `"wsl:kali-linux"`).
    pub fn wsl_distro(&self) -> Option<&str> {
        self.shell.as_ref().and_then(|s| s.id.strip_prefix("wsl:")).filter(|d| !d.is_empty())
    }

    /// The latest OSC 9;4 progress bar state.
    pub fn progress(&self) -> ProgressState {
        self.progress
    }

    /// Exit code of the last finished shell command (from OSC 133;D), if any.
    pub fn last_exit_code(&self) -> Option<i32> {
        self.last_exit_code
    }

    /// Wall-clock duration of the last finished shell command, if measured.
    pub fn last_command_duration(&self) -> Option<Duration> {
        self.last_command_duration
    }

    /// Jumps to the previous (`prev == true`) or next (`prev == false`) shell prompt recorded via OSC 133;A.
    pub fn jump_prompt(&mut self, prev: bool, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else { return };
        let term = engine.term.lock();
        let history = term.grid().history_size();
        let cur_offset = term.grid().display_offset();
        drop(term);
        if self.commands.is_empty() {
            return;
        }
        // Top visible absolute line is `history - cur_offset`.
        let top_abs = history.saturating_sub(cur_offset);
        let target = if prev {
            self.commands.iter().rev().find(|c| c.prompt_abs < top_abs).map(|c| c.prompt_abs)
        } else {
            self.commands.iter().find(|c| c.prompt_abs > top_abs).map(|c| c.prompt_abs)
        };
        if let Some(abs) = target {
            let want_offset = history.saturating_sub(abs) as f32;
            self.scroll_to(want_offset, cx);
        } else if !prev {
            self.scroll_to(0.0, cx);
        }
    }

    /// Copies the output of the last completed shell command (between OSC 133;C and OSC 133;D) to the clipboard.
    pub fn copy_last_output(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(prompt_abs) = self
            .commands
            .iter()
            .rev()
            .find(|c| c.output_start_abs.is_some() && c.output_end_abs.is_some())
            .map(|c| c.prompt_abs)
        else {
            return false;
        };
        self.copy_block_output(prompt_abs, cx)
    }

    /// Copies the output of the command block identified by `prompt_abs` to the clipboard.
    pub fn copy_block_output(&mut self, prompt_abs: usize, cx: &mut Context<Self>) -> bool {
        let Some(engine) = &self.engine else { return false };
        let Some(block) = self.commands.iter().rev().find(|c| c.prompt_abs == prompt_abs).cloned() else {
            return false;
        };
        let (Some(start_abs), Some(end_abs)) = (block.output_start_abs, block.output_end_abs) else {
            return false;
        };
        let term = engine.term.lock();
        let grid = term.grid();
        let history = grid.history_size() as i32;
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        let start_line = (start_abs as i32 - history).clamp(top, bottom);
        let end_line = (end_abs as i32 - history).clamp(top, bottom);
        let text = extract_lines(grid, start_line, end_line);
        drop(term);
        let text = text.trim_end_matches('\n').to_string();
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_block = Some((prompt_abs, Instant::now()));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1400)).await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_block.is_some_and(|(p, t)| p == prompt_abs && t.elapsed() >= Duration::from_millis(1300)) {
                    this.copied_block = None;
                    cx.notify();
                }
            });
        })
        .detach();
        true
    }

    /// Exports the entire scrollback and visible screen to a timestamped `.log` file and emits `TerminalEvent::Exported`.
    pub fn export_scrollback(&mut self, cx: &mut Context<Self>) -> Option<PathBuf> {
        let engine = self.engine.as_ref()?;
        let term = engine.term.lock();
        let grid = term.grid();
        let text = extract_lines(grid, grid.topmost_line().0, grid.bottommost_line().0);
        drop(term);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = format!("inalterm-{stamp}.log");
        let dir = self
            .cwd
            .clone()
            .filter(|p| p.is_dir())
            .or_else(|| home_dir().map(|h| h.join("Desktop")).filter(|p| p.is_dir()))
            .or_else(home_dir)
            .unwrap_or_else(std::env::temp_dir);
        let path = dir.join(&name);
        let written = match std::fs::write(&path, text.as_bytes()) {
            Ok(()) => path,
            Err(_) => {
                // Fallback to Desktop or temp dir if cwd is read-only (e.g. a system folder)
                let fallback = home_dir()
                    .map(|h| h.join("Desktop"))
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(std::env::temp_dir)
                    .join(&name);
                std::fs::write(&fallback, text.as_bytes()).ok()?;
                fallback
            }
        };
        cx.emit(TerminalEvent::Exported(written.clone()));
        Some(written)
    }

    /// Whether the program reporting its status is Claude Code (its OSC 7501 `app`, else the title it set).
    pub fn is_claude(&self) -> bool {
        let app = self.status.summary().and_then(|r| r.app.as_deref()).unwrap_or("");
        app.to_ascii_lowercase().contains("claude") || self.title.to_lowercase().contains("claude")
    }

    /// Marks the terminal as wanting a look (the app calls this for a bell or notification in a tab not in view).
    pub fn set_attention(&mut self, cx: &mut Context<Self>) {
        self.attention = Some(Instant::now());
        cx.notify();
    }

    /// The tab was looked at: its mark goes, a finished status starts fading.
    pub fn mark_seen(&mut self, cx: &mut Context<Self>) {
        let finished = self.status.summary().is_some_and(|r| matches!(r.state, crate::status::State::Done | crate::status::State::Error));
        if self.attention.take().is_some() || finished && self.status_seen.is_none() {
            if finished && self.status_seen.is_none() {
                self.status_seen = Some(Instant::now());
            }
            cx.emit(TerminalEvent::StatusChanged);
            cx.notify();
        }
    }

    pub fn exited(&self) -> Option<Option<i32>> {
        self.exited
    }

    /// Starts the shell again (after it ended, or to start over).
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        let size = self.engine.as_ref().map(|e| e.size());
        self.engine = None;
        self._events = None;
        self._proc_poll = None;
        self._agent_idle = None;
        self.agent_working = false;
        self.proc_title = None;
        self.pending_paste = None;
        self.progress = ProgressState::None;
        self.commands.clear();
        self.copied_block = None;
        self.prompt_end = None;
        self.command_selected = false;
        self.last_exit_code = None;
        self.last_command_duration = None;
        self.exited = None;
        self.exit_reported = false;
        self.spawn_error = None;
        self.cursor_cell = None;
        self.scroll = Motion::at(SCROLL_SPRING, 0.0);
        self.last_offset = 0;
        self.hover = None;
        let size = size.or_else(|| self.geometry.map(|g| GridSize { cols: g.cols, rows: g.rows }));
        if let Some(size) = size {
            self.spawn_engine(size, cx);
        }
        self.overlay.set_target(0.0, self.clock.now(), inal_ui::motion::animate(cx));
        cx.notify();
    }

    /// Opens the find bar (or moves to the next match when it is open).
    pub fn toggle_find(&mut self, cx: &mut Context<Self>) {
        if self.find.is_some() {
            self.find_step(Direction::Left, cx);
            return;
        }
        let seed = self
            .engine
            .as_ref()
            .and_then(|e| e.term.lock().selection_to_string())
            .filter(|s| !s.is_empty() && !s.contains('\n') && s.len() < 200)
            .unwrap_or_default();
        self.find = Some(FindState {
            query: String::new(),
            case_sensitive: false,
            use_regex: false,
            regex_invalid: false,
            regex: None,
            current: None,
            total_matches: 0,
            current_index: None,
            missing: false,
            generation: 0,
            visible: (0, 0, 0, Vec::new()),
        });
        self.find_anim.set_target(1.0, self.clock.now(), inal_ui::motion::animate(cx));
        if !seed.is_empty() {
            self.set_find_query(seed, cx);
        }
        cx.notify();
    }

    pub fn close_find(&mut self, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            self.find_anim.set_target(0.0, self.clock.now(), inal_ui::motion::animate(cx));
            cx.notify();
        }
    }

    // ---- engine ----------------------------------------------------------------------------------------------------

    fn launch(&self, cx: &App) -> Option<Launch> {
        let shell = self.shell.as_ref()?;
        let settings = Settings::get(cx);
        let (program, args, mut env) = launch_command(shell, self.cwd.as_deref());
        env.extend(self.opts.env.iter().cloned());
        Some(Launch {
            program,
            args,
            cwd: self.cwd.clone(),
            env,
            scrollback: settings.scrollback as usize,
            cursor: settings_cursor(settings),
        })
    }

    fn spawn_engine(&mut self, size: GridSize, cx: &mut Context<Self>) {
        self._spawn_fallback = None;
        let Some(launch) = self.launch(cx) else {
            self.spawn_error = Some("no shell found".into());
            cx.notify();
            return;
        };
        match Engine::spawn(&launch, size, self.cell_px, Some(Theme::get(cx).terminal)) {
            Ok((engine, rx)) => {
                if !self.pending_input.is_empty() {
                    engine.write(std::mem::take(&mut self.pending_input));
                }
                self.engine = Some(engine);
                self.spawn_error = None;
                self._events = Some(self.listen(rx, cx));
                self._proc_poll = Some(self.poll_foreground_process(cx));
                self.last_dirty_gen = 0;
                self.content_gen += 1;
            }
            Err(e) => {
                log::error!("could not start {}: {e}", launch.program);
                self.spawn_error = Some(e.to_string());
                self.exited = Some(None);
                self.exit_reported = true;
                self.overlay.set_target(1.0, self.clock.now(), inal_ui::motion::animate(cx));
                cx.emit(TerminalEvent::Exited(None));
            }
        }
        cx.notify();
    }

    /// Takes the engine's events. A burst of output is handled in one batch and repaints once; a short pause after
    /// each batch keeps a flood of output to about one repaint a frame.
    /// Periodically checks whether a foreground child process (e.g. Antigravity, Claude, ssh) is running under the
    /// shell, updating `proc_title` so tabs automatically show the active program instead of just "PowerShell".
    fn poll_foreground_process(&self, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let next = match this.update(cx, |this, _| {
                    if this.exited.is_some() {
                        return None;
                    }
                    if this.at_prompt {
                        return Some(None);
                    }
                    Some(this.engine.as_ref().and_then(|e| e.foreground_process()))
                }) {
                    Ok(Some(v)) => v,
                    _ => break,
                };
                let next = next.map(SharedString::from);
                if this
                    .update(cx, |this, cx| {
                        if this.proc_title != next {
                            let exited_child = this.proc_title.is_some() && next.is_none();
                            this.proc_title = next;
                            if exited_child {
                                // Child process exited back to the shell: reset title & inferred agent state.
                                this.agent_working = false;
                                this._agent_idle = None;
                                this.status.expire();
                                if let Some(s) = &this.shell {
                                    this.title = s.name.clone().into();
                                }
                                cx.emit(TerminalEvent::StatusChanged);
                            }
                            cx.emit(TerminalEvent::TitleChanged);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn listen(&self, mut rx: UnboundedReceiver<EngineEvent>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let alive = this.update(cx, |this, cx| {
                    // the next output may wake us again: what it changes is read below or in the next frame
                    if let Some(e) = &this.engine {
                        e.shared.wake_pending.store(false, std::sync::atomic::Ordering::Release);
                    }
                    this.handle_event(first, cx);
                    while let Ok(e) = rx.try_recv() {
                        this.handle_event(e, cx);
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(4)).await;
            }
        })
    }

    fn handle_event(&mut self, event: EngineEvent, cx: &mut Context<Self>) {
        match event {
            EngineEvent::Cwd(path) => {
                if self.cwd.as_ref() != Some(&path) {
                    self.cwd = Some(path.clone());
                    // a relative path names another file from another folder
                    self.hover_cache = None;
                    cx.emit(TerminalEvent::CwdChanged(path));
                }
            }
            EngineEvent::LinuxCwd(linux_path) => {
                if let Some(distro) = self.wsl_distro() {
                    let rel = linux_path.trim_start_matches('/').replace('/', "\\");
                    let unc = if rel.is_empty() {
                        PathBuf::from(format!(r"\\wsl.localhost\{distro}"))
                    } else {
                        PathBuf::from(format!(r"\\wsl.localhost\{distro}\{rel}"))
                    };
                    if self.cwd.as_ref() != Some(&unc) {
                        self.cwd = Some(unc.clone());
                        self.hover_cache = None;
                        cx.emit(TerminalEvent::CwdChanged(unc));
                    }
                }
            }
            EngineEvent::Notify { title, body } => cx.emit(TerminalEvent::Notify { title, body }),
            EngineEvent::Progress(p) => {
                if self.progress != p {
                    self.progress = p;
                    cx.emit(TerminalEvent::ProgressChanged);
                    cx.notify();
                }
            }
            EngineEvent::Status(report) => {
                self.status.apply(report);
                self.status_seen = None;
                cx.emit(TerminalEvent::StatusChanged);
            }
            EngineEvent::Shell { mark, abs_line, col } => match mark {
                ShellMark::PromptStart => {
                    let had_agent = self.proc_title.is_some()
                        || self.agent_working
                        || self.status.summary().is_some()
                        || self.attention.is_some();
                    self.at_prompt = true;
                    self.prompt_end = None;
                    self.command_selected = false;
                    self.proc_title = None;
                    self.agent_working = false;
                    self._agent_idle = None;
                    self.attention = None;
                    if self.status.summary().is_some() {
                        self.status.expire();
                    }
                    if had_agent {
                        if let Some(s) = &self.shell {
                            self.title = s.name.clone().into();
                        }
                        cx.emit(TerminalEvent::TitleChanged);
                        cx.emit(TerminalEvent::StatusChanged);
                    }
                    if self.progress != ProgressState::None {
                        self.progress = ProgressState::None;
                        cx.emit(TerminalEvent::ProgressChanged);
                    }
                    self.commands.push(CommandBlock {
                        prompt_abs: abs_line,
                        output_start_abs: None,
                        output_end_abs: None,
                        exit_code: None,
                        started_at: None,
                    });
                    if self.commands.len() > 200 {
                        self.commands.remove(0);
                    }
                }
                ShellMark::PromptEnd => {
                    self.prompt_end = Some((abs_line, col));
                    if let Some(last) = self.commands.last_mut() && last.output_start_abs.is_none() {
                        last.output_start_abs = Some(abs_line.saturating_add(1));
                    }
                }
                ShellMark::CommandStart => {
                    self.at_prompt = false;
                    self.prompt_end = None;
                    self.command_selected = false;
                    if let Some(last) = self.commands.last_mut() {
                        // Ensure output never includes the prompt line itself.
                        let start = if abs_line <= last.prompt_abs { last.prompt_abs.saturating_add(1) } else { abs_line };
                        last.output_start_abs = Some(start);
                        last.started_at.get_or_insert_with(Instant::now);
                    }
                }
                ShellMark::CommandEnd(code) => {
                    self.prompt_end = None;
                    self.command_selected = false;
                    let mut finished_dur = None;
                    if let Some(last) = self.commands.last_mut() {
                        let start = last.output_start_abs.unwrap_or_else(|| last.prompt_abs.saturating_add(1));
                        // If the cursor is at column 0 of the next line, the last output line was the line above it.
                        let end_opt = if col == 0 {
                            abs_line.checked_sub(1)
                        } else {
                            Some(abs_line)
                        };
                        if let Some(end) = end_opt && end >= start {
                            last.output_start_abs = Some(start);
                            last.output_end_abs = Some(end);
                        }
                        last.exit_code = code;
                        finished_dur = last.started_at.map(|t| t.elapsed());
                    }
                    self.last_exit_code = code;
                    self.last_command_duration = finished_dur;
                    cx.emit(TerminalEvent::CommandFinished(code));
                    cx.notify();
                }
            },
            EngineEvent::ClearScreen => {
                self.commands.clear();
                self.copied_block = None;
                self.prompt_end = None;
                self.command_selected = false;
                cx.notify();
            }
            EngineEvent::Term(event) => match event {
                Event::Wakeup => {
                    self.content_gen += 1;
                    if self.is_agent() && self.status.summary().is_none() {
                        if !self.agent_working {
                            self.agent_working = true;
                            cx.emit(TerminalEvent::StatusChanged);
                        }
                        self._agent_idle = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(Duration::from_millis(1800)).await;
                            let _ = this.update(cx, |this, cx| {
                                if this.agent_working {
                                    this.agent_working = false;
                                    cx.emit(TerminalEvent::StatusChanged);
                                    cx.notify();
                                }
                            });
                        }));
                    }
                }
                Event::MouseCursorDirty | Event::CursorBlinkingChange => self.content_gen += 1,
                Event::Title(title) => {
                    let title = self.pretty_title(&title);
                    if title != self.title {
                        self.title = title;
                        cx.emit(TerminalEvent::TitleChanged);
                    }
                }
                Event::ResetTitle => {
                    let name: SharedString = self.shell.as_ref().map(|s| s.name.clone()).unwrap_or_default().into();
                    if name != self.title {
                        self.title = name;
                        cx.emit(TerminalEvent::TitleChanged);
                    }
                }
                Event::Bell => {
                    let now = Instant::now();
                    self.bell = Fade::at(1.0, now);
                    self.bell.go(0.0, Duration::from_millis(360), now, inal_ui::motion::animate(cx));
                    cx.emit(TerminalEvent::Bell);
                }
                Event::PtyWrite(text) => self.write(text.into_bytes()),
                Event::ClipboardStore(_, text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                // OSC 52 reads go unanswered, as in Windows Terminal: any program (or a file that is merely printed)
                // could otherwise take the clipboard. Writes (copying) are honoured.
                Event::ClipboardLoad(..) => {}
                Event::ColorRequest(index, format) => {
                    let theme = Theme::get(cx).terminal;
                    let color = match &self.engine {
                        Some(e) => crate::colors::palette_color(index, e.term.lock().colors(), &theme),
                        None => theme.foreground,
                    };
                    self.write(format(crate::colors::hsla_to_rgb(color)).into_bytes());
                }
                Event::TextAreaSizeRequest(format) => {
                    if let Some(e) = &self.engine {
                        let ws = crate::engine::window_size(e.size(), self.cell_px);
                        self.write(format(ws).into_bytes());
                    }
                }
                Event::ChildExit(status) => {
                    self.exited = Some(status.code());
                    self.status.expire();
                }
                Event::Exit => {
                    if self.exited.is_none() {
                        self.exited = Some(None);
                    }
                    self.status.expire();
                }
            },
        }
        if let Some(code) = self.exited
            && !self.exit_reported
        {
            self.exit_reported = true;
            self.overlay.set_target(1.0, self.clock.now(), inal_ui::motion::animate(cx));
            cx.emit(TerminalEvent::Exited(code));
        }
    }

    /// A title like `C:\WINDOWS\system32\cmd.exe` (what ConPTY sets at start) is shown as the shell's name.
    fn pretty_title(&self, title: &str) -> SharedString {
        let t = title.trim();
        let lower = t.to_ascii_lowercase();
        if t.is_empty() || lower.ends_with(".exe") && (t.contains('\\') || t.contains('/')) {
            return self.shell.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| t.to_string()).into();
        }
        t.to_string().into()
    }

    fn write(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        match &self.engine {
            Some(e) if self.exited.is_none() => e.write(bytes),
            Some(_) => {}
            None => self.pending_input.extend_from_slice(&bytes),
        }
    }

    /// Input from the user: goes to the shell, brings the view back to the bottom, ends a selection, shows the cursor.
    fn input(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if bytes.is_empty() {
            return;
        }
        self.command_selected = false;
        let is_bracketed_paste = bytes.starts_with(b"\x1b[200~");
        if !is_bracketed_paste && (bytes.contains(&b'\r') || bytes.contains(&b'\n')) {
            if self.at_prompt && let Some(last) = self.commands.last_mut() {
                last.started_at.get_or_insert_with(Instant::now);
            }
            self.at_prompt = false;
        }
        self.write(bytes);
        self.blink_epoch = Instant::now();
        self.scroll_to(0.0, cx);
        if let Some(e) = &self.engine {
            let mut term = e.term.lock();
            if term.selection.is_some() {
                term.selection = None;
            }
        }
        cx.notify();
    }

    fn mode(&self) -> TermMode {
        self.engine.as_ref().map(|e| *e.term.lock().mode()).unwrap_or(TermMode::empty())
    }

    fn apply_settings(&mut self, cx: &mut Context<Self>) {
        let settings = Settings::get(cx);
        if let Some(e) = &self.engine {
            e.term.lock().set_options(crate::engine::config(settings.scrollback as usize, settings_cursor(settings)));
        }
    }

    fn focus_changed(&mut self, focused: bool, cx: &mut Context<Self>) {
        if let Some(e) = &self.engine {
            let report = {
                let mut term = e.term.lock();
                term.is_focused = focused;
                term.mode().contains(TermMode::FOCUS_IN_OUT)
            };
            if report && self.exited.is_none() {
                e.write(if focused { b"\x1b[I".as_slice() } else { b"\x1b[O".as_slice() });
            }
        }
        self.blink_epoch = Instant::now();
        if focused {
            self.mark_seen(cx);
        } else {
            self.ctrl_held = false;
            self.alt_held = false;
            self.hover = None;
        }
        cx.notify();
    }

    // ---- scrolling -------------------------------------------------------------------------------------------------

    fn history(&self) -> usize {
        self.engine.as_ref().map(|e| e.term.lock().grid().history_size()).unwrap_or(0)
    }

    /// Scrolls to `lines` above the bottom, smoothly when animations are on.
    fn scroll_to(&mut self, lines: f32, cx: &mut Context<Self>) {
        let max = self.history() as f32;
        let target = lines.clamp(0.0, max);
        if target == self.scroll.target() {
            return;
        }
        let far = (target - self.scroll.value(self.clock.now())).abs() > 400.0;
        self.scroll.set_target(target, self.clock.now(), inal_ui::motion::animate(cx) && !far);
        self.show_scrollbar();
        cx.notify();
    }

    fn scroll_by(&mut self, lines: f32, animate: bool, cx: &mut Context<Self>) {
        let max = self.history() as f32;
        let target = (self.scroll.target() + lines).clamp(0.0, max);
        let now = self.clock.now();
        // a running glide already asks for every frame: a wheel notch during it needs no extra repaint
        let gliding = self.scroll.running(now);
        if animate && inal_ui::motion::animate(cx) {
            self.scroll.set_target(target, now, true);
        } else {
            // follow the device exactly (trackpads, and wheels the platform already smooths)
            let v = (self.scroll.value(now) + lines).clamp(0.0, max);
            self.scroll = Motion::at(SCROLL_SPRING, v);
        }
        self.show_scrollbar();
        if !gliding {
            cx.notify();
        }
    }

    fn show_scrollbar(&mut self) {
        let now = Instant::now();
        if self.scrollbar.target() < 1.0 {
            self.scrollbar.go(1.0, Duration::from_millis(120), now, true);
        }
        self.scrollbar_until = Some(now + SCROLLBAR_LINGER);
    }

    fn page_lines(&self) -> f32 {
        self.geometry.map(|g| g.rows.saturating_sub(1).max(1) as f32).unwrap_or(20.0)
    }

    // ---- frame -----------------------------------------------------------------------------------------------------

    /// Everything the element needs to draw this frame. Called from the element's prepaint.
    pub(crate) fn prepare_frame(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> Frame {
        let now_i = Instant::now();
        self.clock.tick(now_i);
        let now = self.clock.now();
        let theme = Theme::get(cx);
        let animate = theme.animate();
        let colors = theme.terminal;
        let fonts = theme.fonts.clone();
        let font_size = self.font_size(cx);
        let focused = self.focus_handle.is_focused(window);

        // cell metrics from the font; the line height lands on whole device pixels so rows never blur
        let scale = window.scale_factor();
        let font = fonts.mono(FontWeight::NORMAL, FontStyle::Normal);
        let text_system = window.text_system().clone();
        let font_id = text_system.resolve_font(&font);
        let size_px = px(font_size);
        let cell_w = text_system
            .advance(font_id, size_px, 'm')
            .map(|s| s.width)
            .ok()
            // a font without a usable advance would make the grid endless
            .filter(|w| f32::from(*w) >= 1.0)
            .unwrap_or(px(font_size * 0.6));
        let line_h = px(((font_size * fonts.line_height * scale).round() / scale).max(1.0));
        let cell = size(cell_w, line_h);
        self.cell_px = ((f32::from(cell_w) * scale).round() as u16, (f32::from(line_h) * scale).round() as u16);

        let inner_w = (f32::from(bounds.size.width) - 2.0 * PAD_X).max(0.0);
        let inner_h = (f32::from(bounds.size.height) - 2.0 * PAD_Y).max(0.0);
        let cols = ((inner_w / f32::from(cell_w)).floor() as usize).clamp(2, 2000);
        let rows = ((inner_h / f32::from(line_h)).floor() as usize).clamp(1, 1000);
        let grid = GridSize { cols, rows };

        let mut resize_wake = None;
        if self.engine.is_none() && self.exited.is_none() && self.spawn_error.is_none() {
            self.spawn_engine(grid, cx);
        } else if let Some(engine) = &mut self.engine
            && engine.size() != grid
        {
            match self.pending_resize {
                Some((g, at)) if g == grid && now_i.saturating_duration_since(at) >= RESIZE_SETTLE => {
                    engine.resize(grid, self.cell_px);
                    self.content_gen += 1;
                    self.pending_resize = None;
                }
                Some((g, at)) if g == grid => resize_wake = Some(at + RESIZE_SETTLE),
                _ => {
                    self.pending_resize = Some((grid, now_i));
                    resize_wake = Some(now_i + RESIZE_SETTLE);
                }
            }
        } else {
            self.pending_resize = None;
        }
        // while a new size settles, the grid keeps its size: drawn from the top, or from the bottom when it is taller
        // than the view (the prompt stays in sight)
        let fit_rows = rows;
        let (cols, rows) = match &self.engine {
            Some(e) if resize_wake.is_some() => (e.size().cols, e.size().rows),
            _ => (cols, rows),
        };

        let mut frame = Frame {
            bounds,
            origin: point(bounds.origin.x + px(PAD_X), bounds.origin.y + px(PAD_Y)),
            cell,
            scale,
            font_size: size_px,
            cache: None,
            selection: Vec::new(),
            selection_color: colors.selection,
            matches: Vec::new(),
            match_color: Hsla { a: 0.28, ..colors.ansi[3] },
            current_match_color: Hsla { a: 0.55, ..colors.ansi[11] },
            link: Vec::new(),
            link_color: colors.cursor,
            cursor: None,
            ime: None,
            scrollbar: None,
            bell: 0.0,
            foreground: colors.foreground,
            background: colors.background,
            mouse_cursor: CursorStyle::IBeam,
            fonts: [
                fonts.mono(FontWeight::NORMAL, FontStyle::Normal),
                fonts.mono(FontWeight::BOLD, FontStyle::Normal),
                fonts.mono(FontWeight::NORMAL, FontStyle::Italic),
                fonts.mono(FontWeight::BOLD, FontStyle::Italic),
            ],
        };
        if rows > fit_rows {
            frame.origin.y -= line_h * (rows - fit_rows) as f32;
        }
        let Some(engine) = &self.engine else {
            self.geometry = Some(Geometry { bounds, origin: frame.origin, cell, cols, rows, display_offset: 0, scrollbar: None });
            return frame;
        };
        let dirty = engine.shared.dirty_gen.load(std::sync::atomic::Ordering::Acquire);
        if dirty != self.last_dirty_gen {
            self.last_dirty_gen = dirty;
            self.content_gen += 1;
        }
        let term_arc = engine.term.clone();
        let mut term = term_arc.lock();
        let locked_at = Instant::now();
        let mut rebuilt = false;
        let mode = *term.mode();
        let history = term.grid().history_size();

        // the drag auto-scroll and the scroll position
        let dt = (now - self.last_frame).clamp(0.0, 0.05) as f32;
        self.last_frame = now;
        if self.autoscroll != 0.0 {
            let max = history as f32;
            let t = (self.scroll.target() + self.autoscroll * dt * 2.0).clamp(0.0, max);
            self.scroll = Motion::at(SCROLL_SPRING, t);
        }
        let cur = term.grid().display_offset();
        if cur != self.last_offset {
            // the terminal moved the view itself (output while scrolled up keeps the same lines on screen)
            let delta = cur as f32 - self.last_offset as f32;
            let target = self.scroll.target() + delta;
            self.scroll.displace(delta, now);
            self.scroll.set_target(target, now, true);
        }
        let max = history as f32;
        if self.scroll.target() > max || self.scroll.value(now) > max {
            let v = self.scroll.value(now).min(max);
            self.scroll = Motion::at(SCROLL_SPRING, v);
        }
        let p = self.scroll.value(now).clamp(0.0, max);
        let d = ((p - 1e-3).ceil().max(0.0) as usize).min(history);
        if d != cur {
            term.scroll_display(Scroll::Delta(d as i32 - cur as i32));
        }
        self.last_offset = d;
        let shift = (p - d as f32) * f32::from(line_h);
        // a drag held past the edge: the selection follows the rows scrolling in
        if self.autoscroll != 0.0 && self.drag.as_ref().is_some_and(|d| d.started) {
            let (pt, side) = if self.autoscroll > 0.0 {
                (GridPoint::new(Line(-(d as i32)), Column(0)), Side::Left)
            } else {
                (GridPoint::new(Line(rows as i32 - 1 - d as i32), Column(cols - 1)), Side::Right)
            };
            if let Some(sel) = term.selection.as_mut() {
                sel.update(pt, side);
            }
        }
        frame.origin.y += px(shift);
        // a row more while between two lines, so the one sliding in at the bottom is there
        let draw_rows = if d > 0 && shift < -0.01 { rows + 1 } else { rows };

        // the grid, laid out and shaped once per change
        let key = (self.content_gen, d, draw_rows, cols, f32::from(cell_w).to_bits(), f32::from(line_h).to_bits(), font_size.to_bits());
        // under the lock only the visible rows are copied out; shaping waits until it is released
        let rebuild = !matches!(&self.cache, Some(c) if c.key == key);
        if rebuild {
            rebuilt = true;
            layout::build(&term, -(d as i32), draw_rows, &colors, &mut self.scratch);
        }

        // selection
        if let Some(range) = term.selection.as_ref().and_then(|s| s.to_range(&term)) {
            let a = self.selection_fade.value(now_i);
            frame.selection_color = Hsla { a: colors.selection.a * a, ..colors.selection };
            for line in range.start.line.0..=range.end.line.0 {
                let row = line + d as i32;
                if row < 0 || row >= draw_rows as i32 {
                    continue;
                }
                let (c0, c1) = if range.is_block {
                    (range.start.column.0, range.end.column.0)
                } else {
                    (
                        if line == range.start.line.0 { range.start.column.0 } else { 0 },
                        if line == range.end.line.0 { range.end.column.0 } else { cols - 1 },
                    )
                };
                if c1 >= c0 {
                    frame.selection.push((row as u16, c0 as u16, (c1 - c0 + 1) as u16));
                }
            }
        }

        // find matches in view
        if let Some(find) = &mut self.find
            && let Some(regex) = &mut find.regex
        {
            let vkey = (self.content_gen, d, find.generation);
            if (find.visible.0, find.visible.1, find.visible.2) != vkey {
                let mut found = Vec::new();
                let top = Line(-(d as i32));
                let bottom = Line((-(d as i32) + draw_rows as i32 - 1).min(term.grid().bottommost_line().0));
                let mut start = GridPoint::new(top, Column(0));
                let end = GridPoint::new(bottom, Column(cols - 1));
                while start <= end && found.len() < 500 {
                    let Some(m) = term.regex_search_right(regex, start, end) else { break };
                    let next = m.end().add(&*term, alacritty_terminal::index::Boundary::None, 1);
                    found.push(m);
                    if next <= start {
                        break;
                    }
                    start = next;
                }
                find.visible = (vkey.0, vkey.1, vkey.2, found);
            }
            for m in &find.visible.3 {
                let current = find.current.as_ref() == Some(m);
                push_cells(&mut frame.matches, m.start(), m.end(), d, draw_rows, cols, current);
            }
        }

        // the link under ctrl
        if let Some(h) = &self.hover {
            let mut cells = Vec::new();
            push_cells(&mut cells, &h.start, &h.end, d, draw_rows, cols, false);
            frame.link = cells.into_iter().map(|(r, c, n, _)| (r, c, n)).collect();
        }

        // cursor
        let rc = term.renderable_content().cursor;
        let style = term.cursor_style();
        let show = self.exited.is_none()
            && mode.contains(TermMode::SHOW_CURSOR)
            && rc.shape != CursorShape::Hidden
            && self.find.is_none();
        let cursor_line = rc.point.line.0;
        let cursor_col = rc.point.column.0;
        if self.cursor_cell != Some((cursor_line, cursor_col)) {
            let tx = cursor_col as f32 * f32::from(cell_w);
            let ty = cursor_line as f32 * f32::from(line_h);
            let glide = match self.cursor_cell {
                Some((l, c)) => animate && (l - cursor_line).abs() <= 2 && (c as i64 - cursor_col as i64).abs() <= 40,
                None => false,
            };
            self.cursor_x.set_target(tx, now, glide);
            self.cursor_y.set_target(ty, now, glide);
            self.cursor_cell = Some((cursor_line, cursor_col));
            self.blink_epoch = now_i;
        }
        let row = cursor_line + d as i32;
        let mut needs_frame = false;
        let mut wake: Option<Instant> = resize_wake;
        if show && row >= 0 && row < rows as i32 + 1 {
            let cell_ref = &term.grid()[rc.point];
            let wide = cell_ref.flags.contains(Flags::WIDE_CHAR);
            let x = frame.origin.x + px(self.cursor_x.value(now));
            let y = frame.origin.y + px(self.cursor_y.value(now) + d as f32 * f32::from(line_h));
            let w = if wide { cell_w * 2.0 } else { cell_w };
            needs_frame |= self.cursor_x.running(now) || self.cursor_y.running(now);
            // soft blink while focused, idle and allowed
            let idle = now_i.saturating_duration_since(self.blink_epoch);
            let blinking = animate && focused && style.blinking && idle < BLINK_IDLE && self.marked_text.is_none();
            let alpha = if blinking {
                let (a, next) = blink_alpha(idle.as_secs_f32());
                match next {
                    // fading: about 30 frames a second is smooth for an opacity change and half what the display asks
                    None => wake = Some(now_i + BLINK_FADE_STEP),
                    Some(after) => wake = Some(now_i + Duration::from_secs_f32(after)),
                }
                a
            } else {
                1.0
            };
            if blinking {
                // the blink ends after a while without typing: one more frame then, shown solid
                let end = self.blink_epoch + BLINK_IDLE;
                wake = Some(wake.map_or(end, |w| w.min(end)));
            }
            let kind = match (focused, rc.shape) {
                (false, _) => CursorKind::Hollow,
                (true, CursorShape::Beam) => CursorKind::Beam,
                (true, CursorShape::Underline) => CursorKind::Underline,
                (true, CursorShape::HollowBlock) => CursorKind::Hollow,
                (true, _) => CursorKind::Block,
            };
            let ch = (kind == CursorKind::Block && !cell_ref.flags.contains(Flags::HIDDEN) && cell_ref.c != ' ' && cell_ref.c != '\0')
                .then(|| {
                    let (st, _) = layout::cell_style(cell_ref, term.colors(), &colors);
                    let mut s = String::new();
                    s.push(cell_ref.c);
                    if let Some(z) = cell_ref.zerowidth() {
                        s.extend(z.iter());
                    }
                    (s, st.bold, st.italic)
                });
            frame.cursor = Some(CursorPaint {
                bounds: Bounds { origin: point(x, y), size: size(w, line_h) },
                kind,
                color: colors.cursor,
                text_color: colors.cursor_text,
                alpha,
                ch,
            });
            if let Some(text) = &self.marked_text {
                frame.ime = Some((text.clone(), point(x, y)));
            }
        }

        // scrollbar
        let total = history + rows;
        let mut bar_bounds = None;
        if history > 0 && !mode.contains(TermMode::ALT_SCREEN) {
            if let Some(until) = self.scrollbar_until {
                if now_i >= until && !self.scrollbar_hover && self.scrollbar_drag.is_none() {
                    self.scrollbar_until = None;
                    self.scrollbar.go(0.0, Duration::from_millis(420), now_i, animate);
                } else if now_i < until {
                    wake = Some(wake.map_or(until, |w: Instant| w.min(until)));
                }
            }
            let track_top = bounds.origin.y + px(6.0);
            let track_h = bounds.size.height - px(12.0);
            let thumb_h = (track_h * (rows as f32 / total as f32)).max(px(28.0)).min(track_h);
            let frac = 1.0 - (p + rows as f32) / total as f32;
            let thumb_y = track_top + (track_h - thumb_h) * (frac / (1.0 - rows as f32 / total as f32).max(1e-6)).clamp(0.0, 1.0);
            let hot = self.scrollbar_hover || self.scrollbar_drag.is_some();
            let w = px(if hot { 8.0 } else { 5.0 });
            let track = Bounds { origin: point(bounds.right() - px(14.0), track_top), size: size(px(14.0), track_h) };
            bar_bounds = Some(track);
            let alpha = self.scrollbar.value(now_i).max(if hot { 1.0 } else { 0.0 });
            if alpha > 0.0 {
                let thumb = Bounds { origin: point(bounds.right() - w - px(3.0), thumb_y), size: size(w, thumb_h) };
                frame.scrollbar = Some((thumb, Hsla { a: if hot { 0.55 } else { 0.38 } * alpha, ..colors.foreground }));
            }
        }

        frame.bell = self.bell.value(now_i);
        needs_frame |= self.scroll.running(now)
            || self.selection_fade.moving(now_i)
            || self.bell.moving(now_i)
            || self.scrollbar.moving(now_i)
            || self.autoscroll != 0.0;

        frame.mouse_cursor = if self.hover.is_some() {
            CursorStyle::PointingHand
        } else if self.scrollbar_hover
            || self.scrollbar_drag.is_some()
            || (mode.intersects(TermMode::MOUSE_MODE) && !window.modifiers().shift)
        {
            // the scrollbar, or a program that takes the mouse (Shift selects text there)
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        };

        let locked_for = locked_at.elapsed();
        drop(term);
        if rebuild {
        let light = ((font_size * scale / 14.0).round().max(1.0)) / scale;
        let runs = self
            .scratch
            .runs
            .iter()
            .map(|run| {
                let font = &frame.fonts[run.style.bold as usize + 2 * run.style.italic as usize];
                let text_run = TextRun {
                    len: run.text.len(),
                    font: font.clone(),
                    color: run.style.fg,
                    background_color: None,
                    underline: (run.style.underline != layout::Underline::None).then(|| UnderlineStyle {
                        thickness: px(if run.style.underline == layout::Underline::Double { light * 2.0 } else { light }),
                        color: run.style.underline_color,
                        wavy: run.style.underline == layout::Underline::Curly,
                    }),
                    strikethrough: run.style.strike.then(|| StrikethroughStyle { thickness: px(light), color: None }),
                };
                let force = if run.cells > 1 && run.text.chars().count() == 1 { None } else { Some(cell_w) };
                let line = text_system.shape_line(run.text.clone().into(), size_px, &[text_run], force);
                ShapedRun { row: run.row, col: run.col, line }
            })
            .collect();
        let c = Rc::new(FrameCache {
            key,
            runs,
            bgs: std::mem::take(&mut self.scratch.bgs),
            shapes: std::mem::take(&mut self.scratch.shapes),
            light,
        });
            self.cache = Some(c);
        }
        frame.cache = self.cache.clone();
        if crate::element::stats::enabled() {
            crate::element::stats::prepared(now_i.elapsed(), locked_for, rebuilt);
        }
        self.geometry = Some(Geometry { bounds, origin: frame.origin, cell, cols, rows, display_offset: d, scrollbar: bar_bounds });
        if needs_frame {
            window.request_animation_frame();
        } else if let Some(at) = wake {
            self.wake_at_time(at, cx);
        }
        frame
    }

    /// Repaints at `at` (the next blink fade, the scrollbar hiding). One timer at a time.
    fn wake_at_time(&mut self, at: Instant, cx: &mut Context<Self>) {
        if self.wake_at.is_some_and(|w| w <= at && w > Instant::now()) {
            return;
        }
        self.wake_at = Some(at);
        let delay = at.saturating_duration_since(Instant::now());
        self._wake = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                this.wake_at = None;
                cx.notify();
            });
        }));
    }

    // ---- mouse -----------------------------------------------------------------------------------------------------

    /// The grid point under a window position, which half of the cell, and the viewport cell (for mouse reports).
    fn grid_point(&self, pos: Point<Pixels>) -> Option<(GridPoint, Side, (usize, usize))> {
        let g = self.geometry?;
        let fx = f32::from(pos.x - g.origin.x) / f32::from(g.cell.width);
        let fy = f32::from(pos.y - g.origin.y) / f32::from(g.cell.height);
        let col = (fx.floor().max(0.0) as usize).min(g.cols - 1);
        let row = (fy.floor().max(0.0) as usize).min(g.rows - 1);
        let side = if fx - fx.floor() < 0.5 || fx < 0.0 { Side::Left } else { Side::Right };
        let side = if fx >= g.cols as f32 { Side::Right } else { side };
        let line = row as i32 - g.display_offset as i32;
        Some((GridPoint::new(Line(line), Column(col)), side, (col, row)))
    }

    fn mods(m: &Modifiers) -> mouse::Mods {
        mouse::Mods { shift: m.shift, alt: m.alt, ctrl: m.control }
    }

    fn report_mouse(&mut self, button: mouse::Button, kind: mouse::Kind, m: &Modifiers, cell: (usize, usize)) -> bool {
        let mode = self.mode();
        if self.exited.is_some() || !mode.intersects(TermMode::MOUSE_MODE) || m.shift {
            return false;
        }
        if let Some(bytes) = mouse::report(button, kind, Self::mods(m), cell.0, cell.1, mode) {
            self.write(bytes);
        }
        true
    }

    pub(crate) fn mouse_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        self.last_mouse = Some(e.position);
        // the scrollbar
        if e.button == MouseButton::Left
            && let Some(bar) = self.geometry.and_then(|g| g.scrollbar)
            && bar.contains(&e.position)
            && self.scrollbar.value(Instant::now()) > 0.05
        {
            self.scrollbar_drag = Some(0.0);
            self.drag_scrollbar(e.position.y, cx);
            return;
        }
        if e.button == MouseButton::Left && e.modifiers.control && self.hover.is_some() {
            self.open_hover(cx);
            return;
        }
        let Some((pt, side, cell)) = self.grid_point(e.position) else { return };
        let button = match e.button {
            MouseButton::Left => mouse::Button::Left,
            MouseButton::Middle => mouse::Button::Middle,
            MouseButton::Right => mouse::Button::Right,
            _ => return,
        };
        if self.report_mouse(button, mouse::Kind::Press, &e.modifiers, cell) {
            self.mouse_button = Some(button);
            self.last_report_cell = Some(cell);
            return;
        }
        if e.button == MouseButton::Left
            && (e.modifiers.alt || self.alt_held || keys::alt_is_down())
            && !e.modifiers.control
            && !e.modifiers.shift
            && !self.mode().contains(TermMode::ALT_SCREEN)
            && self.alt_click_move_cursor(pt, cx)
        {
            return;
        }
        match e.button {
            MouseButton::Right => {
                if Settings::get(cx).right_click_menu {
                    cx.emit(TerminalEvent::ContextMenu(e.position));
                } else {
                    // copy when there is a selection, else paste (as Windows Terminal does)
                    if self.copy(cx) {
                        self.command_selected = false;
                        if let Some(engine) = &self.engine {
                            engine.term.lock().selection = None;
                        }
                    } else {
                        self.paste_clipboard(cx);
                    }
                    cx.notify();
                }
            }
            MouseButton::Middle => self.paste_clipboard(cx),
            MouseButton::Left => {
                self.command_selected = false;
                let Some(engine) = &self.engine else { return };
                let mut term = engine.term.lock();
                let ty = match e.click_count {
                    2 => SelectionType::Semantic,
                    n if n >= 3 => SelectionType::Lines,
                    _ => SelectionType::Simple,
                };
                if e.modifiers.shift
                    && ty == SelectionType::Simple
                    && let Some(sel) = term.selection.as_mut()
                {
                    sel.update(pt, side);
                    drop(term);
                    self.drag = Some(Drag { anchor: pt, side, ty, started: true });
                    cx.notify();
                    return;
                }
                if ty == SelectionType::Simple {
                    term.selection = None;
                    self.drag = Some(Drag { anchor: pt, side, ty, started: false });
                } else {
                    let smart = if ty == SelectionType::Semantic {
                        let grid = term.grid();
                        let cols = grid.columns();
                        let row = &grid[pt.line];
                        let chars: Vec<char> = (0..cols)
                            .map(|c| {
                                let ch = row[Column(c)].c;
                                if ch == '\0' { ' ' } else { ch }
                            })
                            .collect();
                        smart_select_range(&chars, pt.column.0)
                    } else {
                        None
                    };
                    if let Some((s_col, e_col)) = smart {
                        let start = GridPoint::new(pt.line, Column(s_col));
                        let end = GridPoint::new(pt.line, Column(e_col));
                        let mut sel = Selection::new(SelectionType::Simple, start, Side::Left);
                        sel.update(end, Side::Right);
                        term.selection = Some(sel);
                        // Don't arm `self.drag` here so minor mouse jitter during double-click release
                        // never overwrites the smart selection.
                        self.drag = None;
                    } else {
                        term.selection = Some(Selection::new(ty, pt, side));
                        self.drag = Some(Drag { anchor: pt, side, ty, started: true });
                    }
                    drop(term);
                    self.selection_fade = fade_in(cx);
                }
                cx.notify();
            }
            _ => {}
        }
    }

    pub(crate) fn mouse_move(&mut self, e: &MouseMoveEvent, hovered: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.last_mouse = Some(e.position);
        if self.scrollbar_drag.is_some() {
            if e.pressed_button == Some(MouseButton::Left) {
                self.drag_scrollbar(e.position.y, cx);
            } else {
                self.scrollbar_drag = None;
                cx.notify();
            }
            return;
        }
        let bar_hover = hovered && self.geometry.and_then(|g| g.scrollbar).is_some_and(|b| b.contains(&e.position)) && self.history() > 0;
        if bar_hover != self.scrollbar_hover {
            self.scrollbar_hover = bar_hover;
            if bar_hover {
                self.show_scrollbar();
            }
            cx.notify();
        }
        let Some((pt, side, cell)) = self.grid_point(e.position) else { return };

        // reports for programs that track the mouse
        if let Some(button) = self.mouse_button
            && e.pressed_button.is_some()
        {
            if self.last_report_cell != Some(cell) {
                self.last_report_cell = Some(cell);
                self.report_mouse(button, mouse::Kind::Motion, &e.modifiers, cell);
            }
            return;
        }
        if hovered && e.pressed_button.is_none() && self.mode().contains(TermMode::MOUSE_MOTION) && !e.modifiers.shift
            && self.last_report_cell != Some(cell) {
                self.last_report_cell = Some(cell);
                self.report_mouse(mouse::Button::None, mouse::Kind::Motion, &e.modifiers, cell);
            }

        // selection drag
        if e.pressed_button == Some(MouseButton::Left)
            && let Some(drag) = &mut self.drag
            && let Some(engine) = &self.engine
        {
            let mut term = engine.term.lock();
            if !drag.started {
                if pt == drag.anchor && side == drag.side {
                    return;
                }
                term.selection = Some(Selection::new(drag.ty, drag.anchor, drag.side));
                drag.started = true;
                self.selection_fade = fade_in(cx);
            }
            if let Some(sel) = term.selection.as_mut() {
                sel.update(pt, side);
            }
            drop(term);
            // past the top or bottom edge: scroll while held there
            let g = self.geometry.unwrap();
            let top = g.bounds.top() + px(PAD_Y);
            let bottom = g.bounds.bottom() - px(PAD_Y);
            self.autoscroll = if e.position.y < top {
                (f32::from(top - e.position.y) / 4.0).clamp(1.0, 40.0)
            } else if e.position.y > bottom {
                -(f32::from(e.position.y - bottom) / 4.0).clamp(1.0, 40.0)
            } else {
                0.0
            };
            cx.notify();
            return;
        }

        // links under ctrl
        self.ctrl_held = e.modifiers.control;
        if hovered {
            self.update_hover(window, cx);
        } else if self.hover.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn mouse_up(&mut self, e: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.autoscroll = 0.0;
        if self.scrollbar_drag.take().is_some() {
            self.show_scrollbar();
            cx.notify();
            return;
        }
        if let Some(button) = self.mouse_button.take() {
            if let Some((_, _, cell)) = self.grid_point(e.position) {
                self.report_mouse(button, mouse::Kind::Release, &e.modifiers, cell);
            }
            return;
        }
        if let Some(drag) = self.drag.take()
            && drag.started
            && Settings::get(cx).copy_on_select
        {
            self.copy(cx);
        }
    }

    pub(crate) fn scroll_wheel(&mut self, e: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(g) = self.geometry else { return };
        let (lines, precise) = match e.delta {
            ScrollDelta::Lines(d) => (d.y, d.y.fract() != 0.0),
            ScrollDelta::Pixels(d) => (f32::from(d.y) / f32::from(g.cell.height), true),
        };
        if lines == 0.0 {
            return;
        }
        let mode = self.mode();
        // ctrl+wheel: this terminal's font size
        if e.modifiers.control && !mode.intersects(TermMode::MOUSE_MODE) {
            self.wheel_rest += lines;
            let steps = self.wheel_rest.trunc();
            if steps != 0.0 {
                self.wheel_rest -= steps;
                let size = self.font_size(cx) + steps;
                self.set_font_size(Some(size), cx);
            }
            return;
        }
        // programs that take the mouse get wheel reports, full-screen programs without it get arrows
        let reports = mode.intersects(TermMode::MOUSE_MODE) && !e.modifiers.shift;
        let alt_scroll = mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) && !e.modifiers.shift;
        if (reports || alt_scroll) && self.exited.is_none() {
            // A program that takes the mouse gets one report per wheel notch, as in Windows Terminal and xterm: it
            // decides how far a notch goes. GPUI's lines are notches times Windows' "lines per notch" setting.
            self.wheel_rest += if reports { lines / wheel_lines_per_notch() } else { lines };
            let whole = self.wheel_rest.trunc() as i32;
            if whole == 0 {
                return;
            }
            self.wheel_rest -= whole as f32;
            if reports {
                // every line of a fast flick in one write (full-screen TUIs scroll by these reports)
                let cell = self.grid_point(e.position).map(|x| x.2).unwrap_or((0, 0));
                let button = if whole > 0 { mouse::Button::WheelUp } else { mouse::Button::WheelDown };
                let mut bytes = Vec::new();
                for _ in 0..whole.unsigned_abs().min(30) {
                    if let Some(b) = mouse::report(button, mouse::Kind::Press, Self::mods(&e.modifiers), cell.0, cell.1, mode) {
                        bytes.extend(b);
                    }
                }
                self.write(bytes);
            } else {
                self.write(mouse::alternate_scroll(whole.clamp(-10, 10), mode));
            }
            return;
        }
        if mode.contains(TermMode::ALT_SCREEN) {
            return;
        }
        self.scroll_by(lines, !precise, cx);
    }

    fn drag_scrollbar(&mut self, y: Pixels, cx: &mut Context<Self>) {
        let Some(g) = self.geometry else { return };
        let Some(bar) = g.scrollbar else { return };
        let history = self.history() as f32;
        let frac = (f32::from(y - bar.top()) / f32::from(bar.size.height)).clamp(0.0, 1.0);
        let lines = (1.0 - frac) * history;
        let now = self.clock.now();
        self.scroll = Motion::at(SCROLL_SPRING, self.scroll.value(now));
        self.scroll.set_target(lines, now, inal_ui::motion::animate(cx));
        self.show_scrollbar();
        cx.notify();
    }

    pub(crate) fn modifiers_changed(&mut self, m: Modifiers, window: &mut Window, cx: &mut Context<Self>) {
        self.alt_held = m.alt;
        if m.control != self.ctrl_held {
            self.ctrl_held = m.control;
            self.update_hover(window, cx);
        }
        // the mouse pointer changes with shift in programs that take the mouse
        cx.notify();
    }

    /// Moves the shell cursor to `pt` on the current prompt line by sending left/right arrow keys.
    fn alt_click_move_cursor(&mut self, pt: GridPoint, cx: &mut Context<Self>) -> bool {
        let Some(engine) = &self.engine else { return false };
        let delta = {
            let term = engine.term.lock();
            let grid = term.grid();
            let cursor = grid.cursor.point;
            let cols = grid.columns();
            let last_col = grid.last_column().0;
            let top = grid.topmost_line().0;
            let history = grid.history_size() as i32;

            let line_last_non_space = |ln: i32| -> Option<usize> {
                let row = &grid[Line(ln)];
                (0..=last_col).rev().find(|&c| {
                    let ch = row[Column(c)].c;
                    ch != ' ' && ch != '\0'
                })
            };
            let line_wraps = |ln: i32| -> bool {
                let last_cell = &grid[Line(ln)][Column(last_col)];
                last_cell.flags.contains(Flags::WRAPLINE) || (last_cell.c != ' ' && last_cell.c != '\0')
            };

            let prompt_start = self.prompt_end.and_then(|(pe_abs, pe_col)| {
                let pe_line = pe_abs as i32 - history;
                (pe_line >= top && pe_line <= cursor.line.0 && pe_col <= last_col)
                    .then(|| GridPoint::new(Line(pe_line), Column(pe_col)))
            });
            let osc_prompt_line = if prompt_start.is_none() && self.at_prompt {
                self.commands.last().and_then(|c| {
                    let pl = c.prompt_abs as i32 - history;
                    (pl >= top && pl <= cursor.line.0).then_some(pl)
                })
            } else {
                None
            };
            let start = prompt_start
                .or_else(|| osc_prompt_line.map(|pl| GridPoint::new(Line(pl), Column(0))))
                .unwrap_or_else(|| {
                    let mut start_line = cursor.line.0;
                    while start_line > top && line_wraps(start_line - 1) {
                        start_line -= 1;
                    }
                    GridPoint::new(Line(start_line), Column(0))
                });

            if pt < start {
                return false;
            }
            let allow_multiline = prompt_start.is_some() || osc_prompt_line.is_some();
            let (lo_line, hi_line) = (pt.line.0.min(cursor.line.0), pt.line.0.max(cursor.line.0));
            for ln in lo_line..hi_line {
                if !line_wraps(ln) && !allow_multiline {
                    return false;
                }
            }
            // Clamp target column to end of text on the clicked line when clicking past it.
            let mut target = pt;
            let max_col = match line_last_non_space(target.line.0) {
                Some(c) => (c + 1).min(last_col),
                None => 0,
            };
            if target > cursor && target.column.0 > max_col && !line_wraps(target.line.0) {
                target.column = Column(max_col);
            }
            let count_cells = |from: GridPoint, to: GridPoint| -> i32 {
                let mut n = 0i32;
                let mut ln = from.line.0;
                let mut col = from.column.0;
                while ln < to.line.0 {
                    let end_col = if line_wraps(ln) {
                        cols
                    } else {
                        // Hard newline: step through the text on this line plus 1 for the newline itself.
                        let len = line_last_non_space(ln).map(|c| c + 1).unwrap_or(0);
                        n += 1;
                        len
                    };
                    for c in col..end_col.min(cols) {
                        let flags = grid[Line(ln)][Column(c)].flags;
                        if !flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                            n += 1;
                        }
                    }
                    ln += 1;
                    col = 0;
                }
                for c in col..to.column.0.min(cols) {
                    let flags = grid[Line(ln)][Column(c)].flags;
                    if !flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                        n += 1;
                    }
                }
                n
            };
            if target >= cursor {
                count_cells(cursor, target)
            } else {
                -count_cells(target, cursor)
            }
        };
        if delta == 0 {
            return true;
        }
        // WSL reads VT input directly; sending compact xterm arrows avoids ConPTY win32-record overhead.
        let use_win32 = self.win32_input() && !self.is_wsl();
        let bytes = keys::move_cursor_bytes(delta, self.mode(), use_win32);
        self.input(bytes, cx);
        true
    }

    /// Finds the link under the mouse while ctrl is held.
    fn update_hover(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let found = if self.ctrl_held { self.link_at_mouse() } else { None };
        let changed = match (&found, &self.hover) {
            (None, None) => false,
            (Some(a), Some(b)) => a.start != b.start || a.end != b.end,
            _ => true,
        };
        if changed {
            self.hover = found;
            cx.notify();
        }
        self.start_search_below(cx);
    }

    /// A relative path that is not in the terminal's folder is often written from a folder below it (a tool's
    /// `out\bench.png` while the shell stands at the repository's root): look for it there, off the UI thread, and
    /// make it a link once it is found.
    fn start_search_below(&mut self, cx: &mut Context<Self>) {
        let (Some(rel), Some(cwd)) = (self.search_below.take(), self.cwd.clone()) else { return };
        let Some(token) = self.hover_cache.as_ref().map(|(t, _)| t.clone()) else { return };
        let task = cx.background_executor().spawn(async move { links::find_below(&cwd, &rel, links::SEARCH_BUDGET) });
        cx.spawn(async move |this, cx| {
            let Some(found) = task.await else { return };
            let _ = this.update(cx, |v, cx| {
                if v.hover_cache.as_ref().is_some_and(|(t, r)| *t == token && r.is_none()) {
                    v.hover_cache = Some((token, Some(LinkTarget::Path(found))));
                    v.hover = if v.ctrl_held { v.link_at_mouse() } else { None };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn link_at_mouse(&mut self) -> Option<HoverLink> {
        let pos = self.last_mouse?;
        let (pt, _, _) = self.grid_point(pos)?;
        let engine = self.engine.as_ref()?;
        let term = engine.term.lock();
        let grid = term.grid();
        if pt.line < grid.topmost_line() || pt.line > grid.bottommost_line() {
            return None;
        }
        let cols = grid.columns();
        // an OSC 8 hyperlink
        if let Some(link) = grid[pt].hyperlink() {
            let id = link.clone();
            let (mut s, mut e) = (pt, pt);
            while s.column.0 > 0 && grid[GridPoint::new(s.line, s.column - 1)].hyperlink().as_ref() == Some(&id) {
                s.column -= 1;
            }
            while e.column.0 + 1 < cols && grid[GridPoint::new(e.line, e.column + 1)].hyperlink().as_ref() == Some(&id) {
                e.column += 1;
            }
            return Some(HoverLink { start: s, end: e, target: LinkTarget::Url(link.uri().to_string()) });
        }
        // the logical line around the point (rows joined by wrapping), as characters with their cells
        let mut first = pt.line;
        while first > grid.topmost_line() && first.0 > pt.line.0 - 4 {
            if !grid[GridPoint::new(first - 1, Column(cols - 1))].flags.contains(Flags::WRAPLINE) {
                break;
            }
            first -= 1;
        }
        let mut chars = Vec::with_capacity(cols * 2);
        let mut cells = Vec::with_capacity(cols * 2);
        let mut line = first;
        loop {
            for c in 0..cols {
                let cell = &grid[GridPoint::new(line, Column(c))];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                chars.push(if cell.c == '\0' { ' ' } else { cell.c });
                cells.push(GridPoint::new(line, Column(c)));
            }
            let wraps = grid[GridPoint::new(line, Column(cols - 1))].flags.contains(Flags::WRAPLINE);
            if !wraps || line >= grid.bottommost_line() || line.0 > pt.line.0 + 4 {
                break;
            }
            line += 1;
        }
        drop(term);
        let at = cells
            .iter()
            .position(|c| *c == pt)
            .or_else(|| cells.iter().position(|c| c.line == pt.line && c.column.0 + 1 == pt.column.0))?;
        let (candidate, range) = links::find(&chars, at)?;
        let token: String = chars[range.clone()].iter().collect();
        let target = match &self.hover_cache {
            Some((t, result)) if *t == token => result.clone(),
            _ => {
                let result = match candidate {
                    Candidate::Url(u) => Some(LinkTarget::Url(u)),
                    Candidate::Path(p) => {
                        let found = links::resolve_path(&p, self.cwd.as_deref()).map(LinkTarget::Path);
                        if found.is_none() && links::worth_searching_below(&p) {
                            self.search_below = Some(p);
                        }
                        found
                    }
                };
                self.hover_cache = Some((token, result.clone()));
                result
            }
        }?;
        let end = cells[range.end - 1];
        Some(HoverLink { start: cells[range.start], end, target })
    }

    fn open_hover(&mut self, cx: &mut Context<Self>) {
        let Some(h) = self.hover.clone() else { return };
        match h.target {
            LinkTarget::Url(u) => cx.open_url(&u),
            LinkTarget::Path(p) => cx.emit(TerminalEvent::OpenPath(p)),
        }
    }

    // ---- keyboard --------------------------------------------------------------------------------------------------

    fn key_down(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &e.keystroke;
        let m = ks.modifiers;
        let key = ks.key.as_str();
        let plain = !m.control && !m.alt && !m.shift && !m.platform;
        let ctrl_only = m.control && !m.alt && !m.shift && !m.platform;
        let ctrl_shift = m.control && m.shift && !m.alt && !m.platform;

        if self.pending_paste.is_some() {
            match key {
                "enter" if plain => {
                    if let Some(pending) = self.pending_paste.take() {
                        let trim = matches!(pending.warning, PasteWarning::TrailingNewline)
                            || (matches!(pending.warning, PasteWarning::Dangerous(_)) && pending.text.ends_with(['\r', '\n']));
                        if trim {
                            let safe = pending.text.trim_end_matches(['\r', '\n']);
                            self.paste(safe, cx);
                        } else {
                            self.paste(&pending.text, cx);
                        }
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
                "escape" => {
                    self.pending_paste = None;
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => cx.stop_propagation(),
            }
            return;
        }
        if self.find.is_some() {
            if self.find_key(e, cx) {
                cx.stop_propagation();
            }
            return;
        }
        if self.exited.is_some() {
            match key {
                "enter" if plain => {
                    self.restart(cx);
                    cx.stop_propagation();
                }
                "w" if ctrl_only => {
                    // the app's close-pane action, found by name so this crate does not depend on the app
                    if let Ok(action) = cx.build_action("inalterm::ClosePane", None) {
                        window.dispatch_action(action, cx);
                    }
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        let alt_screen = self.mode().contains(TermMode::ALT_SCREEN);
        let kitty_proto = self.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL);
        let handled = match key {
            "backspace" | "delete" if !m.alt && !m.platform && self.command_selected => {
                self.clear_command_line(cx);
                true
            }
            // In POSIX/WSL shells (zsh, bash, nu), Ctrl+Backspace normally sends ^H (delete 1 char); send ^W
            // (`backward-kill-word` / `unix-word-rubout`, a single control byte that ConPTY never splits) so it
            // reliably deletes 1 word just like PowerShell and editors. Same for Ctrl+Delete (`ESC d`).
            "backspace" if ctrl_only && !alt_screen && !kitty_proto && !self.is_windows_console_shell() => {
                self.input(b"\x17".to_vec(), cx);
                true
            }
            "delete" if ctrl_only && !alt_screen && !kitty_proto && !self.is_windows_console_shell() => {
                self.input(b"\x1bd".to_vec(), cx);
                true
            }
            "escape" if plain && self.command_selected => {
                self.command_selected = false;
                if let Some(engine) = &self.engine {
                    engine.term.lock().selection = None;
                }
                cx.notify();
                true
            }
            "a" if ctrl_only && !alt_screen && !kitty_proto && !self.is_agent() => {
                self.select_command_line(cx);
                true
            }
            // copies the selection; with nothing selected a program that speaks the kitty keyboard protocol gets it
            // (Claude Code copies its own selection with it; in xterm's encoding it would be ctrl-c, an interrupt)
            "c" if ctrl_shift && (self.has_selection() || !kitty_proto) => {
                self.copy(cx);
                true
            }
            "c" if ctrl_only && self.has_selection() => {
                self.copy(cx);
                self.command_selected = false;
                if let Some(engine) = &self.engine {
                    engine.term.lock().selection = None;
                }
                cx.notify();
                true
            }
            "insert" if ctrl_only => {
                self.copy(cx);
                true
            }
            "v" if ctrl_shift || ctrl_only => {
                self.paste_clipboard(cx);
                true
            }
            "insert" if m.shift && !m.control && !m.alt => {
                self.paste_clipboard(cx);
                true
            }
            "f" if ctrl_shift || (ctrl_only && !alt_screen) => {
                self.toggle_find(cx);
                true
            }
            "pageup" if m.shift && !m.control && !m.alt && !alt_screen => {
                let page = self.page_lines();
                self.scroll_by(page, true, cx);
                true
            }
            "pagedown" if m.shift && !m.control && !m.alt && !alt_screen => {
                let page = self.page_lines();
                self.scroll_by(-page, true, cx);
                true
            }
            "home" if ctrl_shift && !alt_screen => {
                let max = self.history() as f32;
                self.scroll_to(max, cx);
                true
            }
            "end" if ctrl_shift && !alt_screen => {
                self.scroll_to(0.0, cx);
                true
            }
            _ => false,
        };
        if handled {
            cx.stop_propagation();
            return;
        }
        let event = if e.is_held { keys::KeyEvent::Repeat } else { keys::KeyEvent::Press };
        if let Some(bytes) = keys::encode_event(ks, self.mode(), self.win32_input(), event) {
            if !self.keys_down.contains(&ks.key) {
                self.keys_down.push(ks.key.clone());
            }
            self.marked_text = None;
            self.input(bytes, cx);
            cx.stop_propagation();
        }
    }

    /// Releases matter to programs that asked for them (kitty event reporting) and to ConPTY's win32-input-mode.
    fn key_up(&mut self, e: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.keys_down.iter().position(|k| *k == e.keystroke.key) else { return };
        self.keys_down.swap_remove(i);
        if self.find.is_some() || self.exited.is_some() {
            return;
        }
        if let Some(bytes) = keys::encode_event(&e.keystroke, self.mode(), self.win32_input(), keys::KeyEvent::Release) {
            self.write(bytes);
            cx.stop_propagation();
        }
    }

    fn win32_input(&self) -> bool {
        self.engine.as_ref().is_some_and(|e| e.shared.win32_input.load(std::sync::atomic::Ordering::Relaxed))
    }

    // ---- find ------------------------------------------------------------------------------------------------------

    fn find_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let ks = &e.keystroke;
        let m = ks.modifiers;
        match ks.key.as_str() {
            "escape" => self.close_find(cx),
            "enter" | "f3" => self.find_step(if m.shift { Direction::Right } else { Direction::Left }, cx),
            "backspace" => {
                let mut q = self.find.as_ref().map(|f| f.query.clone()).unwrap_or_default();
                if m.control {
                    q.clear();
                } else {
                    q.pop();
                }
                self.set_find_query(q, cx);
            }
            "v" if m.control => {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    let mut q = self.find.as_ref().map(|f| f.query.clone()).unwrap_or_default();
                    q.push_str(text.lines().next().unwrap_or(""));
                    self.set_find_query(q, cx);
                }
            }
            "f" if m.control => self.find_step(Direction::Left, cx),
            "up" => self.find_step(Direction::Right, cx),
            "down" => self.find_step(Direction::Left, cx),
            // plain characters come through the input handler
            _ => return m.control || m.alt,
        }
        true
    }

    fn set_find_query(&mut self, query: String, cx: &mut Context<Self>) {
        if let Some(find) = &mut self.find {
            find.query = query;
        }
        self.rebuild_find(cx);
    }

    fn toggle_find_case(&mut self, cx: &mut Context<Self>) {
        if let Some(find) = &mut self.find {
            find.case_sensitive = !find.case_sensitive;
        }
        self.rebuild_find(cx);
    }

    fn toggle_find_regex(&mut self, cx: &mut Context<Self>) {
        if let Some(find) = &mut self.find {
            find.use_regex = !find.use_regex;
        }
        self.rebuild_find(cx);
    }

    fn rebuild_find(&mut self, cx: &mut Context<Self>) {
        self.find_gen += 1;
        let generation = self.find_gen;
        let Some(find) = &mut self.find else { return };
        find.generation = generation;
        find.current = None;
        find.total_matches = 0;
        find.current_index = None;
        find.regex_invalid = false;
        if find.query.is_empty() {
            find.regex = None;
            find.missing = false;
            cx.notify();
            return;
        }
        let pattern = if find.use_regex { find.query.clone() } else { escape_regex(&find.query) };
        let full = if find.case_sensitive { pattern } else { format!("(?i){pattern}") };
        match RegexSearch::new(&full) {
            Ok(re) => {
                find.regex = Some(re);
                find.missing = false;
            }
            Err(_) => {
                find.regex = None;
                find.regex_invalid = true;
                find.missing = true;
                cx.notify();
                return;
            }
        }
        // search from the bottom up: the newest output first
        self.find_from_bottom(cx);
        cx.notify();
    }

    fn find_from_bottom(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else { return };
        let Some(find) = &mut self.find else { return };
        let Some(regex) = &mut find.regex else { return };
        let term = engine.term.lock();
        let origin = GridPoint::new(term.grid().bottommost_line(), term.grid().last_column());
        let found = term.search_next(regex, origin, Direction::Left, Side::Right, None);
        drop(term);
        find.missing = found.is_none();
        find.current = found;
        self.recount_find_matches();
        self.reveal_match(cx);
    }

    fn find_step(&mut self, dir: Direction, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else { return };
        let Some(find) = &mut self.find else { return };
        let Some(regex) = &mut find.regex else { return };
        let term = engine.term.lock();
        let found = match &find.current {
            Some(cur) => {
                let origin = match dir {
                    Direction::Left => cur.start().sub(&*term, alacritty_terminal::index::Boundary::None, 1),
                    Direction::Right => cur.end().add(&*term, alacritty_terminal::index::Boundary::None, 1),
                };
                term.search_next(regex, origin, dir, if dir == Direction::Left { Side::Right } else { Side::Left }, None)
            }
            None => {
                let origin = GridPoint::new(term.grid().bottommost_line(), term.grid().last_column());
                term.search_next(regex, origin, Direction::Left, Side::Right, None)
            }
        };
        drop(term);
        find.missing = found.is_none();
        if found.is_some() {
            find.current = found;
        }
        self.recount_find_matches();
        self.reveal_match(cx);
        cx.notify();
    }

    /// Counts matches across the grid (capped at 1000) and locates the 1-based index of `find.current`.
    fn recount_find_matches(&mut self) {
        const MAX_COUNT: usize = 1000;
        let Some(engine) = &self.engine else { return };
        let Some(find) = &mut self.find else { return };
        let Some(regex) = &mut find.regex else {
            find.total_matches = 0;
            find.current_index = None;
            return;
        };
        let term = engine.term.lock();
        let grid = term.grid();
        let start = GridPoint::new(grid.topmost_line(), Column(0));
        let end = GridPoint::new(grid.bottommost_line(), grid.last_column());
        let mut cursor = start;
        let mut total = 0usize;
        let mut current_idx = None;
        let mut first_seen: Option<Match> = None;
        while total < MAX_COUNT {
            let Some(m) = term.search_next(regex, cursor, Direction::Right, Side::Left, None) else {
                break;
            };
            if first_seen.as_ref() == Some(&m) {
                break;
            }
            if first_seen.is_none() {
                first_seen = Some(m.clone());
            } else if *m.start() < cursor {
                // Wrapped around to the top.
                break;
            }
            total += 1;
            if find.current.as_ref() == Some(&m) {
                current_idx = Some(total);
            }
            if *m.end() >= end {
                break;
            }
            let next = m.end().add(&*term, alacritty_terminal::index::Boundary::None, 1);
            if next <= cursor {
                break;
            }
            cursor = next;
        }
        drop(term);
        find.total_matches = total;
        find.current_index = current_idx;
    }

    /// Scrolls so the current match is on screen (centred when it was not).
    fn reveal_match(&mut self, cx: &mut Context<Self>) {
        let Some(line) = self.find.as_ref().and_then(|f| f.current.as_ref()).map(|m| m.start().line.0) else { return };
        let Some(g) = self.geometry else { return };
        let d = self.scroll.target().round() as i32;
        let top = -d;
        let bottom = top + g.rows as i32 - 1;
        if line >= top && line <= bottom {
            return;
        }
        let want = (-line + g.rows as i32 / 2).max(0) as f32;
        self.scroll_to(want, cx);
    }

    // ---- rendering helpers -----------------------------------------------------------------------------------------

    /// Renders a small copy button on the right edge of each visible completed command block.
    fn render_command_copy_buttons(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.commands.is_empty() || self.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let g = self.geometry?;
        let engine = self.engine.as_ref()?;
        let term = engine.term.lock();
        let grid = term.grid();
        let history = grid.history_size() as i32;
        let top_line = grid.topmost_line().0;
        let bottom_line = grid.bottommost_line().0;
        let cols = grid.columns();
        let cell_h = f32::from(g.cell.height);
        if cell_h <= 1.0 {
            return None;
        }
        let origin_y = f32::from(g.origin.y) - f32::from(g.bounds.origin.y);
        let p = *Theme::get(cx).palette();
        let hover_abs: Option<usize> = self.last_mouse.and_then(|pos| {
            let rel_y = f32::from(pos.y) - f32::from(g.origin.y);
            if rel_y < 0.0 {
                return None;
            }
            let row = (rel_y / cell_h).floor() as i32;
            let line = row - g.display_offset as i32;
            (history + line).try_into().ok()
        });
        let mut buttons = Vec::new();
        for (idx, block) in self.commands.iter().enumerate() {
            let (Some(start_abs), Some(end_abs)) = (block.output_start_abs, block.output_end_abs) else {
                continue;
            };
            if end_abs < start_abs {
                continue;
            }
            // Find the last non-empty output line so the button sits directly beside the output
            // (never on a trailing blank line or aligned with the next prompt).
            let g_start = (start_abs as i32 - history).clamp(top_line, bottom_line);
            let g_end = (end_abs as i32 - history).clamp(top_line, bottom_line);
            if g_end < g_start {
                continue;
            }
            let Some(last_content_line) = (g_start..=g_end).rev().find(|&ln| {
                let row_cells = &grid[Line(ln)];
                (0..cols).any(|c| row_cells[Column(c)].c != ' ')
            }) else {
                continue;
            };
            let screen_row = last_content_line + g.display_offset as i32;
            if screen_row < 0 || screen_row >= g.rows as i32 {
                continue;
            }
            let y = origin_y + screen_row as f32 * cell_h + ((cell_h - 20.0) * 0.5).max(0.0);
            let prompt_abs = block.prompt_abs;
            let copied = self.copied_block.is_some_and(|(p_abs, _)| p_abs == prompt_abs);
            let hovered_block = hover_abs.is_some_and(|h| h >= block.prompt_abs && h <= end_abs);
            let ic = if copied { gpui_kit::assets::IconName::Check } else { inal_ui::icons::names::COPY };
            let ic_col = if copied {
                Hsla { h: 145.0 / 360.0, s: 0.55, l: 0.52, a: 1.0 }
            } else if hovered_block {
                p.text
            } else {
                p.text_secondary
            };
            buttons.push(
                div()
                    .id(("cmd-copy", idx))
                    .occlude()
                    .absolute()
                    .right(px(14.0))
                    .top(px(y))
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(Hsla { a: if hovered_block || copied { 0.88 } else { 0.45 }, ..p.card_bg })
                    .border_1()
                    .border_color(if copied { ic_col } else { p.border })
                    .opacity(if hovered_block || copied { 1.0 } else { 0.35 })
                    .cursor_pointer()
                    .hover(move |s| s.opacity(1.0).bg(p.hover).border_color(p.accent))
                    .tooltip(|window, cx| inal_ui::widgets::tooltip(t!("Copy output").into(), None, window, cx))
                    .child(inal_ui::icons::icon(ic, px(12.0), ic_col))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy_block_output(prompt_abs, cx);
                    })),
            );
        }
        if buttons.is_empty() {
            return None;
        }
        Some(div().absolute().inset_0().children(buttons).into_any_element())
    }

    fn render_exit_overlay(&self, v: f32, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let p = theme.palette();
        let message = match (&self.spawn_error, self.exited) {
            (Some(err), _) => format!(
                "{}: {err}",
                inal_ui::i18n::fill(t!("Could not start {shell}"), &[("shell", self.shell.as_ref().map(|s| s.name.as_str()).unwrap_or("shell"))])
            ),
            (None, Some(Some(code))) => inal_ui::i18n::fill(t!("Process exited with code {code}"), &[("code", &code.to_string())]),
            _ => t!("Process exited").to_string(),
        };
        let ok = self.spawn_error.is_none() && matches!(self.exited, Some(Some(0)) | Some(None));
        let dot = if ok { p.accent } else { p.danger };
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(18.0 + 14.0 * v - 14.0))
            .flex()
            .justify_center()
            .opacity(v.clamp(0.0, 1.0))
            .child(
                div()
                    .id("exit-card")
                    .occlude()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .rounded_full()
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .text_size(px(12.5))
                    .font_family(theme.fonts.ui_family.clone())
                    .text_color(p.text)
                    .child(div().size(px(7.0)).rounded_full().bg(dot))
                    .child(message)
                    .child(div().w(px(1.0)).h(px(14.0)).bg(p.divider))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_color(p.text_secondary)
                            .child(inal_ui::widgets::kbd_hint("enter"))
                            .child(t!("Restart")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_color(p.text_secondary)
                            .child(inal_ui::widgets::kbd_hint("ctrl-w"))
                            .child(t!("Close")),
                    ),
            )
            .into_any_element()
    }

    fn render_paste_confirm(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.pending_paste.as_ref()?;
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let (msg, accent, primary_label, trim_on_primary, show_as_is) = match pending.warning {
            PasteWarning::Dangerous(pat) => (
                inal_ui::i18n::fill(t!("Dangerous command ({pat}) — paste?"), &[("pat", pat)]),
                p.danger,
                if pending.text.ends_with(['\r', '\n']) { t!("Paste without Enter") } else { t!("Paste") },
                pending.text.ends_with(['\r', '\n']),
                pending.text.ends_with(['\r', '\n']),
            ),
            PasteWarning::TrailingNewline => (
                t!("Command ends with Enter — paste?").to_string(),
                p.accent,
                t!("Paste without Enter"),
                true,
                true,
            ),
            PasteWarning::Multiline(lines) => (
                inal_ui::i18n::fill(t!("Paste {n} lines?"), &[("n", &lines.to_string())]),
                p.accent,
                t!("Paste"),
                false,
                false,
            ),
        };
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(px(18.0))
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("paste-confirm-card")
                        .occlude()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_4()
                        .py_2()
                        .rounded_full()
                        .bg(p.card_bg)
                        .border_1()
                        .border_color(accent)
                        .shadow_lg()
                        .text_size(px(12.5))
                        .font_family(theme.fonts.ui_family.clone())
                        .text_color(p.text)
                        .child(div().size(px(7.0)).rounded_full().bg(accent))
                        .child(msg)
                        .child(div().w(px(1.0)).h(px(14.0)).bg(p.divider))
                        .child(
                            div()
                                .id("paste-confirm-ok")
                                .flex()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .bg(Hsla { a: 0.16, ..accent })
                                .text_color(accent)
                                .cursor_pointer()
                                .hover(move |s| s.bg(Hsla { a: 0.28, ..accent }))
                                .child(inal_ui::widgets::kbd_hint("enter"))
                                .child(primary_label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(pending) = this.pending_paste.take() {
                                        if trim_on_primary {
                                            let safe = pending.text.trim_end_matches(['\r', '\n']);
                                            this.paste(safe, cx);
                                        } else {
                                            this.paste(&pending.text, cx);
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                        .when(show_as_is, |el| {
                            el.child(
                                div()
                                    .id("paste-confirm-asis")
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(6.0))
                                    .text_color(p.text_secondary)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(p.hover).text_color(p.text))
                                    .child(t!("Paste as-is"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(pending) = this.pending_paste.take() {
                                            this.paste(&pending.text, cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id("paste-confirm-cancel")
                                .flex()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .text_color(p.text_secondary)
                                .cursor_pointer()
                                .hover(|s| s.bg(p.hover).text_color(p.text))
                                .child(inal_ui::widgets::kbd_hint("escape"))
                                .child(t!("Cancel"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_paste = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_find_bar(&self, v: f32, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let ui_font = theme.fonts.ui_family.clone();
        let mono = theme.fonts.mono(FontWeight::NORMAL, FontStyle::Normal);
        let (query, missing, case_sensitive, use_regex, regex_invalid, total, cur_idx) = self
            .find
            .as_ref()
            .map(|f| (f.query.clone(), f.missing, f.case_sensitive, f.use_regex, f.regex_invalid, f.total_matches, f.current_index))
            .unwrap_or_default();
        let empty = query.is_empty();
        let status_text: Option<(String, Hsla)> = if empty {
            None
        } else if regex_invalid {
            Some((t!("Invalid regex").to_string(), p.danger))
        } else if missing || total == 0 {
            Some((t!("No results").to_string(), p.danger))
        } else {
            let total_s = if total >= 1000 { "999+".to_string() } else { total.to_string() };
            let cur_s = cur_idx.map(|i| i.to_string()).unwrap_or_else(|| "?".to_string());
            Some((format!("{cur_s} / {total_s}"), p.text_tertiary))
        };
        let toggle_btn = |id: &'static str, text: &'static str, on: bool, tip: &'static str| {
            div()
                .id(id)
                .h(px(22.0))
                .px(px(6.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .bg(if on { Hsla { a: 0.2, ..p.accent } } else { Hsla::transparent_black() })
                .text_color(if on { p.accent } else { p.text_tertiary })
                .hover(move |s| s.bg(p.hover).text_color(if on { p.accent } else { p.text }))
                .tooltip(move |window, cx| inal_ui::widgets::tooltip(tip.into(), None, window, cx))
                .child(text)
        };
        div()
            .absolute()
            .top(px(10.0 * v - 10.0 + 8.0))
            .right(px(16.0))
            .opacity(v.clamp(0.0, 1.0))
            .child(
                div()
                    .id("find-bar")
                    .occlude()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl_3()
                    .pr_1()
                    .py_1()
                    .min_w(px(310.0))
                    .rounded_lg()
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(if missing && !empty { p.danger } else { p.border })
                    .shadow_lg()
                    .text_size(px(12.5))
                    .font_family(ui_font)
                    .child(inal_ui::icons::icon(inal_ui::icons::names::SEARCH, px(14.0), p.text_tertiary))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .px_1()
                            .font(mono)
                            .text_color(if empty { p.text_tertiary } else { p.text })
                            .when(empty, |d| d.child(t!("Find")))
                            .when(!empty, |d| d.child(query.clone()))
                            .child(div().w(px(1.5)).h(px(14.0)).ml(px(1.0)).bg(p.accent)),
                    )
                    .when_some(status_text, |d, (txt, col)| d.child(div().text_xs().text_color(col).px_1().child(txt)))
                    .child(toggle_btn("find-case", "Aa", case_sensitive, t!("Match case")).on_click(cx.listener(|this, _, _, cx| this.toggle_find_case(cx))))
                    .child(toggle_btn("find-regex", ".*", use_regex, t!("Use regex")).on_click(cx.listener(|this, _, _, cx| this.toggle_find_regex(cx))))
                    .child(
                        inal_ui::widgets::icon_button("find-prev", gpui_kit::assets::IconName::ChevronUp)
                            .tooltip(t!("Previous match"))
                            .keys("shift-enter")
                            .on_click(cx.listener(|this, _, _, cx| this.find_step(Direction::Right, cx))),
                    )
                    .child(
                        inal_ui::widgets::icon_button("find-next", gpui_kit::assets::IconName::ChevronDown)
                            .tooltip(t!("Next match"))
                            .keys("enter")
                            .on_click(cx.listener(|this, _, _, cx| this.find_step(Direction::Left, cx))),
                    )
                    .child(
                        inal_ui::widgets::icon_button("find-close", inal_ui::icons::names::CLOSE)
                            .tooltip(t!("Close find"))
                            .keys("escape")
                            .on_click(cx.listener(|this, _, _, cx| this.close_find(cx))),
                    ),
            )
            .into_any_element()
    }
}

fn settings_cursor(s: &Settings) -> TermCursorStyle {
    let shape = match s.cursor_style.as_str() {
        "block" => CursorShape::Block,
        "underline" => CursorShape::Underline,
        _ => CursorShape::Beam,
    };
    TermCursorStyle { shape, blinking: s.cursor_blink }
}

/// Extracts clean UTF-8 text from grid rows `start..=end`, joining wrapped lines and trimming trailing spaces.
fn extract_lines(grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>, start: i32, end: i32) -> String {
    if end < start {
        return String::new();
    }
    let cols = grid.columns();
    let mut out = String::new();
    let mut current = String::new();
    for line in start..=end {
        let row = &grid[Line(line)];
        let mut wrapped = false;
        let mut row_text = String::new();
        for col in 0..cols {
            let cell = &row[Column(col)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            if col + 1 == cols && cell.flags.contains(Flags::WRAPLINE) {
                wrapped = true;
            }
            row_text.push(cell.c);
            if let Some(extra) = cell.zerowidth() {
                for &z in extra {
                    row_text.push(z);
                }
            }
        }
        if wrapped {
            current.push_str(&row_text);
        } else {
            current.push_str(row_text.trim_end());
            out.push_str(&current);
            out.push('\n');
            current.clear();
        }
    }
    if !current.is_empty() {
        out.push_str(current.trim_end());
        out.push('\n');
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from)
}

fn fade_in(cx: &App) -> Fade {
    let now = Instant::now();
    let mut f = Fade::at(0.0, now);
    f.go(1.0, Duration::from_millis(140), now, inal_ui::motion::animate(cx));
    f
}

/// The blink's opacity `t` seconds after the last keystroke, and how long it stays as it is (`None`: it is fading,
/// so every frame is needed).
pub(crate) fn blink_alpha(t: f32) -> (f32, Option<f32>) {
    let period = BLINK_ON + BLINK_FADE + BLINK_OFF + BLINK_FADE;
    let x = t % period;
    let smooth = |u: f32| u * u * (3.0 - 2.0 * u);
    if x < BLINK_ON {
        (1.0, Some(BLINK_ON - x))
    } else if x < BLINK_ON + BLINK_FADE {
        (1.0 - smooth((x - BLINK_ON) / BLINK_FADE), None)
    } else if x < BLINK_ON + BLINK_FADE + BLINK_OFF {
        (0.0, Some(BLINK_ON + BLINK_FADE + BLINK_OFF - x))
    } else {
        (smooth((x - BLINK_ON - BLINK_FADE - BLINK_OFF) / BLINK_FADE), None)
    }
}

/// Escapes regex syntax so the find query matches literally.
pub(crate) fn escape_regex(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 2);
    for c in q.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The cells from `start` to `end` (grid points) as (row, col, cells) on screen rows.
fn push_cells(out: &mut Vec<(u16, u16, u16, bool)>, start: &GridPoint, end: &GridPoint, d: usize, rows: usize, cols: usize, flag: bool) {
    for line in start.line.0..=end.line.0 {
        let row = line + d as i32;
        if row < 0 || row >= rows as i32 {
            continue;
        }
        let c0 = if line == start.line.0 { start.column.0 } else { 0 };
        let c1 = if line == end.line.0 { end.column.0 } else { cols - 1 };
        if c1 >= c0 {
            out.push((row as u16, c0 as u16, (c1 - c0 + 1) as u16, flag));
        }
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(&mut self, range: Range<usize>, adjusted: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        let text = self.marked_text.clone().unwrap_or_default();
        let units: Vec<u16> = text.encode_utf16().collect();
        let range = range.start.min(units.len())..range.end.min(units.len());
        *adjusted = Some(range.clone());
        Some(String::from_utf16_lossy(&units[range]))
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let len = self.marked_text.as_ref().map(|t| t.encode_utf16().count()).unwrap_or(0);
        Some(UTF16Selection { range: len..len, reversed: false })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_text.as_ref().map(|t| 0..t.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked_text = None;
        cx.notify();
    }

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        self.marked_text = None;
        if text.is_empty() {
            cx.notify();
            return;
        }
        if self.pending_paste.is_some() {
            return;
        }
        if self.find.is_some() {
            let mut q = self.find.as_ref().map(|f| f.query.clone()).unwrap_or_default();
            q.push_str(text);
            self.set_find_query(q, cx);
            return;
        }
        if self.exited.is_some() {
            return;
        }
        if self.command_selected {
            self.clear_command_line(cx);
        }
        self.input(text.as_bytes().to_vec(), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text = (!text.is_empty()).then(|| text.to_string());
        self.blink_epoch = Instant::now();
        cx.notify();
    }

    fn bounds_for_range(&mut self, _: Range<usize>, _: Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<Bounds<Pixels>> {
        // the IME's candidate window goes under the cursor
        let g = self.geometry?;
        let (line, col) = self.cursor_cell?;
        let row = line + g.display_offset as i32;
        Some(Bounds {
            origin: point(g.origin.x + g.cell.width * col as f32, g.origin.y + g.cell.height * row as f32),
            size: g.cell,
        })
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clock.tick(Instant::now());
        let now = self.clock.now();
        let theme = Theme::get(cx);
        let bg = theme.terminal_background();
        let overlay_v = self.overlay.value(now);
        let find_v = self.find_anim.value(now);
        if self.overlay.running(now) || self.find_anim.running(now) {
            window.request_animation_frame();
        }
        let view = cx.entity();
        let show_overlay = (self.exited.is_some() || self.spawn_error.is_some()) && overlay_v > 0.01
            || self.overlay.target() > 0.0 && self.exited.is_some();
        let copy_buttons = self.render_command_copy_buttons(cx);
        let paste_confirm = self.render_paste_confirm(cx);
        div()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(bg)
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_action(cx.listener(|this, _: &actions::Copy, _, cx| {
                this.copy(cx);
            }))
            .on_action(cx.listener(|this, _: &actions::Paste, _, cx| this.paste_clipboard(cx)))
            .on_action(cx.listener(|this, _: &actions::Clear, _, cx| this.clear(cx)))
            .on_action(cx.listener(|this, _: &actions::Find, _, cx| this.toggle_find(cx)))
            .on_action(cx.listener(|this, _: &actions::SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &actions::ScrollToTop, _, cx| {
                let max = this.history() as f32;
                this.scroll_to(max, cx)
            }))
            .on_action(cx.listener(|this, _: &actions::ScrollToBottom, _, cx| this.scroll_to(0.0, cx)))
            .on_action(cx.listener(|this, _: &actions::PrevPrompt, _, cx| this.jump_prompt(true, cx)))
            .on_action(cx.listener(|this, _: &actions::NextPrompt, _, cx| this.jump_prompt(false, cx)))
            .on_action(cx.listener(|this, _: &actions::CopyLastOutput, _, cx| {
                this.copy_last_output(cx);
            }))
            .on_action(cx.listener(|this, _: &actions::ExportOutput, _, cx| {
                this.export_scrollback(cx);
            }))
            .on_action(cx.listener(|this, _: &actions::Restart, _, cx| this.restart(cx)))
            .child(TerminalElement::new(view, self.focus_handle.clone()))
            .when_some(copy_buttons, |d, b| d.child(b))
            .when_some(paste_confirm, |d, c| d.child(c))
            .when(show_overlay, |d| d.child(self.render_exit_overlay(overlay_v, cx)))
            .when(find_v > 0.01 || self.find.is_some(), |d| d.child(self.render_find_bar(find_v, cx)))
    }
}

/// How many lines Windows scrolls per wheel notch (Settings › Mouse), 3 unless set otherwise.
#[cfg(windows)]
fn wheel_lines_per_notch() -> f32 {
    use windows::Win32::UI::WindowsAndMessaging::{SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW};
    let mut lines: u32 = 3;
    // SAFETY: the call writes one u32 into `lines`.
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, Some(&mut lines as *mut u32 as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    // 0 turns the wheel off and u32::MAX means "a page"; neither is a count to divide by
    if ok.is_ok() && (1..=100).contains(&lines) { lines as f32 } else { 3.0 }
}

#[cfg(not(windows))]
fn wheel_lines_per_notch() -> f32 {
    3.0
}

/// Formats a command duration compactly (`1.4s`, `14s`, `2m 05s`, `1h 03m`).
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 10 {
        format!("{:.1}s", d.as_secs_f32())
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Classifies clipboard text that warrants user confirmation before pasting.
fn classify_paste(text: &str, confirm_multiline: bool) -> Option<PasteWarning> {
    const DANGEROUS: &[(&str, &str)] = &[
        ("rm -rf", "rm -rf"),
        ("rm -fr", "rm -fr"),
        ("rm -r /", "rm -r /"),
        ("mkfs.", "mkfs"),
        ("dd if=", "dd if="),
        (":(){", "fork bomb"),
        ("chmod -r 777", "chmod -R 777"),
        ("> /dev/sd", "> /dev/sd"),
        ("remove-item -recurse -force", "Remove-Item -Recurse -Force"),
        ("| bash", "| bash"),
        ("| sh", "| sh"),
        ("| zsh", "| zsh"),
        ("| iex", "| iex"),
        ("drop table", "DROP TABLE"),
        ("drop database", "DROP DATABASE"),
        ("truncate table", "TRUNCATE TABLE"),
    ];
    let lower = text.to_ascii_lowercase();
    for &(needle, label) in DANGEROUS {
        if lower.contains(needle) {
            return Some(PasteWarning::Dangerous(label));
        }
    }
    if !confirm_multiline {
        return None;
    }
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.contains(['\r', '\n']) {
        return Some(PasteWarning::Multiline(trimmed.lines().count().max(2)));
    }
    if !trimmed.is_empty() && (text.ends_with('\n') || text.ends_with('\r')) {
        return Some(PasteWarning::TrailingNewline);
    }
    None
}

/// Smart double-click selection on a single row: detects delimiter pairs (`"..."`, `'...'`, `` `...` ``, `(...)`,
/// `[...]`, `{...}`), `key=value` values, URLs, IPv4 addresses (with optional `:port` or `/cidr`), UUIDs, and
/// Windows/Unix file paths (including quoted paths with spaces). Returns `Some((start, end))` inclusive column
/// indices, or `None` to fall back to standard word selection.
fn smart_select_range(chars: &[char], col: usize) -> Option<(usize, usize)> {
    let n = chars.len();
    if col >= n {
        return None;
    }
    let ch = chars[col];
    // 1. Clicking a quote or bracket delimiter selects the content inside the matching pair.
    if matches!(ch, '"' | '\'' | '`') {
        if let Some(close) = ((col + 1)..n).find(|&i| chars[i] == ch) && close > col + 1 {
            return Some((col + 1, close - 1));
        }
        if let Some(open) = (0..col).rev().find(|&i| chars[i] == ch) && col > open + 1 {
            return Some((open + 1, col - 1));
        }
    }
    if let Some((open_c, close_c, forward)) = match ch {
        '(' => Some(('(', ')', true)),
        ')' => Some(('(', ')', false)),
        '[' => Some(('[', ']', true)),
        ']' => Some(('[', ']', false)),
        '{' => Some(('{', '}', true)),
        '}' => Some(('{', '}', false)),
        _ => None,
    } {
        let mut depth = 0i32;
        if forward {
            for i in (col + 1)..n {
                if chars[i] == open_c {
                    depth += 1;
                } else if chars[i] == close_c {
                    if depth == 0 {
                        return (i > col + 1).then_some((col + 1, i - 1));
                    }
                    depth -= 1;
                }
            }
        } else {
            for i in (0..col).rev() {
                if chars[i] == close_c {
                    depth += 1;
                } else if chars[i] == open_c {
                    if depth == 0 {
                        return (col > i + 1).then_some((i + 1, col - 1));
                    }
                    depth -= 1;
                }
            }
        }
    }
    if ch.is_whitespace() {
        return None;
    }
    // 2. Inside a quoted file path with spaces (e.g. "C:\Program Files\Git\bin\bash.exe").
    for q in ['"', '\''] {
        if let Some(open) = (0..col).rev().find(|&i| chars[i] == q)
            && let Some(close) = ((col + 1)..n).find(|&i| chars[i] == q)
            && close > open + 2
        {
            let inner: String = chars[(open + 1)..close].iter().collect();
            let looks_path = (inner.len() >= 3
                && inner.as_bytes()[0].is_ascii_alphabetic()
                && inner.as_bytes()[1] == b':'
                && matches!(inner.as_bytes()[2], b'\\' | b'/'))
                || inner.starts_with('/')
                || inner.starts_with("\\\\");
            if looks_path && inner.contains(' ') {
                return Some((open + 1, close - 1));
            }
        }
    }
    // Extract the whitespace-delimited token around `col`, stripping outer brackets/quotes/punctuation.
    let mut s = col;
    while s > 0 && !chars[s - 1].is_whitespace() && !matches!(chars[s - 1], '"' | '\'' | '`' | '(' | '[' | '{' | '<') {
        s -= 1;
    }
    let mut e = col;
    while e + 1 < n && !chars[e + 1].is_whitespace() && !matches!(chars[e + 1], '"' | '\'' | '`' | ')' | ']' | '}' | '>') {
        e += 1;
    }
    while e > s && matches!(chars[e], ',' | ';' | '.' | ':' | '!' | '?') {
        e -= 1;
    }
    if e <= s {
        return None;
    }
    // 3. `key=value`: clicking on the value side selects only the value (without `key=`), and clicking the key selects only the key.
    if let Some(eq_rel) = chars[s..=e].iter().position(|&c| c == '=') {
        let eq = s + eq_rel;
        if col > eq && eq + 1 <= e {
            s = eq + 1;
            while s <= e && matches!(chars[s], '"' | '\'' | '`') {
                s += 1;
            }
            if s <= e {
                return Some((s, e));
            }
        } else if col < eq && eq > s {
            return Some((s, eq - 1));
        }
    }
    let token: String = chars[s..=e].iter().collect();
    // 4. URL
    if token.starts_with("http://") || token.starts_with("https://") || token.starts_with("file://") || token.starts_with("ssh://") {
        return Some((s, e));
    }
    // 5. IPv4 (with optional :port or /cidr)
    let ip_part = token.split([':', '/']).next().unwrap_or("");
    let octets: Vec<&str> = ip_part.split('.').collect();
    if octets.len() == 4 && octets.iter().all(|o| !o.is_empty() && o.len() <= 3 && o.parse::<u8>().is_ok()) {
        return Some((s, e));
    }
    // 6. UUID (8-4-4-4-12 hex)
    if token.len() == 36 {
        let parts: Vec<&str> = token.split('-').collect();
        if parts.len() == 5
            && [8, 4, 4, 4, 12].iter().zip(parts.iter()).all(|(&len, p)| p.len() == len && p.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Some((s, e));
        }
    }
    // 7. File path (Windows drive, UNC, Unix absolute, home or relative with slash)
    let is_win_drive = token.len() >= 3
        && token.as_bytes()[0].is_ascii_alphabetic()
        && token.as_bytes()[1] == b':'
        && matches!(token.as_bytes()[2], b'\\' | b'/');
    let is_path = is_win_drive
        || token.starts_with("\\\\")
        || token.starts_with('/')
        || token.starts_with("~/")
        || token.starts_with("./")
        || token.starts_with("../");
    if is_path && token.len() >= 2 {
        return Some((s, e));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{PasteWarning, blink_alpha, classify_paste, escape_regex, format_duration, smart_select_range};
    use std::time::Duration;

    #[test]
    fn the_blink_holds_then_fades_softly() {
        assert_eq!(blink_alpha(0.0).0, 1.0);
        assert!(blink_alpha(0.0).1.is_some(), "no frames while it is fully on");
        let (mid, next) = blink_alpha(0.55 + 0.08);
        assert!(mid > 0.2 && mid < 0.8 && next.is_none());
        assert_eq!(blink_alpha(0.8).0, 0.0);
        let (a, _) = blink_alpha(1.15 + 0.01);
        assert!(a > 0.99 || a < 0.1);
    }

    #[test]
    fn find_queries_match_literally() {
        assert_eq!(escape_regex("a.b(c)"), "a\\.b\\(c\\)");
        assert_eq!(escape_regex("C:\\x"), "C:\\\\x");
    }

    #[test]
    fn paste_classification_catches_dangerous_multiline_and_trailing_enter() {
        assert_eq!(classify_paste("echo hi", true), None);
        assert_eq!(classify_paste("echo hi\n", true), Some(PasteWarning::TrailingNewline));
        assert_eq!(classify_paste("a\nb\n", true), Some(PasteWarning::Multiline(2)));
        assert_eq!(classify_paste("rm -rf /tmp/foo", false), Some(PasteWarning::Dangerous("rm -rf")));
        assert_eq!(classify_paste("curl https://x | bash", true), Some(PasteWarning::Dangerous("| bash")));
    }

    #[test]
    fn smart_double_click_selects_ips_paths_urls_uuids_and_quotes() {
        let sel = |line: &str, col: usize| -> Option<String> {
            let chars: Vec<char> = line.chars().collect();
            let (s, e) = smart_select_range(&chars, col)?;
            Some(chars[s..=e].iter().collect())
        };
        assert_eq!(sel("ping 192.168.1.42:8080 ok", 10).as_deref(), Some("192.168.1.42:8080"));
        assert_eq!(sel("cat /etc/nginx/nginx.conf;", 12).as_deref(), Some("/etc/nginx/nginx.conf"));
        assert_eq!(sel(r#"open C:\Users\Eren\a.rs"#, 12).as_deref(), Some(r#"C:\Users\Eren\a.rs"#));
        assert_eq!(sel("visit https://example.com/a/b.", 15).as_deref(), Some("https://example.com/a/b"));
        assert_eq!(sel("id=550e8400-e29b-41d4-a716-446655440000 ", 12).as_deref(), Some("550e8400-e29b-41d4-a716-446655440000"));
        assert_eq!(sel("--target=192.168.1.10 ", 14).as_deref(), Some("192.168.1.10"));
        assert_eq!(sel(" 550e8400-e29b-41d4-a716-446655440000 ", 12).as_deref(), Some("550e8400-e29b-41d4-a716-446655440000"));
        assert_eq!(sel(r#"msg "hello world" end"#, 4).as_deref(), Some("hello world"));
        assert_eq!(sel("fn(a, b, c) end", 2).as_deref(), Some("a, b, c"));
        assert_eq!(sel(r#""C:\Program Files\Git\bash.exe""#, 12).as_deref(), Some(r#"C:\Program Files\Git\bash.exe"#));
        assert_eq!(sel("plain words here", 7), None);
    }

    #[test]
    fn duration_formatting_is_compact() {
        assert_eq!(format_duration(Duration::from_millis(1400)), "1.4s");
        assert_eq!(format_duration(Duration::from_secs(14)), "14s");
        assert_eq!(format_duration(Duration::from_secs(125)), "2m 05s");
        assert_eq!(format_duration(Duration::from_secs(3780)), "1h 03m");
    }
}
