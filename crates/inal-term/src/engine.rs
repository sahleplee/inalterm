//! The terminal engine: alacritty_terminal's `Term` and parser, fed from the PTY on a background thread. On Windows
//! inalterm drives ConPTY itself (see `conpty`); elsewhere alacritty's PTY event loop does it. Everything the engine
//! reports, and every folder the shell reports, comes to the view through one channel.

use std::borrow::Cow;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Osc52, Term};
use alacritty_terminal::vte::ansi::CursorStyle;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

#[cfg(windows)]
pub use self::win::Io;
#[cfg(not(windows))]
pub use self::unix::Io;

/// What the engine tells the view.
pub enum EngineEvent {
    Term(Event),
    /// The shell reported its working folder (OSC 7 / OSC 9;9).
    Cwd(PathBuf),
    /// A Unix path reported by a WSL shell (e.g. `/home/kali/ctf`).
    LinuxCwd(String),
    /// OSC 9 / OSC 777 / OSC 99 notification.
    Notify { title: String, body: String },
    /// OSC 9;4 progress bar report.
    Progress(crate::osc::ProgressState),
    /// OSC 7501 program status report.
    Status(crate::status::Report),
    /// OSC 133;A/B/C/D shell integration mark with the exact absolute grid line and column at parse time.
    Shell { mark: crate::osc::ShellMark, abs_line: usize, col: usize },
    /// CSI 2 J / 3 J cleared the screen or scrollback.
    ClearScreen,
}

/// What the view and the PTY reader share.
#[derive(Default)]
pub struct Shared {
    /// ConPTY asked for win32-input-mode (`CSI ? 9001 h`).
    pub win32_input: AtomicBool,
    /// The theme's terminal colours, for answering colour queries (OSC 4/10/11/12) off the UI thread.
    pub theme: Mutex<Option<inal_ui::TerminalColors>>,
    /// A cell's size in pixels, for size queries.
    pub cell_px: Mutex<(u16, u16)>,
    /// Replies to queries the parser met, in order, written after the chunk is parsed.
    replies: Mutex<Vec<Event>>,
    /// A wakeup is on its way to the view: no second one until the view took it (one repaint per batch of output).
    pub wake_pending: AtomicBool,
    /// Incremented every time the PTY thread advances the terminal grid, so the view never misses a repaint.
    pub dirty_gen: AtomicU64,
}

/// Sends the terminal's events to the view; cloned into the `Term` and the PTY loop. With `Shared` (Windows), replies
/// to queries (`PtyWrite`, colour and size requests) are kept for the PTY reader, which writes them straight to the
/// shell: no round trip through the UI thread (a program waiting for its DA1 answer is not held up by a busy frame).
#[derive(Clone)]
pub struct Listener(UnboundedSender<EngineEvent>, Option<Arc<Shared>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Some(shared) = &self.1 {
            if matches!(event, Event::PtyWrite(_) | Event::ColorRequest(..) | Event::TextAreaSizeRequest(_)) {
                shared.replies.lock().unwrap().push(event);
                return;
            }
            if matches!(event, Event::Wakeup) && shared.wake_pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
        }
        let _ = self.0.unbounded_send(EngineEvent::Term(event));
    }
}

/// The answer to XTVERSION (`CSI > q`): `DCS > | name version ST`.
pub fn xtversion() -> String {
    format!("\x1bP>|inalterm {}\x1b\\", env!("CARGO_PKG_VERSION"))
}

/// The terminal's options: scrollback, cursor, the kitty keyboard protocol on, OSC 52 copy only (never read).
pub fn config(scrollback: usize, cursor: CursorStyle) -> Config {
    Config { scrolling_history: scrollback, default_cursor_style: cursor, kitty_keyboard: true, osc52: Osc52::OnlyCopy, ..Config::default() }
}

/// The grid's size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// How the engine starts.
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Set on top of the base environment, in order (later wins).
    pub env: Vec<(String, String)>,
    pub scrollback: usize,
    pub cursor: CursorStyle,
}

