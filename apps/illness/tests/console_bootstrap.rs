#![cfg(target_os = "windows")]

use std::ffi::OsStr;
use std::io::Write;
#[cfg(debug_assertions)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
#[cfg(not(debug_assertions))]
use std::time::Instant;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(not(debug_assertions))]
use illness_term::{GridSize, Session, SpawnSpec};

const BOOTSTRAP: &str = "--console-bootstrap";
const HELPER_ACTION: &str = "ILLNESS_CONSOLE_BOOTSTRAP_TEST_ACTION";
const ENV_SENTINEL: &str = "ILLNESS_CONSOLE_BOOTSTRAP_ENV_SENTINEL";
const HELPER_TEST: &str = "console_bootstrap_child_helper";
const PROCESS_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(debug_assertions)]
const BASELINE_CONSOLE_MODE: u32 = 0x0001 | 0x0002 | 0x0040 | 0x0080;
#[cfg(debug_assertions)]
const VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "illness-console-bootstrap-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&path).expect("create isolated test directory");
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn bootstrap_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_illness"));
    command.arg(BOOTSTRAP).arg("--");
    command
}

#[cfg(debug_assertions)]
fn powershell_command() -> Command {
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
    ]);
    command
}

fn kill_by_pid(pid: u32) -> std::io::Result<Output> {
    Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .output()
}

fn run_bounded(command: Command) -> Output {
    run_bounded_watched(command, None)
}

