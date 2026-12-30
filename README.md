<div align="center">

# ILLNESS

### The Terminal Emulator for the Terminally Ill.

<img src="assets/illness.png" width="128" alt="Illness logo">

A fast, Windows-first terminal built on Alacritty's VT core with a WinUI/Fluent-inspired egui shell.
Tabs, a command palette, real settings, crisp pixel-snapped text, and a window that does not look
like it shipped in 1995.

**[Download v0.3.0](https://github.com/Simulp/Illness/releases)** · **[Screenshots](#screenshots)** · **[Quick Start](#take-one-now)** · **[Shortcuts](#prescription)**

</div>

## Why?

Because the Windows terminal scene is either a bloated Electron app or a bare console with no window
worth looking at — and because of a long-standing
[Windows Terminal issue](https://github.com/microsoft/terminal/issues/11916) where typing turns to
molasses the moment anything CPU-heavy runs on the machine. See
[Latency workarounds](#latency-workarounds) for what this one does about it.

And yes, it's personal.

## Take one now

| Option | How | Time |
| --- | --- | --- |
| **Installer** *(recommended)* | Download `illness_0.3.0_x64-setup.exe` from **[Releases](https://github.com/Simulp/Illness/releases)** | ~30 sec |
| **Portable** | Download `illness.exe` from **[Releases](https://github.com/Simulp/Illness/releases)** and double-click it | Instant |
| **Build from source** | `winget install Rustlang.Rustup` → `rustup default stable-msvc` → `cargo run -p illness` | ~3 min cold |

Requires **Windows 10 1809+** (Windows 11 recommended for Mica and the short Explorer menu).

## Screenshots

<div align="center">
  <img src="assets/ls_acrylic.jpg" width="850" alt="Illness terminal with Acrylic background">
  <p><sub>Illness running with Acrylic window material</sub></p>
</div>

<table>
  <tr>
    <td width="50%">
      <img src="assets/palette.jpg" alt="Command palette">
      <p align="center"><sub>Command palette</sub></p>
    </td>
    <td width="50%">
      <img src="assets/settings_1.jpg" alt="Settings">
      <p align="center"><sub>Appearance and terminal settings</sub></p>
    </td>
  </tr>
</table>

<details>
<summary><b>More screenshots</b> — Settings &amp; new-tab dropdown</summary>

<br>

### Settings

![Behavior, profiles and about](assets/settings_2.jpg)

### New-tab dropdown

![Detected shell profiles](assets/dropdown.jpg)

</details>

<details>
<summary><b>Window materials</b> — Solid vs Mica vs Acrylic</summary>

<br>

Illness supports three window materials. Compare how each looks across different views.

### Directory listing

| Solid | Mica | Acrylic |
|:---:|:---:|:---:|
| ![Solid](assets/ls_solid.jpg) | ![Mica](assets/ls_mica.jpg) | ![Acrylic](assets/ls_acrylic.jpg) |

### Coding agent

| Solid | Mica | Acrylic |
|:---:|:---:|:---:|
| ![Solid](assets/oc_solid.jpg) | ![Mica](assets/oc_mica.jpg) | ![Acrylic](assets/oc_acrylic.jpg) |

### Close confirmation

| Solid | Mica | Acrylic |
|:---:|:---:|:---:|
| ![Solid](assets/exit_solid.jpg) | ![Mica](assets/exit_mica.jpg) | ![Acrylic](assets/exit_acrylic.jpg) |

</details>

## Symptoms

- **Modern Windows shell.** Frameless winit/egui host, native caption buttons, draggable reorderable
  tabs, profile accents, and a Settings tab backed by `%APPDATA%\illness\config.toml`.
- **Window materials.** Solid by default; switch to Mica (Windows 11) or Acrylic in Settings. Falls
  back cleanly to Solid when transparency effects are disabled.
- **Fast, crisp text.** Instanced GPU glyph renderer drawing pixel-snapped, hinted glyphs from a
  nearest-sampled physical-pixel atlas (plus color emoji and a CPU grayscale fallback). No ClearType
  fringing; wide cells, combining marks, underline/strikethrough, and all cursor shapes supported.
- **Smart links &amp; search.** Ctrl-hover shows a Fluent URL tooltip for OSC 8 hyperlinks and
  plain URLs (including soft-wrapped URLs and balanced parentheses). Full-scrollback literal or regex
  search reports accurate `current/total` match counts across scrollback.
- **Safe input &amp; pasting.** Full xterm key/mouse encoding, Windows AltGr and dead-key support,
  bracketed paste, control-character sanitization, and a Windows Terminal-style **multi-line paste
  confirmation dialog** when bracketed paste is off. `Ctrl+C` always goes straight to the shell.
- **Power tools.** Command palette, seven built-in themes (including a high-contrast Light theme),
  10,000-line scrollback with a draggable scrollbar, live profile editing, and recovery cards for
  shells that fail to start.

## Prescription

| Action | Shortcut |
| --- | --- |
| New / close tab | `Ctrl+Shift+T` / `Ctrl+Shift+W` |
| Switch tab | `Ctrl+Tab` / `Ctrl+Shift+Tab`, or `Ctrl+1` … `Ctrl+9` |
| Palette / find / settings | `Ctrl+Shift+P` / `Ctrl+Shift+F` / `Ctrl+,` |
| Copy / paste | `Ctrl+Shift+C` / `Ctrl+Shift+V`, or `Ctrl+Insert` / `Shift+Insert` |
| Font size | `Ctrl+=` (`Ctrl++`) / `Ctrl+-` / `Ctrl+0` |
| Scroll | Mouse wheel, or drag the scrollbar |

All shortcuts in the new-tab dropdown automatically reflect your custom bindings. Plain `Ctrl+C` is
never hijacked — the terminal owns it.

### Safety rails

- **Close confirmation.** Closing a live terminal tab or a window with multiple tabs asks first,
  staying tied to the original tab so cancelling never drops your session.
- **Multi-line paste warning.** When bracketed paste is off, pasting newlines or control characters
  opens a Fluent confirmation card with a sanitized monospace preview (toggleable in Settings →
  Behavior via `warn_multiline_paste`).
- **Search.** Case-insensitive literal by default. Toggle **Match Case** (`Alt+C`) or **Regular
  Expression** (`Alt+R`). The counter shows `current/total` matches across the entire scrollback
  buffer; `Enter` / `Shift+Enter` wrap smoothly and highlight the active match. Invalid regexes
  show their error and `0/0`.

<details>
<summary><b>Custom keybindings</b> — All 21 action IDs &amp; default TOML map</summary>

<br>

A chord combines any of `Ctrl`, `Alt`, and `Shift` with one non-modifier key (order and case do not
matter). Valid edits apply immediately in Settings. Aliases: `Control`/`Cmd`/`Command` → `Ctrl`,
`Option` → `Alt`, `return` → `enter`, `esc` → `escape`, `del` → `delete`, and `+` is spelled `plus`.

Supported keys: ASCII letters/digits, `F1`–`F24`, `up`, `down`, `left`, `right`, `enter`, `escape`,
`tab`, `space`, `backspace`, `insert`, `delete`, `home`, `end`, `page-up`, `page-down`, `plus`,
`,`, `-`, `=`, `.`, `;`, `/`, `\`, `'`, `` ` ``, `[`, and `]`.

```toml
[keybindings]
new-tab = "ctrl+shift+t"
close-tab = "ctrl+shift+w"
next-tab = "ctrl+tab"
prev-tab = "ctrl+shift+tab"
select-tab-1 = "ctrl+1"
select-tab-2 = "ctrl+2"
select-tab-3 = "ctrl+3"
select-tab-4 = "ctrl+4"
select-tab-5 = "ctrl+5"
select-tab-6 = "ctrl+6"
select-tab-7 = "ctrl+7"
select-tab-8 = "ctrl+8"
select-tab-9 = "ctrl+9"
palette = "ctrl+shift+p"
search = "ctrl+shift+f"
settings = "ctrl+,"
zoom-in = "ctrl+="
zoom-out = "ctrl+-"
zoom-reset = "ctrl+0"
copy = "ctrl+shift+c"
paste = "ctrl+shift+v"
```

`Ctrl+Insert` and `Shift+Insert` remain copy/paste aliases independently of this map. Plain `Ctrl+C`
is not configurable as Copy.

</details>

<details>
<summary><b>IME &amp; accessibility details</b></summary>

<br>

- **IME composition.** Preedit text renders as a local UI overlay at the cursor with an opaque
  background and accent underline on the active range — nothing goes to the PTY until you commit,
  and CJK fallback glyphs never bloat the terminal atlas. Matching app shortcuts are swallowed
  during composition while the commit itself still lands in the shell.
- **AccessKit tree.** When accessibility is active, the visible terminal exposes a read-only
  **Terminal** node with **TextRun** children per row, scoped by tab ID so stale requests cannot
  leak across tabs. Supports focus and cell-aligned text selection (including wide and combining
  characters). It is output navigation, not an editable control or live-region stream.

</details>

## Dosage

### Building from source

```pwsh
cargo run -p illness            # debug run
cargo build -p illness --release # release binary -> target\release\illness.exe
```

Release builds use the Windows GUI subsystem, so double-clicking `illness.exe` opens Illness
directly with no stray console window.

### Opening a folder

```pwsh
illness.exe "E:\Files"
illness.exe C:\CLI
```

With **New tabs inherit current folder** on (default, `inherit_cwd = true`), new tabs open in the
active shell's directory. Launching from the Start Menu or desktop starts in `%USERPROFILE%`;
launching from a console honors that console's directory.

<details>
<summary><b>How folder tracking &amp; PowerShell hooks work</b></summary>

<br>

- **PowerShell 7** chains into `LocationChangedAction` (preserving any pre-existing handler you
  already installed) without touching `prompt`.
- **Windows PowerShell 5.1** wraps only the built-in default prompt so custom prompts keep their
  `$?` intact.
- **Live cwd lookup** reads the shell's PEB directly. Local paths probe inline on the spawn worker;
  network paths use a small probe pool with per-tab deadlines and cancellation tokens so a dead UNC
  share never freezes startup. A shell that fails to start within 10 seconds shows a recovery card.

</details>

<details>
<summary><b>Windows installer &amp; Explorer context menu</b></summary>

<br>

Don't want to build? Grab `illness_0.3.0_x64-setup.exe` from
**[Releases](https://github.com/Simulp/Illness/releases)**.

To build it yourself (produces `dist\illness_0.3.0_x64-setup.exe`, ~2–3 min warm):

1. Install the packager once: `cargo install cargo-packager --version 0.11.8 --locked`
2. Ensure the Windows SDK (*Windows SDK for Desktop C++ x64 Apps*) is installed for `makeappx.exe`.
3. Run `.\apps\illness\build-installer.ps1`.
4. Run `dist\illness_0.3.0_x64-setup.exe` (per-machine install to `%ProgramFiles%\Illness`).

This executes four phases: `packaging\msix\build.ps1` (COM server DLL) → `makeappx pack`
(`dist\illness_explorer_command_injector.appx`) → `cargo packager --release` → NSIS compile.

**Two context-menu mechanisms:**

- **Classic registry verbs (*Show more options*).** Written to `HKLM\Software\Classes` for folders,
  folder backgrounds, and drive roots by the per-machine installer so every user gets them right away.
- **Windows 11 short menu.** Provided by the sparse MSIX package (`Simulp.Illness`) and
  `illness_explorer_command_injector.dll` inside `$INSTDIR\appx`. On Windows 11 (22000+), the
  installer tries the packed `.appx` first and falls back to loose registration (which requires
  Developer Mode). Neither is fatal if unavailable — the classic verbs keep working.

```pwsh
illness.exe --register-context-menu      # write the current copy's verbs
illness.exe --unregister-context-menu    # remove HKCU fallback and HKLM keys (elevate for HKLM)
```

Normal launches only touch context-menu keys when running from `%ProgramFiles%`,
`%ProgramFiles(x86)%`, or `%LOCALAPPDATA%\Programs`; debug, temp, or USB copies never hijack an
installed menu. To uninstall, use **Settings → Apps → Illness** (`%APPDATA%\illness` survives unless
you opt to delete it).

If the short-menu entry is missing: check *Show more options*, restart Explorer once, or confirm
`Get-AppxPackage -Name Simulp.Illness` reports `Status: Ok`. See `packaging/msix/README.md` for
signing details.

</details>

## Side effects

Configuration lives at `%APPDATA%\illness\config.toml`. Settings edits apply immediately and save
after a short debounce (plus once more on exit). Profiles are auto-detected for PowerShell 7,
Windows PowerShell, Command Prompt, and WSL.

<details>
<summary><b>Profile arguments &amp; external config reloads</b></summary>

<br>

- **Profile arguments.** One argument per line. Spaces (including leading/trailing) stay inside that
  argument — no shell quoting or splitting is performed. Blank lines count as empty arguments unless
  the whole box is empty. Changes apply to newly spawned tabs.
- **Hot reload.** External edits to `config.toml` update themes, fonts, materials, backgrounds,
  padding, copy-on-select, keybindings, Shift+Enter behavior, cursor blink, close confirmation, and
  multi-line paste warnings in place. Scrollback, cursor shape, and folder inheritance apply to new
  tabs. Reloads pause while Settings is active or a save is pending.
- **Recovery.** Bad external edits report an error and keep your live config without resetting or
  writing a backup. Unreadable or invalid configs at startup fall back to defaults and preserve the
  original as `config.toml.bak` (without overwriting an existing backup).

</details>

## Contraindications

- No split panes, no vi mode, no sixel or kitty graphics. This dose is deliberately narrow.
- No tested Unix build. The code compiles toward one; nobody has promised it works.
- Native materials need Windows transparency effects. Without them, Solid.
- Mica's Desktop mode is a rebuilt wallpaper snapshot, not continuous live blur.
- The VT core is Alacritty's, so escape-sequence coverage and its gaps are theirs.

## Latency workarounds

Illness pins ConPTY to the inbox `conhost.exe` (ignoring any `conpty.dll` on `PATH` from other
terminals that spawns the slower `OpenConsole.exe`) and boosts the shell's own threads and console
host to above-normal priority — dropping echo latency on a saturated machine from ~302 ms to ~30 ms.

<details>
<summary><b>Environment variables &amp; measurement details</b></summary>

<br>

- **`ILLNESS_CONPTY=auto`**: Leaves the DLL search path alone instead of pinning ConPTY to
  `System32`.
- **`ILLNESS_NO_PRIORITY_BOOST=1`**: Disables above-normal thread priority boosting (`0`, `false`,
  `no`, `off`, and unset keep it enabled). Boosting is applied per thread (not per process) so
  child builds started inside Illness still run at normal priority.
- **Benchmarking:** Echo latency is measured with `crates/illness-term/examples/latency_probe.rs`.

</details>

## Prognosis

Apache-2.0 OR MIT. See `NOTICE` for upstream attribution, `THIRD-PARTY-LICENSES.md` for every Rust
dependency and its license text, and `assets/fonts/` for Cascadia Code and Inter.

## AI Disclosure

DeepSeek v4.1 Flash 1017 was used extensively for development.
