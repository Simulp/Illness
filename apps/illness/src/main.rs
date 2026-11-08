#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod backdrop;
mod host;
mod platform;

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// A startup folder probe must not freeze the process on an offline UNC path.
const STARTUP_PATH_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Initialise stderr logging in debug builds and a file log in release builds,
/// where no console exists. Logging failures must never block startup.
fn init_logging() {
    #[cfg(debug_assertions)]
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    #[cfg(not(debug_assertions))]
    install_file_logger();
}

/// Append release logs to `%LOCALAPPDATA%\illness\illness.log`. If the file
/// cannot be opened the app still starts; only diagnostics are lost.
#[cfg(not(debug_assertions))]
fn install_file_logger() {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::Mutex;

    struct FileLogger {
        file: Mutex<std::fs::File>,
    }

    impl log::Log for FileLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::max_level()
        }

        fn log(&self, record: &log::Record<'_>) {
            if !self.enabled(record.metadata()) {
                return;
            }
            let Ok(mut file) = self.file.lock() else {
                return;
            };
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0);
            let _ = writeln!(
                file,
                "{seconds} [{}] {}: {}",
                record.level(),
                record.target(),
                record.args()
            );
        }

        fn flush(&self) {
            if let Ok(mut file) = self.file.lock() {
                let _ = file.flush();
            }
        }
    }

    let directory = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .map(|base| base.join("illness"))
        .unwrap_or_else(|| std::env::temp_dir().join("illness"));
    if std::fs::create_dir_all(&directory).is_err() {
        return;
    }
    let path = directory.join("illness.log");
    let Ok(file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    if log::set_boxed_logger(Box::new(FileLogger {
        file: Mutex::new(file),
    }))
    .is_ok()
    {
        // Default to info. `ILLNESS_LOG=trace` enables presentation-rate and
        // surface-cost measurements in release builds.
        let level = std::env::var("ILLNESS_LOG")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(log::LevelFilter::Info);
        log::set_max_level(level);
    }
}

/// Decode the bundled PNG icon; a missing or corrupt icon must not prevent startup.
fn load_icon() -> Option<egui::IconData> {
    const ICON_PNG: &[u8] = include_bytes!("../../../assets/illness.png");

    match image::load_from_memory(ICON_PNG) {
        Ok(image) => {
            let rgba = image.to_rgba8();
            let (width, height) = rgba.dimensions();
            Some(egui::IconData {
                rgba: rgba.into_raw(),
                width,
                height,
            })
        }
        Err(error) => {
            log::warn!("failed to decode assets/illness.png: {error}");
            None
        }
    }
}

/// What the command line asks the process to do.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Startup {
    /// Open the terminal with the optional launch directory and selected config.
    Run {
        folder: Option<PathBuf>,
        config: Option<PathBuf>,
    },
    /// Register the per-user Explorer verbs without opening a window.
    RegisterContextMenu,
    /// Remove the per-user Explorer verbs without opening a window.
    UnregisterContextMenu,
    Help,
}

const HELP_TEXT: &str = "Illness Terminal\n\nUsage: illness [OPTIONS] [FOLDER]\n\nOptions:\n    --config <FILE>              Load and save configuration at FILE\n    --register-context-menu      Register the folder context-menu command\n    --unregister-context-menu    Unregister the folder context-menu command\n    --help                       Print this help and exit\n\nArguments:\n    [FOLDER]                    Start the first shell in this directory\n";

/// Parse the command line, ignoring the executable path.
///
/// Arguments are `OsString`s so non-Unicode paths survive. A positional
/// argument is used when it resolves to a directory or the probe times out: a
/// cold SMB/VPN folder must survive instead of disappearing into the process
/// directory. Files and flags are ignored rather than reported as errors. The
/// two registry flags are maintenance entry points for the installer and
/// uninstaller.
fn parse_command_line(args: impl IntoIterator<Item = OsString>) -> Result<Startup, String> {
    let args: Vec<OsString> = args.into_iter().collect();
    if args.iter().any(|argument| argument == "--help") {
        return Ok(Startup::Help);
    }

    // Validate the complete override before either probing folders or doing
    // registry maintenance. Non-Unicode paths remain OsStrings throughout.
    let mut config = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] != "--config" {
            index += 1;
            continue;
        }
        if config.is_some() {
            return Err("--config can only be specified once".to_string());
        }
        let Some(path) = args.get(index + 1) else {
            return Err("--config requires a file path".to_string());
        };
        if path.is_empty() || path.to_str().is_some_and(|path| path.starts_with("--")) {
            return Err("--config requires a file path".to_string());
        }
        config = Some(PathBuf::from(path));
        index += 2;
    }

    if args
        .iter()
        .any(|arg| arg.to_str() == Some("--unregister-context-menu"))
    {
        return Ok(Startup::UnregisterContextMenu);
    }
    if args
        .iter()
        .any(|arg| arg.to_str() == Some("--register-context-menu"))
    {
        return Ok(Startup::RegisterContextMenu);
    }

    let mut folder = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--config" {
            index += 2;
            continue;
        }
        if folder.is_none() {
            folder = directory_argument(&args[index]);
        }
        index += 1;
    }
    Ok(Startup::Run { folder, config })
}

