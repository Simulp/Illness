#![cfg(target_os = "windows")]

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use illness_core::{Config, Material, Theme};
use illness_term::{GridSize, Session, SpawnSpec};
use illness_ui::{CellMetrics, GlyphAtlas, TerminalView, Tokens, fonts};

struct RenderState<'a> {
    ctx: &'a egui::Context,
    view: &'a mut TerminalView,
    session: &'a Session,
    theme: &'a Theme,
    config: &'a Config,
    tokens: &'a Tokens,
    atlas: &'a mut GlyphAtlas,
}

fn show_pass(state: &mut RenderState<'_>, events: Vec<egui::Event>, time: f64, screen: egui::Rect) {
    let RenderState {
        ctx,
        view,
        session,
        theme,
        config,
        tokens,
        atlas,
    } = state;
    let mut output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            events,
            time: Some(time),
            ..egui::RawInput::default()
        },
        |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    view.show(
                        ui,
                        session,
                        theme,
                        config,
                        tokens,
                        atlas,
                        None,
                        Material::Solid,
                    );
                });
        },
    );
    output.textures_delta.clear();
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "illness-early-mouse-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("create early-mouse fixture directory");
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct SessionGuard(Session);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.0.shutdown();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.0.is_exited() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !self.0.is_exited()
            && let Some(pid) = self.0.child_pid()
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .output();
        }
    }
}

const EARLY_MOUSE_SCRIPT: &str = r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class EarlyMouseConsole
{
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr GetStdHandle(int handle);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetConsoleMode(IntPtr handle, out uint mode);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool SetConsoleMode(IntPtr handle, uint mode);

    public static void RequireRawVirtualInput()
    {
        IntPtr input = GetStdHandle(-10);
        uint mode;
        if (input == IntPtr.Zero || input == new IntPtr(-1) || !GetConsoleMode(input, out mode))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        if (!SetConsoleMode(input, mode & ~7u) || !GetConsoleMode(input, out mode))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        if ((mode & 0x0200u) == 0)
            throw new InvalidOperationException("ENABLE_VIRTUAL_TERMINAL_INPUT is missing");
    }
}
"@
$csi = [string][char]27 + '['
[Console]::Out.Write("${csi}?1049h${csi}?1000h${csi}?1002h${csi}?1003h${csi}?1004h${csi}?1006h")
[Console]::Out.Flush()
[EarlyMouseConsole]::RequireRawVirtualInput()
[Console]::Out.Write('EARLY_READY')
[Console]::Out.Flush()
$report = New-Object System.Text.StringBuilder
while ($true) {
    $value = [Console]::In.Read()
    if ($value -lt 0) { exit 3 }
    [void]$report.Append([char]$value)
    if ([char]$value -eq 'M') { break }
}
$text = $report.ToString().Replace([string][char]27, 'ESC')
[Console]::Out.Write("INPUT:$text")
[Console]::Out.Flush()
"#;

#[test]
fn early_mouse_decset_reaches_alacritty_and_child() {
    let directory = TestDir::new();
    let script = directory.0.join("early-mouse.ps1");
    std::fs::write(&script, EARLY_MOUSE_SCRIPT).expect("write early-mouse fixture");
    let session = SessionGuard(
        Session::spawn(
            SpawnSpec {
                program: env!("CARGO_BIN_EXE_illness").to_owned(),
                args: vec![
                    "--console-bootstrap".to_owned(),
                    "--".to_owned(),
                    "powershell.exe".to_owned(),
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-ExecutionPolicy".to_owned(),
                    "Bypass".to_owned(),
                    "-File".to_owned(),
                    script.to_string_lossy().into_owned(),
                ],
                cwd: Some(directory.0.clone()),
                ..SpawnSpec::default()
            },
            GridSize::new(80, 24),
            (8, 16),
            Arc::new(|| {}),
        )
        .expect("spawn real early-mouse fixture"),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut negotiated = false;
    let mut sent = false;
    let mut text = String::new();
    let mut modes = session.0.term_modes();
    while Instant::now() < deadline {
        modes = session.0.term_modes();
        text = session
            .0
            .snapshot()
            .cells
            .iter()
            .map(|cell| cell.ch)
            .collect();
        negotiated = modes.alternate_screen
            && modes.mouse_reporting
            && modes.mouse_motion
            && modes.focus_reporting
            && modes.sgr_mouse
            && text.contains("EARLY_READY");
        if negotiated && !sent {
            session.0.write(b"\x1b[<0;1;1M");
            sent = true;
        }
        if text.contains("INPUT:ESC[<0;1;1M") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        negotiated,
        "early mode negotiation failed: {modes:?}; {text:?}"
    );
    assert!(sent, "the child never acknowledged raw VT mode: {text:?}");
    assert!(
        text.contains("INPUT:ESC[<0;1;1M"),
        "the exact SGR input did not reach the child: {text:?}"
    );
}

#[test]
fn wheel_view_sends_sgr_not_arrows() {
    let session = Session::without_pty(20, 5, None);
    session.feed_for_test(b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1004h\x1b[?1006h");

    let ctx = egui::Context::default();
    let mut atlas = GlyphAtlas::new(&ctx, fonts::CASCADIA_MONO, 14.0, 1.0);
    let theme = Theme::by_name("Illness Dark");
    let config = Config {
        padding: 0.0,
        ..Config::default()
    };
    let tokens = Tokens::from_theme(theme);
    let CellMetrics { width, height, .. } = atlas.metrics();
    let screen =
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width * 20.0, height * 5.0));
    let pointer = egui::pos2(width * 3.5, height * 1.5);
    let mut view = TerminalView::default();
    let mut render_state = RenderState {
        ctx: &ctx,
        view: &mut view,
        session: &session,
        theme,
        config: &config,
        tokens: &tokens,
        atlas: &mut atlas,
    };

    show_pass(&mut render_state, Vec::new(), 0.01, screen);
    show_pass(
        &mut render_state,
        vec![egui::Event::PointerMoved(pointer)],
        0.02,
        screen,
    );
    let motion = session.take_captured_writes_for_test();
    assert_eq!(
        motion, b"\x1b[<35;4;2M",
        "warm hover is drained before wheel input"
    );

    for (index, (delta, expected)) in [
        (1.0, b"\x1b[<64;4;2M".as_slice()),
        (-1.0, b"\x1b[<65;4;2M".as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        show_pass(
            &mut render_state,
            vec![
                egui::Event::PointerMoved(pointer),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, delta),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            0.03 + index as f64 * 0.01,
            screen,
        );
        let writes = session.take_captured_writes_for_test();
        assert_eq!(writes, expected, "wheel must be reported only as SGR");
        assert!(
            !writes
                .windows(2)
                .any(|pair| pair == b"\x1b[A" || pair == b"\x1b[B")
        );
        assert!(
            session.take_captured_writes_for_test().is_empty(),
            "drain consumes writes once"
        );
    }
}
