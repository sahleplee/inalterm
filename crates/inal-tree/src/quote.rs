//! Typing a path into a shell: quoted the way that shell reads it.

use std::path::Path;

/// How a shell quotes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    /// PowerShell (pwsh and Windows PowerShell).
    Pwsh,
    /// cmd.exe.
    Cmd,
    /// bash, zsh, sh, fish (Git Bash, MSYS, WSL).
    Posix,
}

impl ShellKind {
    /// Guesses the kind from a shell's program ("pwsh.exe", "C:\Windows\System32\cmd.exe", "bash", "wsl.exe").
    pub fn from_program(program: &str) -> ShellKind {
        let file = program.rsplit(['\\', '/']).next().unwrap_or(program).to_ascii_lowercase();
        let stem = file.strip_suffix(".exe").unwrap_or(&file);
        match stem {
            "pwsh" | "powershell" | "pwsh-preview" => ShellKind::Pwsh,
            "cmd" => ShellKind::Cmd,
            _ => ShellKind::Posix,
        }
    }
}

/// `path` ready to be typed into a shell of `kind`: left bare when it is safe, quoted otherwise.
///
/// - Pwsh: single quotes, a `'` doubled.
/// - Cmd: double quotes (a Windows path cannot hold `"`).
/// - Posix: backslashes become `/` (Git Bash and MSYS read `C:/x`), single quotes, a `'` written `'\''`. WSL wants
///   `/mnt/c/...`: see [`wsl_path`].
pub fn quote_path(path: &Path, kind: ShellKind) -> String {
    let s = path.to_string_lossy();
    match kind {
        ShellKind::Pwsh => {
            if s.chars().all(|c| c.is_alphanumeric() || "\\/:._-".contains(c)) && !s.starts_with('-') {
                s.into_owned()
            } else {
                format!("'{}'", s.replace('\'', "''"))
            }
        }
        ShellKind::Cmd => {
            if s.is_empty() || s.chars().any(|c| c.is_whitespace() || "&()[]{}^=;!'+,`~%<>|".contains(c)) {
                format!("\"{s}\"")
            } else {
                s.into_owned()
            }
        }
        ShellKind::Posix => {
            let s = s.replace('\\', "/");
            if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "/:._-+@%,".contains(c)) {
                s
            } else {
                format!("'{}'", s.replace('\'', r"'\''"))
            }
        }
    }
}

/// A Windows path as WSL sees it:
/// - `C:\Users\x` -> `/mnt/c/Users/x`
/// - `\\wsl.localhost\<distro>\home\kali\x` (or `\\wsl$\...`) -> `/home/kali/x`
/// - other paths get forward slashes.
pub fn wsl_path(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    for prefix in ["//wsl.localhost/", "//wsl$/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return match rest.find('/') {
                Some(idx) => rest[idx..].to_string(),
                None => "/".to_string(),
            };
        }
    }
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        format!("/mnt/{}{}", (b[0] as char).to_ascii_lowercase(), &s[2..])
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::{ShellKind, quote_path, wsl_path};
    use std::path::Path;

    fn q(p: &str, k: ShellKind) -> String {
        quote_path(Path::new(p), k)
    }

    #[test]
    fn pwsh() {
        assert_eq!(q(r"C:\src\main.rs", ShellKind::Pwsh), r"C:\src\main.rs");
        assert_eq!(q(r"C:\My Files\a.txt", ShellKind::Pwsh), r"'C:\My Files\a.txt'");
        assert_eq!(q(r"C:\it's\$x", ShellKind::Pwsh), r"'C:\it''s\$x'");
        assert_eq!(q(r"C:\a(1)", ShellKind::Pwsh), r"'C:\a(1)'");
        assert_eq!(q(r"C:\Masaüstü", ShellKind::Pwsh), r"C:\Masaüstü");
    }

    #[test]
    fn cmd() {
        assert_eq!(q(r"C:\src\main.rs", ShellKind::Cmd), r"C:\src\main.rs");
        assert_eq!(q(r"C:\My Files\a.txt", ShellKind::Cmd), r#""C:\My Files\a.txt""#);
        assert_eq!(q(r"C:\a&b", ShellKind::Cmd), r#""C:\a&b""#);
        assert_eq!(q(r"C:\it's", ShellKind::Cmd), r#""C:\it's""#);
    }

    #[test]
    fn posix() {
        assert_eq!(q(r"C:\src\main.rs", ShellKind::Posix), "C:/src/main.rs");
        assert_eq!(q(r"C:\My Files\a.txt", ShellKind::Posix), "'C:/My Files/a.txt'");
        assert_eq!(q(r"C:\it's here", ShellKind::Posix), r"'C:/it'\''s here'");
        assert_eq!(q("/home/x/$HOME", ShellKind::Posix), "'/home/x/$HOME'");
    }

    #[test]
    fn kinds() {
        assert_eq!(ShellKind::from_program(r"C:\Program Files\PowerShell\7\pwsh.exe"), ShellKind::Pwsh);
        assert_eq!(ShellKind::from_program("powershell.exe"), ShellKind::Pwsh);
        assert_eq!(ShellKind::from_program(r"C:\Windows\System32\cmd.exe"), ShellKind::Cmd);
        assert_eq!(ShellKind::from_program("CMD.EXE"), ShellKind::Cmd);
        assert_eq!(ShellKind::from_program(r"C:\Program Files\Git\bin\bash.exe"), ShellKind::Posix);
        assert_eq!(ShellKind::from_program("wsl.exe"), ShellKind::Posix);
    }

    #[test]
    fn wsl() {
        assert_eq!(wsl_path(Path::new(r"C:\Users\x y")), "/mnt/c/Users/x y");
        assert_eq!(wsl_path(Path::new(r"\\wsl.localhost\kali-linux\home\kali\ctf")), "/home/kali/ctf");
        assert_eq!(wsl_path(Path::new(r"\\wsl$\Ubuntu\root")), "/root");
        assert_eq!(wsl_path(Path::new("/tmp/a")), "/tmp/a");
    }
}