/// Interpret one positional argument as a startup folder.
///
/// Explorer passes the placeholder as a quoted command-line argument. Windows
/// normally strips those quotes, but wrappers can leave literal quote marks,
/// and a quoted drive root such as `"C:\"` loses its final backslash to
/// command-line escaping. Directory names cannot contain `"`, so trimming
/// stray quotes is safe; restore the root slash when that trim leaves a bare
/// drive letter that still carries the quote artifact.
#[cfg(target_os = "windows")]
fn directory_argument(argument: &OsStr) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const QUOTE: u16 = b'"' as u16;
    let mut units: Vec<u16> = argument.encode_wide().collect();
    let mut removed_trailing_quote = false;
    while units.last() == Some(&QUOTE) {
        units.pop();
        removed_trailing_quote = true;
    }
    while units.first() == Some(&QUOTE) {
        units.remove(0);
    }

    let mut path = PathBuf::from(OsString::from_wide(&units));
    if removed_trailing_quote
        && let Some(text) = path.to_str()
        && is_bare_drive(text)
    {
        path = PathBuf::from(format!("{text}\\"));
    }
    let kind = platform::path_kind_with_deadline(&path, STARTUP_PATH_PROBE_TIMEOUT);
    startup_folder_from_probe(path, kind)
}

/// Keep a folder when its probe times out; only a confirmed non-directory is
/// discarded. The timeout entry is cached by the shared probe worker, so the
/// first tab does not repeat the same slow check on the UI thread.
fn startup_folder_from_probe(path: PathBuf, kind: platform::PathKind) -> Option<PathBuf> {
    match kind {
        platform::PathKind::Dir => Some(path),
        platform::PathKind::NotDir => None,
        platform::PathKind::Timeout => {
            log::warn!("startup folder probe timed out; keeping {}", path.display());
            Some(path)
        }
    }
}