fn run_bounded_watched(mut command: Command, watched_pid_file: Option<&Path>) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().expect("spawn test child");
    let pid = child.id();
    let (sender, receiver) = mpsc::sync_channel(1);
    let waiter = thread::spawn(move || {
        let result = child.wait_with_output();
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(PROCESS_TIMEOUT) {
        Ok(result) => {
            let output = result.expect("wait for test child");
            waiter.join().expect("child waiter thread");
            output
        }
        Err(error) => {
            // The old CLI interprets the flag as an ordinary run and opens a UI.
            // Kill only processes this test started, by their exact PIDs.
            let nested = watched_pid_file.and_then(|path| {
                std::fs::read_to_string(path)
                    .ok()?
                    .trim()
                    .parse::<u32>()
                    .ok()
            });
            let nested_killed = nested.map(kill_by_pid);
            let killed = kill_by_pid(pid);
            let cleaned_up = receiver.recv_timeout(Duration::from_secs(2)).is_ok();
            if cleaned_up {
                let _ = waiter.join();
            } else {
                drop(waiter);
            }
            panic!(
                "child process {pid} exceeded {PROCESS_TIMEOUT:?}: {error}; nested={nested:?}; nested_killed={nested_killed:?}; kill={killed:?}; cleaned_up={cleaned_up}"
            );
        }
    }
}

fn helper_command(action: &str) -> Command {
    let mut command = bootstrap_command();
    command
        .arg(std::env::current_exe().expect("integration test executable"))
        .args(["--exact", HELPER_TEST, "--nocapture"])
        .env(HELPER_ACTION, action);
    command
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("UTF-8 child output")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn console_bootstrap_child_helper() {
    let Some(action) = std::env::var_os(HELPER_ACTION) else {
        return;
    };
    let mut out = std::io::stdout().lock();
    match action.to_str() {
        Some("arguments") => {
            for argument in std::env::args_os().skip(1) {
                writeln!(out, "ARG:{}", argument.to_string_lossy()).expect("write arguments");
            }
            out.flush().expect("flush arguments");
            std::process::exit(23);
        }
        Some("context") => {
            writeln!(
                out,
                "CWD:{}",
                std::env::current_dir().expect("child cwd").display()
            )
            .expect("write cwd");
            writeln!(
                out,
                "ENV:{}",
                std::env::var_os(ENV_SENTINEL)
                    .expect("inherited sentinel")
                    .to_string_lossy()
            )
            .expect("write environment");
        }
        _ => panic!("unknown helper action"),
    }
}

#[test]
fn console_bootstrap_forwards_arguments_and_exit_code() {
    let values = [
        OsStr::new("two words"),
        OsStr::new("literal \"quotes\" 雪"),
        OsStr::new("--help"),
        OsStr::new("--config"),
    ];
    let mut command = helper_command("arguments");
    let mut expected = vec![
        "--exact".to_owned(),
        HELPER_TEST.to_owned(),
        "--nocapture".to_owned(),
    ];
    for value in values {
        command.arg("--skip").arg(value);
        expected.push("--skip".to_owned());
        expected.push(value.to_string_lossy().into_owned());
    }
    let output = run_bounded(command);

    assert_eq!(
        output.status.code(),
        Some(23),
        "stderr: {}",
        stderr(&output)
    );
    let actual = stdout(&output)
        .lines()
        .filter_map(|line| line.strip_prefix("ARG:").map(str::to_owned))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
}

#[test]
fn console_bootstrap_preserves_cwd_and_environment() {
    let temp = TestDir::new("context");
    let sentinel = format!("inherited-雪-{}", std::process::id());
    let mut command = helper_command("context");
    command.current_dir(&temp.0).env(ENV_SENTINEL, &sentinel);
    let output = run_bounded(command);

    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    let cwd = text
        .lines()
        .find_map(|line| line.strip_prefix("CWD:"))
        .expect("child cwd");
    let environment = text
        .lines()
        .find_map(|line| line.strip_prefix("ENV:"))
        .expect("child environment");
    assert_eq!(Path::new(cwd), temp.0);
    assert_eq!(environment, sentinel);
}

#[cfg(debug_assertions)]
const CONSOLE_MODE_SCRIPT: &str = r#"
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateSet("Drive", "Get")]
    [string]$Action,
    [Parameter(Position = 1)]
    [uint32]$Baseline = 195,
    [Parameter(Position = 2)]
    [string]$Illness,
    [Parameter(Position = 3)]
    [string]$PidPath,
    [Parameter(Position = 4)]
    [string]$ResultPath
)
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class ConsoleNative {
    [DllImport("kernel32.dll")]
    public static extern IntPtr GetStdHandle(int handle);
    [DllImport("kernel32.dll")]
    public static extern bool SetStdHandle(int handle, IntPtr value);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr CreateFileW(
        string name, uint access, uint share, IntPtr security,
        uint creation, uint flags, IntPtr template);
    [DllImport("kernel32.dll")]
    public static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")]
    public static extern bool SetHandleInformation(IntPtr handle, uint mask, uint flags);
    [DllImport("kernel32.dll")]
    public static extern bool GetConsoleMode(IntPtr handle, out uint mode);
    [DllImport("kernel32.dll")]
    public static extern bool SetConsoleMode(IntPtr handle, uint mode);
}
"@
if ($Action -eq "Get") {
    [uint32]$mode = 0
    $handle = [ConsoleNative]::GetStdHandle(-10)
    if (-not [ConsoleNative]::GetConsoleMode($handle, [ref]$mode)) {
        [Console]::Error.WriteLine("GetConsoleMode failed")
        exit 81
    }
    [Console]::Out.WriteLine([uint32]$mode)
    exit 0
}

$handle = [ConsoleNative]::CreateFileW('CONIN$', [uint32]3221225472, [uint32]3, [IntPtr]::Zero, [uint32]3, [uint32]0, [IntPtr]::Zero)
if ($handle -eq [IntPtr]::Zero -or $handle -eq [IntPtr]::new(-1)) {
    $lastError = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
    [Console]::Error.WriteLine("CreateFileW(CONIN$) failed: handle=$handle error=$lastError")
    exit 84
}
if (-not [ConsoleNative]::SetHandleInformation($handle, [uint32]1, [uint32]1)) {
    [Console]::Error.WriteLine("SetHandleInformation(CONIN$) failed")
    exit 87
}
[void][ConsoleNative]::SetStdHandle(-10, $handle)
[uint32]$original = 0
if (-not [ConsoleNative]::GetConsoleMode($handle, [ref]$original)) {
    [Console]::Error.WriteLine("GetConsoleMode baseline failed")
    exit 85
}
try {
    if (-not [ConsoleNative]::SetConsoleMode($handle, $Baseline)) {
        [Console]::Error.WriteLine("SetConsoleMode baseline failed")
        exit 86
    }
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $Illness
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.Arguments = "--console-bootstrap -- powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$PSCommandPath`" Get"
    $process = [Diagnostics.Process]::Start($start)
    Set-Content -LiteralPath $PidPath -Value $process.Id -NoNewline -Encoding Ascii
    $childOutput = $process.StandardOutput.ReadToEnd()
    $childErrors = $process.StandardError.ReadToEnd()
    $process.WaitForExit()
    $resultText = "CHILD_MODE:$($childOutput.Trim())`r`nCHILD_STDERR:$($childErrors.Trim())`r`nCHILD_EXIT:$($process.ExitCode)"
    Set-Content -LiteralPath $ResultPath -Encoding UTF8 -NoNewline -Value $resultText
    exit $process.ExitCode
} finally {
    [void][ConsoleNative]::SetConsoleMode($handle, $original)
    [void][ConsoleNative]::CloseHandle($handle)
}
"#;