pub struct Engine {
    pub term: Arc<FairMutex<Term<Listener>>>,
    pub shared: Arc<Shared>,
    io: Io,
    size: GridSize,
}

impl Engine {
    /// Starts the shell in a PTY of `size` cells (`cell_px` is a cell's size in pixels, for programs that ask).
    pub fn spawn(
        launch: &Launch,
        size: GridSize,
        cell_px: (u16, u16),
        theme: Option<inal_ui::TerminalColors>,
    ) -> io::Result<(Engine, UnboundedReceiver<EngineEvent>)> {
        let (tx, rx) = unbounded();
        let shared = Arc::new(Shared { theme: Mutex::new(theme), cell_px: Mutex::new(cell_px), ..Default::default() });
        let listener = Listener(tx.clone(), cfg!(windows).then(|| shared.clone()));
        let config = config(launch.scrollback, launch.cursor);
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let io = Io::spawn(launch, size, cell_px, term.clone(), listener, tx, shared.clone())?;
        Ok((Engine { term, shared, io, size }, rx))
    }

    /// Bytes for the shell (typed keys, a paste, a reply to a query).
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.io.write(bytes);
        }
    }

    pub fn size(&self) -> GridSize {
        self.size
    }

    /// New size: the grid reflows and the PTY is told.
    pub fn resize(&mut self, size: GridSize, cell_px: (u16, u16)) {
        if size == self.size {
            return;
        }
        self.size = size;
        *self.shared.cell_px.lock().unwrap() = cell_px;
        self.term.lock().resize(size);
        self.io.resize(window_size(size, cell_px));
    }

    /// Returns the name of the active foreground child process under the shell, if any.
    pub fn foreground_process(&self) -> Option<String> {
        self.io.foreground_process()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.io.shutdown();
    }
}

pub fn window_size(size: GridSize, cell_px: (u16, u16)) -> WindowSize {
    WindowSize {
        num_lines: size.rows.min(u16::MAX as usize) as u16,
        num_cols: size.cols.min(u16::MAX as usize) as u16,
        cell_width: cell_px.0.max(1),
        cell_height: cell_px.1.max(1),
    }
}

#[cfg(windows)]
mod win {
    use std::borrow::Cow;
    use std::io;
    use std::os::windows::process::ExitStatusExt;
    use std::sync::Arc;
    use std::sync::mpsc::{Sender, channel};
    use std::time::Instant;

    use alacritty_terminal::event::{Event, EventListener, WindowSize};
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::sync::FairMutex;
    use alacritty_terminal::term::Term;
    use alacritty_terminal::vte::ansi::Processor;
    use futures::channel::mpsc::UnboundedSender;
    use windows::Win32::Foundation::{ERROR_IO_PENDING, STILL_ACTIVE, WAIT_TIMEOUT};
    use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
    use windows::Win32::System::IO::{GetOverlappedResultEx, OVERLAPPED};
    use windows::Win32::System::Threading::{CreateEventW, GetExitCodeProcess, INFINITE, WaitForSingleObject};

    use super::{EngineEvent, GridSize, Launch, Listener, Shared};
    use crate::conpty::{self, Console, Owned};
    use crate::osc::{Found, OscScanner};

    /// Bytes read from ConPTY at a time.
    const READ_SIZE: usize = 256 * 1024;

    pub struct Io {
        console: Console,
        input: Sender<Cow<'static, [u8]>>,
        pid: u32,
    }

