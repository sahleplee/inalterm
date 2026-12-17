//! ConPTY, created by inalterm rather than by alacritty's tty module, so the child gets the environment block we build
//! (alacritty always appends this process's environment) and the pseudoconsole the flags we choose.
//!
//! The API comes from `conpty.dll` next to the exe when it is there (Windows Terminal's ConPTY: it starts
//! `OpenConsole.exe` from the same folder and passes VT through), else from kernel32 (the inbox ConPTY).
//! `INALTERM_CONPTY=inbox` forces the inbox one and `INALTERM_CONPTY=<path to conpty.dll>` names one, for comparing.
//!
//! Flags: with Windows Terminal's ConPTY, `PSEUDOCONSOLE_GLYPH_WIDTH_WCSWIDTH`, so ConPTY measures text as alacritty's
//! grid does (a width per code point; ConPTY's default, graphemes, counts an emoji sequence as two cells where the
//! grid counts each part) and the cursor it keeps for console programs stays where ours is. Not
//! `PSEUDOCONSOLE_INHERIT_CURSOR`: that is for a terminal reattaching to a buffer it already shows (ConPTY then asks
//! where the cursor is and waits for the answer); a new shell starts on an empty grid.

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, GENERIC_WRITE, HANDLE, HMODULE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND,
};
use windows::Win32::System::Console::{COORD, HPCON};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW, LoadLibraryW};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, CreatePipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    UpdateProcThreadAttribute,
};
use windows::core::{HRESULT, PCSTR, PCWSTR, PWSTR};

/// ConPTY measures text a width per code point (wcswidth), as the grid does. Windows Terminal's ConPTY only.
pub const PSEUDOCONSOLE_GLYPH_WIDTH_WCSWIDTH: u32 = 0x10;

/// The pipe buffer between ConPTY and us, both ways (Windows Terminal uses 128 KiB).
pub const PIPE_SIZE: u32 = 128 * 1024;

type CreateFn = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizeFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type CloseFn = unsafe extern "system" fn(HPCON);
type ReleaseFn = unsafe extern "system" fn(HPCON) -> HRESULT;
type ShowHideFn = unsafe extern "system" fn(HPCON, i32) -> HRESULT;

pub struct Api {
    create: CreateFn,
    resize: ResizeFn,
    close: CloseFn,
    /// conpty.dll only: lets OpenConsole end with its last client, so the output pipe ends by itself.
    release: Option<ReleaseFn>,
    /// conpty.dll only: ConPTY assumes its (hidden) console window is hidden until told otherwise.
    show_hide: Option<ShowHideFn>,
    /// Whether this is Windows Terminal's ConPTY (conpty.dll).
    pub modern: bool,
}

impl Api {
    /// The flags a new pseudoconsole gets.
    pub fn flags(&self) -> u32 {
        if self.modern { PSEUDOCONSOLE_GLYPH_WIDTH_WCSWIDTH } else { 0 }
    }
}

/// The API, loaded once.
pub fn api() -> &'static Api {
    static API: OnceLock<Api> = OnceLock::new();
    API.get_or_init(load)
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

unsafe fn proc_addr<T>(module: HMODULE, name: &[u8]) -> Option<T> {
    let f = unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }?;
    Some(unsafe { std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, T>(&f) })
}

fn load() -> Api {
    let choice = std::env::var("INALTERM_CONPTY").unwrap_or_default();
    let forced_inbox = choice.eq_ignore_ascii_case("inbox");
    let named = (!choice.is_empty() && !forced_inbox).then(|| std::path::PathBuf::from(&choice));
    let dll = named
        .or_else(|| std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("conpty.dll"))))
        .filter(|p| p.is_file());
    if !forced_inbox && let Some(path) = dll {
        match unsafe { load_dll(&path) } {
            Some(api) => {
                log::info!("Using conpty.dll for pseudoconsole ({})", path.display());
                return api;
            }
            None => log::warn!("{} could not be loaded; using the inbox ConPTY", path.display()),
        }
    }
    log::info!("Using Windows API for pseudoconsole");
    unsafe {
        let k = LoadLibraryW(windows::core::w!("kernel32.dll")).expect("kernel32");
        Api {
            create: proc_addr(k, b"CreatePseudoConsole\0").expect("CreatePseudoConsole"),
            resize: proc_addr(k, b"ResizePseudoConsole\0").expect("ResizePseudoConsole"),
            close: proc_addr(k, b"ClosePseudoConsole\0").expect("ClosePseudoConsole"),
            release: None,
            show_hide: None,
            modern: false,
        }
    }
}

