<img alt="inalterm: a fast GPU terminal for Windows" src="docs/readme/cover.png" width="100%">

<p align="center">
  <b>A fast standalone GPU terminal for Windows, built for coding agents and WSL2.</b><br>
  Splits, tabs, a file tree, customizable shortcuts, sound notifications and live glass, on Windows Terminal's own ConPTY.<br>
  Standalone fork of <a href="https://github.com/gelenmedya/inalterm">gelenmedya/inalterm</a>, written in Rust with GPUI.
</p>

<table align="center">
  <tr>
    <td align="center" width="25%"><h3>0.12 s</h3>to print 20,000 lines<br><sub>the window keeps drawing throughout</sub></td>
    <td align="center" width="25%"><h3>44 ms</h3>to paste a 4K screenshot<br><sub>as the path of a PNG, off the UI thread</sub></td>
    <td align="center" width="25%"><h3>½ the CPU</h3>under a flood of output<br><sub>bundled ConPTY 1.25 against Windows' own</sub></td>
    <td align="center" width="25%"><h3>0 % CPU</h3>while the window is idle<br><sub>about 4 % with HyperGlass live behind it</sub></td>
  </tr>
</table>

<p align="center">
  <img alt="Windows 11, x64 and ARM64" src="https://img.shields.io/badge/Windows_11-x64_%7C_ARM64-3d3d44?labelColor=232326">
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-3d3d44?labelColor=232326"></a>
</p>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/readme/hero-light.png">
  <img alt="inalterm with three panes, tabs with agent status indicators, file tree on the left and live glass backdrop" src="docs/readme/hero-dark.png" width="100%">
</picture>

## Highlights in this fork