    impl Io {
        pub fn spawn(
            launch: &Launch,
            size: GridSize,
            _cell_px: (u16, u16),
            term: Arc<FairMutex<Term<Listener>>>,
            listener: Listener,
            tx: UnboundedSender<EngineEvent>,
            shared: Arc<Shared>,
        ) -> io::Result<Io> {
            let vars = crate::env::child_env(crate::env::user_environment(), std::env::vars_os(), &launch.env);
            let block = crate::env::to_block(&vars);
            let cmdline = conpty::command_line(&launch.program, &launch.args);
            let cols = size.cols.min(i16::MAX as usize) as u16;
            let rows = size.rows.min(i16::MAX as usize) as u16;
            let spawned = conpty::spawn(&cmdline, launch.cwd.as_deref(), &block, cols, rows, conpty::api().flags())?;
            let process = Arc::new(spawned.process);

            // writer: blocking writes off the UI thread (a big paste can wait on ConPTY)
            let (in_tx, in_rx) = channel::<Cow<'static, [u8]>>();
            let input = spawned.input;
            std::thread::Builder::new().name("inalterm-pty-write".into()).spawn(move || {
                let input = input;
                // development aid: with `INALTERM_PTY_LOG=<file>`, what is written goes to `<file>.in`
                let mut log = std::env::var_os("INALTERM_PTY_LOG").and_then(|p| {
                    let mut p = p;
                    p.push(".in");
                    std::fs::OpenOptions::new().append(true).create(true).open(p).ok()
                });
                for bytes in in_rx {
                    if let Some(f) = &mut log {
                        let _ = std::io::Write::write_all(f, &bytes);
                    }
                    let mut rest: &[u8] = &bytes;
                    while !rest.is_empty() {
                        let mut n = 0u32;
                        if unsafe { WriteFile(input.0, Some(rest), Some(&mut n), None) }.is_err() || n == 0 {
                            return;
                        }
                        rest = &rest[n as usize..];
                    }
                }
            })?;

            // exit watcher: once the child ends, close the pseudoconsole so its output pipe ends after the last bytes
            let console = spawned.console.clone();
            let p = process.clone();
            std::thread::Builder::new().name("inalterm-pty-wait".into()).spawn(move || {
                unsafe { WaitForSingleObject(p.0, INFINITE) };
                console.close();
            })?;

            let output = spawned.output;
            let reader_term = term.clone();
            let replies = in_tx.clone();
            std::thread::Builder::new()
                .name("inalterm-pty-read".into())
                .spawn(move || read_loop(output, process, reader_term, listener, tx, shared, replies))?;

            let pid = spawned.pid;
            Ok(Io { console: spawned.console, input: in_tx, pid })
        }

        pub fn foreground_process(&self) -> Option<String> {
            conpty::foreground_child_name(self.pid)
        }

        pub fn write(&self, bytes: Cow<'static, [u8]>) {
            let _ = self.input.send(bytes);
        }

        pub fn resize(&self, size: WindowSize) {
            self.console.resize(size.num_cols, size.num_lines);
        }

        pub fn shutdown(&self) {
            // closing can wait for the output to be read: not on the UI thread
            let console = self.console.clone();
            let _ = std::thread::Builder::new().name("inalterm-pty-close".into()).spawn(move || console.close());
        }
    }

    /// Whether a chunk changed what is on screen: not when a synchronized update holds all of it, nor when all it did
    /// outside one was to start one (`CSI ? 2026 h`, which the parser does not keep in its buffer).
    pub(super) fn shows_something(len: usize, held_before: usize, held_after: usize) -> bool {
        const BSU: usize = b"\x1b[?2026h".len();
        if held_after == 0 {
            return len > 0;
        }
        // bytes the update took from this chunk (a new update may have started after one ended)
        let taken = if held_after >= held_before { held_after - held_before } else { held_after };
        len.saturating_sub(taken) > BSU
    }

    /// Writes the replies the parser asked for, in order (a DA1 answer after the colour answer before it).
    pub(super) fn send_replies(term: &Term<Listener>, shared: &Shared, input: &Sender<Cow<'static, [u8]>>) {
        let replies = std::mem::take(&mut *shared.replies.lock().unwrap());
        if replies.is_empty() {
            return;
        }
        let theme = *shared.theme.lock().unwrap();
        for r in replies {
            let text = match r {
                Event::PtyWrite(t) => t,
                Event::ColorRequest(index, format) => {
                    let Some(theme) = theme else { continue };
                    format(crate::colors::hsla_to_rgb(crate::colors::palette_color(index, term.colors(), &theme)))
                }
                Event::TextAreaSizeRequest(format) => {
                    let size = GridSize { cols: term.columns(), rows: term.screen_lines() };
                    format(super::window_size(size, *shared.cell_px.lock().unwrap()))
                }
                _ => continue,
            };
            let _ = input.send(Cow::Owned(text.into_bytes()));
        }
    }