/// A bare drive prefix such as `C:` with no root separator.
#[cfg(target_os = "windows")]
fn is_bare_drive(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[cfg(not(target_os = "windows"))]
fn directory_argument(argument: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(argument);
    let kind = platform::path_kind_with_deadline(&path, STARTUP_PATH_PROBE_TIMEOUT);
    startup_folder_from_probe(path, kind)
}

fn main() -> anyhow::Result<()> {
    if let Some(status) = platform::console_bootstrap_entrypoint() {
        std::process::exit(status);
    }

    let startup = match parse_command_line(std::env::args_os().skip(1)) {
        Ok(startup) => startup,
        Err(message) => {
            eprintln!("{message}\n\n{HELP_TEXT}");
            std::process::exit(2);
        }
    };
    if startup == Startup::Help {
        print!("{HELP_TEXT}");
        return Ok(());
    }

    init_logging();
    log::info!("Illness {} starting", env!("CARGO_PKG_VERSION"));

    match startup {
        Startup::RegisterContextMenu => {
            if let Err(error) = platform::register_context_menu(true) {
                log::error!("context-menu registration failed: {error:#}");
                eprintln!("Illness context-menu registration failed: {error:#}");
                std::process::exit(1);
            }
            log::info!("context menu registered");
            Ok(())
        }
        Startup::UnregisterContextMenu => {
            if let Err(error) = platform::unregister_context_menu() {
                log::error!("context-menu removal failed: {error:#}");
                eprintln!("Illness context-menu removal failed: {error:#}");
                std::process::exit(1);
            }
            log::info!("context menu removed");
            Ok(())
        }
        Startup::Help => unreachable!("help returned before logging"),
        Startup::Run { folder, config } => {
            // Explorer verbs are per-user and best-effort: a locked registry
            // must not prevent the terminal from starting. Automatic updates
            // only happen from a stable installed location; transient/dev
            // copies must not repoint an installed menu. The explicit
            // `--register-context-menu` path above is authoritative.
            if let Err(error) = platform::register_context_menu(false) {
                log::warn!("could not register the folder context menu: {error:#}");
            }
            run(folder, config)
        }
    }
}

fn run(startup_folder: Option<PathBuf>, config: Option<PathBuf>) -> anyhow::Result<()> {
    let icon = load_icon().map(Arc::new);
    let result = host::run(icon, startup_folder, config);
    if let Err(error) = &result {
        log::error!("startup failed: {error}");
        // `host::run` already reports window/surface creation failures. The
        // event-loop build and run errors only surface here, so // show the same
        // native dialog for them instead of failing silently in a GUI build.
        platform::show_startup_error(&format!("Illness could not start.\n\n{error}"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{HELP_TEXT, Startup, directory_argument, parse_command_line, platform};
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn run(startup: Result<Startup, String>) -> (Option<PathBuf>, Option<PathBuf>) {
        let Startup::Run { folder, config } = startup.expect("run startup") else {
            panic!("expected Run");
        };
        (folder, config)
    }

    #[test]
    fn positional_directory_starts_there() {
        let temp = std::env::temp_dir();
        let temp_text = temp.to_string_lossy().into_owned();
        assert_eq!(
            run(parse_command_line(args(&[
                "--ignored-flag",
                "",
                &temp_text
            ]))),
            (Some(temp), None)
        );
    }

    #[test]
    fn quoted_directory_with_spaces_is_unquoted() {
        let temp = std::env::temp_dir();
        let quoted = format!("\"{}\"", temp.display());
        assert_eq!(directory_argument(OsStr::new(&quoted)), Some(temp));
    }

    #[test]
    fn non_directories_and_unknown_flags_are_ignored() {
        let file = std::env::current_exe().expect("test executable");
        assert_eq!(
            run(parse_command_line(vec![
                OsString::from("--not-a-registry-action"),
                file.into_os_string(),
            ])),
            (None, None)
        );
    }

    #[test]
    fn maintenance_flags_never_open_a_window() {
        let temp = std::env::temp_dir();
        assert_eq!(
            parse_command_line(vec![
                temp.clone().into_os_string(),
                OsString::from("--unregister-context-menu"),
            ])
            .expect("unregister"),
            Startup::UnregisterContextMenu
        );
        assert_eq!(
            parse_command_line(vec![
                OsString::from("--register-context-menu"),
                temp.into_os_string(),
            ])
            .expect("register"),
            Startup::RegisterContextMenu
        );
    }

    #[test]
    fn help_is_side_effect_free_and_documents_config() {
        assert_eq!(
            parse_command_line(args(&["--help"])).expect("help"),
            Startup::Help
        );
        assert_eq!(
            parse_command_line(args(&["--config"])).expect_err("missing value"),
            "--config requires a file path"
        );
        assert!(HELP_TEXT.contains("--config <FILE>"));
        assert!(HELP_TEXT.contains("--help"));
        assert!(HELP_TEXT.contains("--register-context-menu"));
        assert!(HELP_TEXT.contains("--unregister-context-menu"));
    }

    #[test]
    fn config_value_is_required_and_unambiguous() {
        let first = std::env::temp_dir().join("first-config.toml");
        let second = std::env::temp_dir().join("second-config.toml");
        assert!(
            parse_command_line(vec![
                OsString::from("--config"),
                OsString::from("--register-context-menu"),
            ])
            .is_err()
        );
        assert!(
            parse_command_line(vec![
                OsString::from("--config"),
                first.into_os_string(),
                OsString::from("--config"),
                second.into_os_string(),
            ])
            .is_err()
        );
        assert!(parse_command_line(vec![OsString::from("--config"), OsString::new()]).is_err());
    }

    #[test]
    fn config_override_loads_and_saves_the_real_selected_file() {
        let dir = std::env::temp_dir().join(format!("illness-cli-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create isolated CLI directory");
        let config_path = dir.join("custom config.toml");
        std::fs::write(&config_path, "font_size = 19.5\n").expect("write selected config");
        let folder = std::env::temp_dir();
        let mut args = vec![
            OsString::from("--config"),
            config_path.clone().into_os_string(),
        ];
        args.push(folder.clone().into_os_string());
        let (actual_folder, selected) = run(parse_command_line(args));
        assert_eq!(actual_folder, Some(folder));
        assert_eq!(selected.as_deref(), Some(config_path.as_path()));
        let mut loaded =
            illness_core::Config::load_from(selected.as_deref().expect("selected config"));
        assert_eq!(loaded.font_size, 19.5);
        loaded.font_size = 23.0;
        loaded
            .save_to(selected.as_deref().expect("selected config"))
            .expect("save selected config");
        assert_eq!(
            illness_core::Config::try_load_from(&config_path)
                .expect("readback")
                .font_size,
            23.0
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn quoted_drive_root_restores_the_separator() {
        let path = directory_argument(OsStr::new("C:\"")).expect("drive root exists");
        assert_eq!(path, PathBuf::from(r"C:\"));
    }

    #[test]
    fn startup_probe_timeout_keeps_the_launch_folder() {
        let path = PathBuf::from(r"C:\cold-share");
        assert_eq!(
            super::startup_folder_from_probe(path.clone(), platform::PathKind::Dir),
            Some(path.clone())
        );
        assert_eq!(
            super::startup_folder_from_probe(path.clone(), platform::PathKind::Timeout),
            Some(path),
            "a cold SMB/VPN folder must not become the process directory"
        );
        assert_eq!(
            super::startup_folder_from_probe(PathBuf::from(r"C:\gone"), platform::PathKind::NotDir),
            None
        );
    }
}