// The release app uses the GUI subsystem and no longer runs as ConPTY's first
// child; its shell path is covered by the release-only direct ConPTY test below.
#[cfg(debug_assertions)]
#[test]
fn console_bootstrap_sets_vt_and_preserves_other_mode_bits() {
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

    let temp = TestDir::new("mode");
    let script = temp.0.join("console mode probe.ps1");
    let pid_file = temp.0.join("bootstrap.pid");
    let result_file = temp.0.join("child output.txt");
    std::fs::write(&script, CONSOLE_MODE_SCRIPT).expect("write console probe");
    let mut command = powershell_command();
    command
        .arg("-File")
        .arg(&script)
        .arg("Drive")
        .arg(BASELINE_CONSOLE_MODE.to_string())
        .arg(env!("CARGO_BIN_EXE_illness"))
        .arg(&pid_file)
        .arg(&result_file)
        .creation_flags(CREATE_NEW_CONSOLE);
    let output = run_bounded_watched(command, Some(&pid_file));

    let outer_output = stdout(&output);
    let outer_errors = stderr(&output);
    let text = std::fs::read_to_string(&result_file).unwrap_or_else(|error| {
        panic!(
            "missing captured child output {error}; stdout: {outer_output}; stderr: {outer_errors}"
        )
    });
    assert!(
        output.status.success(),
        "child output: {text}; stdout: {outer_output}; stderr: {outer_errors}"
    );
    let mode_text = text
        .trim_start_matches('\u{feff}')
        .lines()
        .find_map(|line| line.strip_prefix("CHILD_MODE:"))
        .unwrap_or_else(|| panic!("missing child mode output: {text}; stderr: {outer_errors}"));
    let mode = mode_text.trim().parse::<u32>().unwrap_or_else(|error| {
        panic!(
            "invalid child mode {mode_text:?} in {text:?}; stderr: {outer_errors}; error: {error}"
        )
    });
    assert!(
        mode & VIRTUAL_TERMINAL_INPUT != 0,
        "VT input was not enabled"
    );
    assert_eq!(mode, BASELINE_CONSOLE_MODE | VIRTUAL_TERMINAL_INPUT);
}

#[test]
fn console_bootstrap_rejects_missing_program_without_opening_ui() {
    let output = run_bounded(bootstrap_command());
    assert!(!output.status.success());
    assert!(!stderr(&output).contains("panicked"));
}