    /// Reads ConPTY's output into the parser until the pipe ends. The read is overlapped so a synchronized update the
    /// program never ends is still shown when its timeout passes.
    fn read_loop(
        output: Owned,
        process: Arc<Owned>,
        term: Arc<FairMutex<Term<Listener>>>,
        listener: Listener,
        tx: UnboundedSender<EngineEvent>,
        shared: Arc<Shared>,
        input: Sender<Cow<'static, [u8]>>,
    ) {
        let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else { return };
        let event = Owned(event);
        let mut buf = vec![0u8; READ_SIZE];
        let mut parser: Processor = Processor::new();
        let mut scanner = OscScanner::new();
        let mut ov = OVERLAPPED { hEvent: event.0, ..Default::default() };
        let mut pending = false;
        // development aid: `INALTERM_PTY_LOG=<file>` appends everything ConPTY sends
        let stats = log::log_enabled!(target: "inal_term::pty", log::Level::Debug);
        let (mut st_since, mut st_bytes, mut st_reads, mut st_parse, mut st_wait) =
            (Instant::now(), 0usize, 0u32, std::time::Duration::ZERO, std::time::Duration::ZERO);
        let mut raw_log = std::env::var_os("INALTERM_PTY_LOG")
            .and_then(|p| std::fs::OpenOptions::new().append(true).create(true).open(p).ok());
        loop {
            if !pending {
                ov = OVERLAPPED { hEvent: event.0, ..Default::default() };
                match unsafe { ReadFile(output.0, Some(&mut buf), None, Some(&mut ov)) } {
                    Ok(()) => {}
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                    Err(_) => break,
                }
                pending = true;
            }
            let wait = match parser.sync_timeout().sync_timeout() {
                // Cap synchronized-update wait at 60 ms so a program that forgets to send CSI ? 2026 l
                // (or pauses mid-frame) never freezes typed characters on screen.
                Some(at) => at.saturating_duration_since(Instant::now()).as_millis().min(60) as u32,
                None => INFINITE,
            };
            let mut n = 0u32;
            match unsafe { GetOverlappedResultEx(output.0, &ov, &mut n, wait, false) } {
                Ok(()) => {
                    pending = false;
                    let chunk = &buf[..n as usize];
                    if chunk.is_empty() {
                        continue;
                    }
                    if let Some(f) = &mut raw_log {
                        let _ = std::io::Write::write_all(f, chunk);
                    }
                    let mut shell_marks: Vec<(usize, crate::osc::ShellMark)> = Vec::new();
                    scanner.feed_with_offset(chunk, |found, end_pos| match found {
                        Found::Cwd(path) => {
                            let _ = tx.unbounded_send(EngineEvent::Cwd(path));
                        }
                        Found::LinuxCwd(path) => {
                            let _ = tx.unbounded_send(EngineEvent::LinuxCwd(path));
                        }
                        Found::Notify { title, body } => {
                            let _ = tx.unbounded_send(EngineEvent::Notify { title, body });
                        }
                        Found::Progress(p) => {
                            let _ = tx.unbounded_send(EngineEvent::Progress(p));
                        }
                        Found::Status(r) => {
                            let _ = tx.unbounded_send(EngineEvent::Status(r));
                        }
                        Found::Shell(m) => {
                            shell_marks.push((end_pos, m));
                        }
                        Found::ClearScreen => {
                            let _ = tx.unbounded_send(EngineEvent::ClearScreen);
                        }
                        Found::Win32Input(on) => shared.win32_input.store(on, std::sync::atomic::Ordering::Relaxed),
                        // answered before the parser's replies of this chunk: a program sends these before its DA1
                        Found::XtVersion => {
                            let _ = input.send(Cow::Owned(super::xtversion().into_bytes()));
                        }
                        Found::StatusQuery => {
                            let _ = input.send(Cow::Borrowed(crate::status::QUERY_REPLY.as_bytes()));
                        }
                    });
                    let held_before = parser.sync_bytes_count();
                    let asked = Instant::now();
                    let mut t = term.lock();
                    let got = Instant::now();
                    if shell_marks.is_empty() {
                        parser.advance(&mut *t, chunk);
                    } else {
                        let mut pos = 0;
                        for (end_pos, mark) in shell_marks {
                            if end_pos > pos {
                                parser.advance(&mut *t, &chunk[pos..end_pos]);
                                pos = end_pos;
                            }
                            let grid = t.grid();
                            let abs_line = (grid.history_size() as i32 + grid.cursor.point.line.0).max(0) as usize;
                            let col = grid.cursor.point.column.0;
                            let _ = tx.unbounded_send(EngineEvent::Shell { mark, abs_line, col });
                        }
                        if pos < chunk.len() {
                            parser.advance(&mut *t, &chunk[pos..]);
                        }
                    }
                    send_replies(&t, &shared, &input);
                    shared.dirty_gen.fetch_add(1, std::sync::atomic::Ordering::Release);
                    drop(t);
                    let held = parser.sync_bytes_count();
                    if stats {
                        st_bytes += chunk.len();
                        st_reads += 1;
                        st_wait += got - asked;
                        st_parse += got.elapsed();
                        if st_since.elapsed().as_secs() >= 2 {
                            log::debug!(
                                target: "inal_term::pty",
                                "{:.1} MB in {st_reads} reads over {:.1}s: parse {:.0} ms, waiting for the lock {:.0} ms",
                                st_bytes as f64 / 1e6,
                                st_since.elapsed().as_secs_f64(),
                                st_parse.as_secs_f64() * 1000.0,
                                st_wait.as_secs_f64() * 1000.0
                            );
                            (st_since, st_bytes, st_reads, st_parse, st_wait) = (Instant::now(), 0, 0, Default::default(), Default::default());
                        }
                    }
                    if shows_something(chunk.len(), held_before, held) || held == 0 {
                        listener.send_event(Event::Wakeup);
                    }
                }
                Err(e) if e.code() == windows::core::HRESULT::from_win32(WAIT_TIMEOUT.0) => {
                    let mut t = term.lock();
                    parser.stop_sync(&mut *t);
                    send_replies(&t, &shared, &input);
                    shared.dirty_gen.fetch_add(1, std::sync::atomic::Ordering::Release);
                    drop(t);
                    listener.send_event(Event::Wakeup);
                }
                Err(_) => break,
            }
        }
        // the pipe ended: everything was read
        if parser.sync_bytes_count() > 0 {
            parser.stop_sync(&mut *term.lock());
        }
        let mut code = 0u32;
        unsafe {
            WaitForSingleObject(process.0, 1000);
            if GetExitCodeProcess(process.0, &mut code).is_ok() && code != STILL_ACTIVE.0 as u32 {
                listener.send_event(Event::ChildExit(std::process::ExitStatus::from_raw(code)));
            }
        }
        term.lock().exit();
        listener.send_event(Event::Wakeup);
    }
}