unsafe fn load_dll(path: &Path) -> Option<Api> {
    let name = wide(path.as_os_str());
    let m = unsafe { LoadLibraryExW(PCWSTR(name.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH) }.ok()?;
    unsafe {
        Some(Api {
            create: proc_addr(m, b"ConptyCreatePseudoConsole\0").or_else(|| proc_addr(m, b"CreatePseudoConsole\0"))?,
            resize: proc_addr(m, b"ConptyResizePseudoConsole\0").or_else(|| proc_addr(m, b"ResizePseudoConsole\0"))?,
            close: proc_addr(m, b"ConptyClosePseudoConsole\0").or_else(|| proc_addr(m, b"ClosePseudoConsole\0"))?,
            release: proc_addr(m, b"ConptyReleasePseudoConsole\0"),
            show_hide: proc_addr(m, b"ConptyShowHidePseudoConsole\0"),
            modern: true,
        })
    }
}

/// A handle closed when dropped.
pub struct Owned(pub HANDLE);

unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// The pseudoconsole: resized from the UI, closed once (by whoever comes first: the child ending or the view going).
#[derive(Clone)]
pub struct Console {
    hpc: Arc<Mutex<Option<isize>>>,
}

impl Console {
    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(h) = *self.hpc.lock().unwrap() {
            let size = COORD { X: cols.max(1) as i16, Y: rows.max(1) as i16 };
            let hr = unsafe { (api().resize)(HPCON(h), size) };
            if hr.is_err() {
                log::warn!("ResizePseudoConsole: {hr:?}");
            }
        }
    }

    /// Closes the pseudoconsole: its programs end and the output pipe ends after the last bytes. May block until the
    /// output is read (the inbox ConPTY), so the reader must keep reading meanwhile.
    pub fn close(&self) {
        let h = self.hpc.lock().unwrap().take();
        if let Some(h) = h {
            unsafe { (api().close)(HPCON(h)) };
        }
    }
}

/// A started child: its pseudoconsole, the pipe ends we keep, and its process.
pub struct Spawned {
    pub console: Console,
    /// Read end of the output (overlapped).
    pub output: Owned,
    /// Write end of the input.
    pub input: Owned,
    pub process: Owned,
    pub pid: u32,
}

/// A command line the way the C runtime splits it: the program quoted when it has spaces, each argument quoted and
/// escaped as needed.
pub fn command_line(program: &str, args: &[String]) -> String {
    let mut cmd = String::new();
    if program.contains([' ', '\t']) && !program.starts_with('"') {
        cmd.push('"');
        cmd.push_str(program);
        cmd.push('"');
    } else {
        cmd.push_str(program);
    }
    for arg in args {
        cmd.push(' ');
        push_arg(&mut cmd, arg);
    }
    cmd
}

fn push_arg(cmd: &mut String, arg: &str) {
    let quote = arg.is_empty() || arg.contains([' ', '\t']);
    if quote {
        cmd.push('"');
    }
    let mut backslashes = 0usize;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
        } else {
            if c == '"' {
                // n backslashes before a quote become 2n+1
                cmd.extend(std::iter::repeat_n('\\', backslashes + 1));
            }
            backslashes = 0;
        }
        cmd.push(c);
    }
    if quote {
        cmd.extend(std::iter::repeat_n('\\', backslashes));
        cmd.push('"');
    }
}