/// Exercise a release shell directly under ConPTY. This catches the GUI
/// subsystem wrapper regression and verifies input, argv, cwd, and environment.
#[cfg(not(debug_assertions))]
#[test]
fn release_shell_runs_inside_conpty_with_input_and_spawn_context() {
    use std::sync::Arc;

    const SCRIPT: &str = r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class ConsoleProbe {
    [DllImport("kernel32.dll")]
    public static extern IntPtr GetStdHandle(int kind);
    [DllImport("kernel32.dll")]
    public static extern bool GetConsoleMode(IntPtr handle, out uint mode);
}
"@
[uint32]$mode = 0
$handle = [ConsoleProbe]::GetStdHandle(-10)
if (-not [ConsoleProbe]::GetConsoleMode($handle, [ref]$mode)) {
    [Console]::Out.Write('NO_CONSOLE_HANDLE')
    exit 91
}
$json = ConvertTo-Json -InputObject @($args) -Compress
[IO.File]::WriteAllText($env:ILLNESS_ARGV_RESULT, $json, [Text.UTF8Encoding]::new($false))
[IO.File]::WriteAllText($env:ILLNESS_ARGV_RESULT + '.cwd', $PWD.Path, [Text.UTF8Encoding]::new($false))
[IO.File]::WriteAllText($env:ILLNESS_ARGV_RESULT + '.env', $env:ILLNESS_PROBE_ENV, [Text.UTF8Encoding]::new($false))
[Console]::Out.WriteLine("CONSOLE_MODE:$mode")
[Console]::Out.WriteLine('READY')
$inputText = [Console]::ReadLine()
[Console]::Out.WriteLine("INPUT_OK:$inputText")
"#;

    let directory = TestDir::new("release-conpty");
    let script = directory.0.join("pseudoconsole probe.ps1");
    let argv_result = directory.0.join("argv.json");
    std::fs::write(&script, SCRIPT).expect("write pseudoconsole probe");
    let session = Session::spawn(
        SpawnSpec {
            program: "powershell.exe".to_owned(),
            args: vec![
                "-NoLogo".to_owned(),
                "-NoProfile".to_owned(),
                "-ExecutionPolicy".to_owned(),
                "Bypass".to_owned(),
                "-File".to_owned(),
                script.to_string_lossy().into_owned(),
                "--skip".to_owned(),
                String::new(),
                "--skip".to_owned(),
                "literal \"quotes\" snow".to_owned(),
                "folder with space\\".to_owned(),
            ],
            cwd: Some(directory.0.clone()),
            env: vec![
                (
                    "ILLNESS_ARGV_RESULT".to_owned(),
                    argv_result.to_string_lossy().into_owned(),
                ),
                ("ILLNESS_PROBE_ENV".to_owned(), "preserved".to_owned()),
            ],
            ..SpawnSpec::default()
        },
        GridSize::new(100, 10),
        (8, 16),
        Arc::new(|| {}),
    )
    .expect("spawn release PowerShell directly under ConPTY");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut text = String::new();
    let mut sent_input = false;
    let mut exit_code = None;
    while Instant::now() < deadline {
        text = session
            .snapshot()
            .cells
            .iter()
            .map(|cell| cell.ch)
            .collect();
        if text.contains("READY") && !sent_input {
            session.write(b"input marker\r");
            sent_input = true;
        }
        exit_code = session
            .events()
            .try_iter()
            .find_map(|event| match event {
                illness_term::SessionEvent::ChildExit(code) => Some(code),
                _ => None,
            })
            .or(exit_code);
        if text.contains("INPUT_OK:input marker") && exit_code.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    assert!(
        !text.contains("NO_CONSOLE_HANDLE"),
        "PowerShell did not receive a console input handle: {text:?}"
    );
    let _mode = text
        .split_once("CONSOLE_MODE:")
        .and_then(|(_, tail)| {
            tail.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u32>()
                .ok()
        })
        .unwrap_or_else(|| panic!("PowerShell did not report its console mode: {text:?}"));
    assert!(
        text.contains("INPUT_OK:input marker"),
        "PowerShell did not receive terminal input: {text:?}"
    );
    assert_eq!(exit_code, Some(0), "shell exit status did not reach ConPTY");
    let argv_json = std::fs::read_to_string(&argv_result).unwrap_or_else(|error| {
        panic!("PowerShell did not write the argument probe file: {error}; output={text:?}")
    });
    assert_eq!(
        argv_json, r#"["--skip","","--skip","literal \"quotes\" snow","folder with space\\"]"#,
        "direct ConPTY launch must preserve empty arguments, embedded quotes, Unicode, and trailing slashes"
    );
    assert_eq!(
        std::fs::read_to_string(argv_result.with_extension("json.cwd")).unwrap(),
        directory.0.to_string_lossy()
    );
    assert_eq!(
        std::fs::read_to_string(argv_result.with_extension("json.env")).unwrap(),
        "preserved"
    );
}