#[cfg(not(windows))]
mod unix {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::io::{self, Read};
    use std::sync::Arc;

    use alacritty_terminal::event::{OnResize, WindowSize};
    use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
    use alacritty_terminal::sync::FairMutex;
    use alacritty_terminal::term::Term;
    use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
    use futures::channel::mpsc::UnboundedSender;
    use polling::{Event as PollEvent, PollMode, Poller};

    use super::{EngineEvent, GridSize, Launch, Listener, window_size};
    use crate::osc::OscScanner;

    pub struct Io {
        sender: EventLoopSender,
    }

    impl Io {
        pub fn spawn(
            launch: &Launch,
            size: GridSize,
            cell_px: (u16, u16),
            term: Arc<FairMutex<Term<Listener>>>,
            listener: Listener,
            tx: UnboundedSender<EngineEvent>,
            _shared: Arc<super::Shared>,
        ) -> io::Result<Io> {
            let env: HashMap<String, String> =
                launch.env.iter().cloned().filter(|(k, _)| !k.to_ascii_uppercase().starts_with("INALTERM_")).collect();
            let options = tty::Options {
                shell: Some(tty::Shell::new(launch.program.clone(), launch.args.clone())),
                working_directory: launch.cwd.clone(),
                drain_on_exit: true,
                env,
            };
            let pty = tty::new(&options, window_size(size, cell_px), 0)?;
            let pty = TeePty { inner: TeeReader { pty, scanner: OscScanner::new(), tx } };
            let event_loop = EventLoop::new(term, listener, pty, true, false)?;
            let sender = event_loop.channel();
            event_loop.spawn();
            Ok(Io { sender })
        }