/// Starts `cmdline` in a new pseudoconsole of `cols`×`rows` with the environment block `env` (see `env::to_block`).
pub fn spawn(cmdline: &str, cwd: Option<&Path>, env: &[u16], cols: u16, rows: u16, flags: u32) -> io::Result<Spawned> {
    let api = api();
    unsafe {
        // output: an overlapped named pipe we read, so the reader can wait with a timeout
        static N: AtomicU64 = AtomicU64::new(0);
        let name = format!(r"\\.\pipe\inalterm-conpty-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let wname = wide(OsStr::new(&name));
        let server = CreateNamedPipeW(
            PCWSTR(wname.as_ptr()),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_SIZE,
            PIPE_SIZE,
            0,
            None,
        );
        if server.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        let output = Owned(server);
        let out_client = Owned(CreateFileW(
            PCWSTR(wname.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )?);
        if let Err(e) = ConnectNamedPipe(output.0, None)
            && e.code() != ERROR_PIPE_CONNECTED.to_hresult()
        {
            return Err(e.into());
        }

        // input: a plain pipe a writer thread writes to
        let (mut in_read, mut in_write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut in_read, &mut in_write, None, PIPE_SIZE)?;
        let (in_client, input) = (Owned(in_read), Owned(in_write));

        let mut hpc = HPCON::default();
        let size = COORD { X: cols.max(1) as i16, Y: rows.max(1) as i16 };
        (api.create)(size, in_client.0, out_client.0, flags, &mut hpc).ok()?;
        // ConPTY has its own copies of the client ends now
        drop(in_client);
        drop(out_client);
        let console = Console { hpc: Arc::new(Mutex::new(Some(hpc.0))) };
        if let Some(show) = api.show_hide {
            let _ = show(hpc, 1);
        }

        // the attribute list that puts the child in the pseudoconsole
        let mut size = 0usize;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
        let mut attrs = vec![0u8; size];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(attrs.as_mut_ptr() as *mut c_void);
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)?;
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(hpc.0 as *const c_void),
            std::mem::size_of::<HPCON>(),
            None,
            None,
        )?;
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        // no handles of ours reach the child
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.lpAttributeList = list;

        let mut cmd = wide(OsStr::new(cmdline));
        let cwd_w = cwd.map(|c| wide(c.as_os_str()));
        let mut pi = PROCESS_INFORMATION::default();
        let made = CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            Some(env.as_ptr() as *const c_void),
            cwd_w.as_ref().map_or(PCWSTR::null(), |c| PCWSTR(c.as_ptr())),
            &si.StartupInfo,
            &mut pi,
        );
        windows::Win32::System::Threading::DeleteProcThreadAttributeList(list);
        if let Err(e) = made {
            console.close();
            return Err(e.into());
        }
        let _ = CloseHandle(pi.hThread);
        if let Some(release) = api.release {
            let _ = release(hpc);
        }
        Ok(Spawned { console, output, input, process: Owned(pi.hProcess), pid: pi.dwProcessId })
    }
}

/// Returns the display name of the deepest foreground child process running under `root_pid` (excluding
/// `conhost.exe` / `OpenConsole.exe`), or `None` when the shell is idle with no child process.
pub fn foreground_child_name(root_pid: u32) -> Option<String> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    if root_pid == 0 {
        return None;
    }
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let _guard = Owned(snap);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut procs: Vec<(u32, u32, String)> = Vec::new();
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            procs.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    // Pick the direct child of `root_pid` (excluding console infrastructure). Only descend further when the
    // direct child is itself a shell/launcher wrapper (cmd.exe, pwsh.exe, etc.), so background helper/MCP
    // subprocesses spawned by an agent (e.g. argus.exe under agy.exe) never hijack the tab title.
    let mut current = root_pid;
    let mut visited = std::collections::HashSet::from([root_pid]);
    let mut chosen: Option<String> = None;
    for _ in 0..4 {
        let mut next_pid: Option<(u32, String)> = None;
        for (pid, ppid, name) in &procs {
            if *ppid == current && visited.insert(*pid) {
                let lower = name.to_ascii_lowercase();
                if matches!(lower.as_str(), "conhost.exe" | "openconsole.exe" | "wslhost.exe") {
                    continue;
                }
                next_pid = Some((*pid, name.clone()));
                // Prefer the first real foreground child we encounter.
                break;
            }
        }
        let Some((pid, name)) = next_pid else { break };
        chosen = Some(pretty_process_name(&name));
        let lower = name.to_ascii_lowercase();
        let is_wrapper = matches!(
            lower.as_str(),
            "cmd.exe" | "pwsh.exe" | "powershell.exe" | "bash.exe" | "sh.exe"
        );
        if !is_wrapper {
            break;
        }
        current = pid;
    }
    chosen
}

fn pretty_process_name(exe: &str) -> String {
    let stem = exe
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe);
    let stem = stem
        .strip_suffix(".exe")
        .or_else(|| stem.strip_suffix(".EXE"))
        .unwrap_or(stem);
    match stem.to_ascii_lowercase().as_str() {
        "agy" | "antigravity" | "antigravity-cli" => "Antigravity".into(),
        "claude" | "claude-code" => "Claude".into(),
        "codex" => "Codex".into(),
        "gemini" => "Gemini".into(),
        "nvim" => "Neovim".into(),
        "vim" => "Vim".into(),
        "wsl" => "WSL".into(),
        _ => stem.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::command_line;

    #[test]
    fn command_lines_quote_as_the_c_runtime_reads_them() {
        assert_eq!(command_line("cmd.exe", &[]), "cmd.exe");
        assert_eq!(command_line(r"C:\Program Files\PowerShell\7\pwsh.exe", &["-NoLogo".into()]), r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#);
        assert_eq!(command_line("x", &["a b".into(), "".into(), r#"q"t"#.into(), r"C:\dir\".into(), r"C:\a b\".into()]), r#"x "a b" "" q\"t C:\dir\ "C:\a b\\""#);
    }
}