Built on top of [`gelenmedya/inalterm`](https://github.com/gelenmedya/inalterm) as a **standalone** terminal with no external add-on dependencies:

- **Customizable keybindings:** Rebind any workspace or terminal shortcut live from **Settings › Shortcuts** (or `settings.toml` under `[keybindings]`), with conflict detection, instant unbinding, and dynamic shortcut hints across tooltips, menus, and the command palette.
- **Agent & terminal sound alerts:** Built-in synthesized sound presets (**Chime**, **Ping**, **Bell**) and **Windows System** sounds for agent completion, approval/input prompts, and terminal bells — configurable per event, with a **Test** button and an *only in background* option.
- **In-app notification toasts & taskbar progress:** `OSC 9 / 777 / 99` notifications appear as clickable bottom-right toasts that jump straight to the originating tab. `OSC 9;4` and `OSC 7501` progress reports drive both the tab badge and the Windows taskbar progress bar.
- **Right-click context menus:** Full context menus for both the terminal area (Copy, Paste, Select all, Copy last output, Find, Clear, Export output, Split, Restart) and tab bar (New tab, Duplicate tab, Rename, Colour tag, Split, Close / Close others / Close to the right). Classic direct copy/paste on right-click remains available in Settings.
- **Smart tabs & safety guards:**
  - Automatic foreground process titles (e.g. `Antigravity`, `Claude`, `ssh`, `feroxbuster`, `htop`) alongside double-click tab renaming, tinted tab background colour tags, and `Ctrl+1..9` tab switching.
  - Smooth 60 fps spinner and idle indicators for coding agents (`Claude`, `Antigravity`, `Codex`, `Gemini`, `Aider`, `OpenCode`), while preserving Claude Code's signature star animation.
  - Confirmation prompt before closing a tab with a running process or active agent, plus a multi-line paste confirmation bar (both toggleable in Settings).
- **Shell integration (`OSC 133`) & enhanced Find:**
  - Jump between commands with `Ctrl+Shift+Up` / `Ctrl+Shift+Down`.
  - Inline **Copy output** button aligned with the last line of every completed command's output.
  - Last command exit code badge (`✓ 0` / `✗ 127`) with descriptive tooltips in the status bar.
  - Export full scrollback to a timestamped `.log` file from the context menu or command palette.
  - Plain-text search by default with optional **Match case (`Aa`)**, **Regex (`.*`)**, and live match counter (`3 / 28`).
- **First-class WSL2 / Kali Linux workflow:**
  - Tracks real Linux working directories (`/home/...`, `/root/...`) via `\\wsl.localhost\<distro>\...` so the file tree follows your Linux folders and auto-refreshes after WSL commands finish.
  - Automatically converts pasted images/files (`Ctrl+V`) and dragged paths from Windows (`C:\...`) to POSIX `/mnt/<drive>/...` inside WSL tabs.
  - Starting a WSL tab from PowerShell/cmd cleanly opens in Linux home (`~`), and starting PowerShell from WSL opens in your Windows home folder.
  - One-click **WSL shell integration** installer in **Settings › Terminal** (and Command Palette) sets up `OSC 0 / 7 / 133` for `zsh` and `bash`.

## Made for agents in the terminal

Coding agents such as Claude Code, Antigravity CLI, Codex CLI and Gemini CLI live in a terminal for hours and print a lot. inalterm is built around what they need:

- **Keys arrive as the program expects them.** The kitty keyboard protocol for programs that ask for it, so <kbd>Shift</kbd>+<kbd>Enter</kbd> makes a new line and <kbd>Ctrl</kbd>+<kbd>Shift</kbd> chords arrive intact. ConPTY's win32-input-mode for everything else, so PowerShell's own key handlers keep working.
- **Images paste.** <kbd>Ctrl</kbd>+<kbd>V</kbd> with an image on the clipboard pastes the path of a PNG made from it (automatically converted to `/mnt/...` in WSL), in about 44 ms for a 4K screenshot. Copied files paste as their paths.
- **Tabs tell you who needs you.** `OSC 7501` status and live process activity show on each tab: a smooth spinner while working, a dot while waiting for you, a check once done, plus optional sound alerts, toasts and taskbar flashing.
- **Colour from the first line.** Every shell starts with a fresh user environment, so a `NO_COLOR` or another terminal's variables left in the parent process never leak into your shell.
- **Long sessions stay fluid.** Output is read in large batches off the UI thread, text is shaped as merged runs, and synchronized updates (`CSI ? 2026 h`) are guarded so typed input never stalls.

<p align="center">
  <img alt="A pane with three tabs showing agent status badges, true colour gradient, box drawing, CJK text and emoji" src="docs/readme/pane.png" width="80%">
</p>

## Fast on Windows

Windows terminals talk to programs through ConPTY. inalterm ships Windows Terminal's own **ConPTY 1.25** (`conpty.dll` and `OpenConsole.exe`) next to the exe and loads it from there — taking roughly half the CPU of the built-in ConPTY under heavy output.

## Splits, tabs, themes and a file tree

- **Splits & tabs:** Spring-animated splits, draggable dividers (double-click to equalize), pane zoom, drag-and-drop tabs between panes or onto edges to split.
- **File tree:** Follows the active terminal's folder (including `\\wsl.localhost` in WSL2), watches the disk, renames, creates, deletes to the Recycle Bin, and copies/inserts quoted paths.
- **Shells:** PowerShell 7, Windows PowerShell, cmd, Git Bash, Nushell and every WSL distribution, detected automatically.
- **Zed themes & icon themes:** Install themes and icon themes from Zed's extension registry (<kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>X</kbd>) or create your own in **Settings › Look › New theme**, with live preview and contrast checking.
- **Window backdrops:** HyperGlass (live glass), Mica, Acrylic, or Solid, with per-terminal opacity and tint controls.

<table>
  <tr>
    <td width="56%"><img alt="The command palette, opened with Ctrl+Shift+P" src="docs/readme/palette.png"></td>
    <td width="44%"><img alt="The Appearance section of Settings" src="docs/readme/settings.png"></td>
  </tr>
</table>

## Default keys

All shortcuts can be customized in **Settings › Shortcuts** (<kbd>Ctrl</kbd>+<kbd>,</kbd>).

| Keys | Does |
|---|---|
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>T</kbd> | new tab with the default shell; the arrow next to "+" picks another |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>N</kbd> | new window |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>W</kbd> | close the tab (asks confirmation if a process/agent is running) |
| <kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>=</kbd> / <kbd>Alt</kbd>+<kbd>Shift</kbd>+<kbd>-</kbd> | split right / down (<kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>D</kbd> splits right too) |
| <kbd>Alt</kbd>+arrows | move to the pane in that direction |
| <kbd>Ctrl</kbd>+<kbd>Tab</kbd> / <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Tab</kbd> | next / previous tab |
| <kbd>Ctrl</kbd>+<kbd>1</kbd> .. <kbd>Ctrl</kbd>+<kbd>9</kbd> | jump directly to tab 1–9 |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>PgDn</kbd> / <kbd>PgUp</kbd> | move the tab right / left |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Enter</kbd> | maximize or restore the pane |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>B</kbd> | file tree on or off (or click the logo); <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>E</kbd> focuses it |
| <kbd>Ctrl</kbd>+<kbd>=</kbd> / <kbd>Ctrl</kbd>+<kbd>-</kbd> / <kbd>Ctrl</kbd>+<kbd>0</kbd> | terminal font bigger / smaller / reset |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>F</kbd> | find in the terminal (plain text, `Aa` case sensitive, `.*` regex) |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Up</kbd> / <kbd>Down</kbd> | jump to previous / next command (`OSC 133`) |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>C</kbd> / <kbd>Ctrl</kbd>+<kbd>V</kbd> | copy / paste (<kbd>Ctrl</kbd>+<kbd>C</kbd> copies when there is a selection) |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>P</kbd> | command palette (<kbd>F1</kbd> too, outside a terminal) |
| <kbd>Ctrl</kbd>+<kbd>,</kbd> | settings |
| <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>X</kbd> | extensions |

## Install & run

Download the latest `inalterm-x64.zip` from **Releases**, unzip it anywhere and run `inalterm.exe`. Keep `conpty.dll` and `OpenConsole.exe` next to `inalterm.exe` so inalterm uses bundled ConPTY 1.25 instead of Windows' slower built-in ConPTY.

Settings are stored in `%APPDATA%\inalterm\settings.toml`.

## Build from source

You need Rust (stable) and the MSVC build tools.

```powershell
cargo build --release -p inalterm
```

The executable is written to `target\release\inalterm.exe` alongside `conpty.dll` and `OpenConsole.exe`. Run `cargo test --workspace` to run the full test suite. Set `INALTERM_CONFIG_DIR` to test changes in an isolated config folder.

| Crate | What it is |
|---|---|
| `inal-term` | terminal engine (`alacritty_terminal` + ConPTY), GPUI view, keys, mouse, links, find, OSC 7/9;4/133/7501, WSL integration |
| `inal-panes` | split tree and tab bars with drag-and-drop, colour tags, and saved layouts |
| `inal-tree` | file tree sidebar |
| `inal-zed` | Zed themes, icon themes, and extension registry client |
| `inal-ui` | look, motion, settings, translations and shared widgets |
| `inalterm` | app: window, title bar, context menus, toasts, sound cues, taskbar progress, palette, settings |

## Credits & License

Forked from [gelenmedya/inalterm](https://github.com/gelenmedya/inalterm) (MIT). Built on [GPUI](https://github.com/zed-industries/zed), [alacritty_terminal](https://github.com/alacritty/alacritty), Windows Terminal's [ConPTY](https://github.com/microsoft/terminal) and [Cal Sans UI](https://github.com/calcom/sans-ui). Third-party licences are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

[MIT](LICENSE)