        pub fn write(&self, bytes: Cow<'static, [u8]>) {
            let _ = self.sender.send(Msg::Input(bytes));
        }

        pub fn resize(&self, size: WindowSize) {
            let _ = self.sender.send(Msg::Resize(size));
        }

        pub fn shutdown(&self) {
            let _ = self.sender.send(Msg::Shutdown);
        }
    }

    /// The PTY with its output read through an [`OscScanner`]: the folder reports go to the view, the bytes go on to
    /// the parser unchanged.
    struct TeePty {
        inner: TeeReader,
    }

    struct TeeReader {
        pty: tty::Pty,
        scanner: OscScanner,
        tx: UnboundedSender<EngineEvent>,
    }

    impl Read for TeeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.pty.reader().read(buf)?;
            let tx = &self.tx;
            self.scanner.feed(&buf[..n], |found| {
                if let crate::osc::Found::Cwd(path) = found {
                    let _ = tx.unbounded_send(EngineEvent::Cwd(path));
                }
            });
            Ok(n)
        }
    }

    impl EventedReadWrite for TeePty {
        type Reader = TeeReader;
        type Writer = <tty::Pty as EventedReadWrite>::Writer;

        unsafe fn register(&mut self, poll: &Arc<Poller>, event: PollEvent, mode: PollMode) -> io::Result<()> {
            unsafe { self.inner.pty.register(poll, event, mode) }
        }

        fn reregister(&mut self, poll: &Arc<Poller>, event: PollEvent, mode: PollMode) -> io::Result<()> {
            self.inner.pty.reregister(poll, event, mode)
        }

        fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
            self.inner.pty.deregister(poll)
        }

        fn reader(&mut self) -> &mut Self::Reader {
            &mut self.inner
        }

        fn writer(&mut self) -> &mut Self::Writer {
            self.inner.pty.writer()
        }
    }

    impl EventedPty for TeePty {
        fn next_child_event(&mut self) -> Option<ChildEvent> {
            self.inner.pty.next_child_event()
        }
    }

    impl OnResize for TeePty {
        fn on_resize(&mut self, size: WindowSize) {
            self.inner.pty.on_resize(size)
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::{Engine, EngineEvent, GridSize, Launch};
    use alacritty_terminal::event::Event;
    use std::time::{Duration, Instant};

    fn grid_text(engine: &Engine, cols: usize, rows: usize) -> String {
        let term = engine.term.lock();
        let grid = term.grid();
        (0..rows)
            .map(|l| {
                let row = &grid[alacritty_terminal::index::Line(l as i32)];
                (0..cols).map(|c| row[alacritty_terminal::index::Column(c)].c).collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn cmd(env: Vec<(String, String)>) -> Launch {
        Launch {
            program: std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
            args: vec![],
            cwd: Some(std::env::temp_dir()),
            env,
            scrollback: 100,
            cursor: Default::default(),
        }
    }

    /// A real shell through ConPTY: it starts, its output reaches the grid, its folder report reaches the channel.
    #[test]
    fn cmd_runs_and_reports_its_folder() {
        let launch = cmd(vec![("PROMPT".into(), "$e]9;9;$P$e\\$P$G".into())]);
        let (engine, mut rx) = Engine::spawn(&launch, GridSize { cols: 80, rows: 24 }, (8, 16), None).unwrap();
        engine.write(b"echo inal-marker\r".as_slice());
        let start = Instant::now();
        let mut cwd = None;
        let mut seen = false;
        while start.elapsed() < Duration::from_secs(10) && !(seen && cwd.is_some()) {
            while let Ok(e) = rx.try_recv() {
                if let EngineEvent::Cwd(p) = e {
                    cwd = Some(p);
                }
            }
            seen = grid_text(&engine, 80, 24).contains("inal-marker");
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(seen, "the echo reached the grid");
        let cwd = cwd.expect("the prompt reported its folder");
        assert!(cwd.is_absolute());
    }

    fn test_theme() -> inal_ui::TerminalColors {
        inal_ui::TerminalColors::for_palette(&inal_ui::look::Palette::dark(None))
    }

    fn unescape(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut it = s.bytes().peekable();
        while let Some(b) = it.next() {
            if b != b'\\' {
                out.push(b);
                continue;
            }
            match it.next() {
                Some(b'e') => out.push(0x1b),
                Some(b'r') => out.push(b'\r'),
                Some(b'n') => out.push(b'\n'),
                Some(b'a') => out.push(7),
                Some(b'x') => {
                    let h: String = [it.next().unwrap_or(b'0'), it.next().unwrap_or(b'0')].iter().map(|&c| c as char).collect();
                    out.push(u8::from_str_radix(&h, 16).unwrap_or(b'?'));
                }
                Some(c) => out.push(c),
                None => {}
            }
        }
        out
    }

    /// Runs `PROBE_EXE` with `PROBE_ARGS` ('|'-separated) and types each `PROBE_INPUT` chunk ('|'-separated, escapes
    /// allowed), answering queries as the view does. With `INALTERM_CONPTY` and `INALTERM_PTY_LOG` set this shows
    /// what passes through a given ConPTY each way. Prints the grid at the end.
    #[test]
    #[ignore]
    fn probe() {
        let exe = std::env::var("PROBE_EXE").expect("PROBE_EXE");
        let args: Vec<String> = std::env::var("PROBE_ARGS").unwrap_or_default().split('|').filter(|a| !a.is_empty()).map(String::from).collect();
        let inputs: Vec<Vec<u8>> = std::env::var("PROBE_INPUT").unwrap_or_default().split('|').filter(|a| !a.is_empty()).map(unescape).collect();
        let launch = Launch { program: exe, args, ..cmd(vec![]) };
        let (engine, mut rx) = Engine::spawn(&launch, GridSize { cols: 100, rows: 30 }, (8, 16), Some(test_theme())).unwrap();
        let mut ended = false;
        let mut pump = |engine: &Engine, ms: u64, ended: &mut bool| {
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until && !*ended {
                while let Ok(e) = rx.try_recv() {
                    match e {
                        EngineEvent::Term(Event::PtyWrite(t)) => engine.write(t.into_bytes()),
                        EngineEvent::Term(Event::ColorRequest(i, f)) => {
                            let c = if i == 257 { alacritty_terminal::vte::ansi::Rgb { r: 0x1e, g: 0x1e, b: 0x2e } } else { alacritty_terminal::vte::ansi::Rgb { r: 0xcd, g: 0xd6, b: 0xf4 } };
                            engine.write(f(c).into_bytes());
                        }
                        EngineEvent::Term(Event::Exit) => *ended = true,
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        pump(&engine, 1500, &mut ended);
        for i in inputs {
            engine.write(i);
            pump(&engine, 400, &mut ended);
        }
        pump(&engine, 15000, &mut ended);
        println!("{}", grid_text(&engine, 100, 30).lines().map(str::trim_end).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"));
    }

    /// Queries a TUI sends at start get the theme's colours and sane identities, in the order asked.
    #[test]
    fn query_replies() {
        use super::{Listener, Shared, config};
        use alacritty_terminal::term::Term;
        use alacritty_terminal::vte::ansi::Processor;
        use std::sync::{Arc, Mutex};
        let theme = test_theme();
        let shared = Arc::new(Shared { theme: Mutex::new(Some(theme)), cell_px: Mutex::new((9, 18)), ..Default::default() });
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        let listener = Listener(tx, Some(shared.clone()));
        let mut term = Term::new(config(100, Default::default()), &GridSize { cols: 80, rows: 24 }, listener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b]11;?\x1b\\\x1b]10;?\x07\x1b]12;?\x07\x1b[?2026$p\x1b[?u\x1b[14t\x1b[>c\x1b[c");
        let (in_tx, in_rx) = std::sync::mpsc::channel();
        super::win::send_replies(&term, &shared, &in_tx);
        let got: Vec<String> = in_rx.try_iter().map(|b| String::from_utf8(b.into_owned()).unwrap()).collect();
        let hex = |c: gpui_kit::Hsla| {
            let c = crate::colors::hsla_to_rgb(c);
            format!("rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}", c.r, c.g, c.b)
        };
        assert_eq!(got[0], format!("\x1b]11;{}\x1b\\", hex(theme.background)), "background, terminator kept");
        assert_eq!(got[1], format!("\x1b]10;{}\x07", hex(theme.foreground)));
        assert_eq!(got[2], format!("\x1b]12;{}\x07", hex(theme.cursor)));
        assert_eq!(got[3], "\x1b[?2026;2$y", "synchronized output: supported");
        assert_eq!(got[4], "\x1b[?0u", "kitty keyboard flags");
        assert_eq!(got[5], "\x1b[4;432;720t", "text area in pixels");
        assert!(got[6].starts_with("\x1b[>0;") && got[6].ends_with(";1c"), "DA2: {:?}", got[6]);
        assert_eq!(got[7], "\x1b[?6c", "DA1 last, as asked");
        assert_eq!(super::xtversion(), format!("\x1bP>|inalterm {}\x1b\\", env!("CARGO_PKG_VERSION")));
        assert_eq!(crate::status::QUERY_REPLY, "\x1b]7501;?\x1b\\");
    }

    #[test]
    fn synchronized_updates_wake_the_view_once() {
        use super::win::shows_something;
        // "BSU + content": held, nothing to show yet
        assert!(!shows_something(100, 0, 92));
        // a chunk that only adds to the update
        assert!(!shows_something(50, 92, 142));
        // the update ended in this chunk
        assert!(shows_something(30, 142, 0));
        // plain output
        assert!(shows_something(10, 0, 0));
        // text, then an update starts
        assert!(shows_something(100, 0, 40));
    }

    /// The child ends: its last output arrives, then its exit code, then the end.
    #[test]
    fn the_exit_code_and_last_words_arrive() {
        let launch = Launch { args: vec!["/c".into(), "echo last-words & exit 7".into()], ..cmd(vec![]) };
        let (engine, mut rx) = Engine::spawn(&launch, GridSize { cols: 80, rows: 24 }, (8, 16), None).unwrap();
        let start = Instant::now();
        let (mut code, mut ended) = (None, false);
        while start.elapsed() < Duration::from_secs(10) && !ended {
            while let Ok(e) = rx.try_recv() {
                match e {
                    EngineEvent::Term(Event::ChildExit(s)) => code = s.code(),
                    EngineEvent::Term(Event::Exit) => ended = true,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ended, "the end was reported");
        assert_eq!(code, Some(7));
        assert!(grid_text(&engine, 80, 24).contains("last-words"));
    }
}
