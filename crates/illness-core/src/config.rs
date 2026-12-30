use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::keybindings::{default_keybindings, deserialize_keybindings};
use crate::profiles::Profile;
use crate::theme::Theme;

/// Window backdrop material.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Material {
    #[default]
    Mica,
    Acrylic,
    Solid,
}

/// Terminal cursor shape.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CursorKind {
    #[default]
    Block,
    Beam,
    Underline,
}

/// What is painted behind the terminal when the window material is translucent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundMode {
    /// Follow the wallpaper Windows currently reports.
    #[default]
    Desktop,
    /// Use a user-chosen image.
    Image,
    /// Paint no backdrop; the theme background is solid.
    None,
}

/// Serde default for options that stay enabled when an older config omits
/// them.
fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: String,
    pub font_family: String,
    pub font_size: f32,
    pub line_height: f32,
    pub material: Material,
    pub background: BackgroundMode,
    pub background_path: String,
    pub background_opacity: f32,
    pub cursor: CursorKind,
    pub cursor_blink: bool,
    pub scrollback: usize,
    pub padding: f32,
    pub default_profile: String,
    pub copy_on_select: bool,
    /// Configured primary chords, keyed by stable application action ID.
    /// Legacy Ctrl+Insert/Shift+Insert aliases stay separate in input handling.
    #[serde(
        default = "default_keybindings",
        deserialize_with = "deserialize_keybindings"
    )]
    pub keybindings: BTreeMap<String, String>,
    /// Shift+Enter sends ESC + CR so TUIs insert a newline instead of
    /// submitting. `false` sends a plain CR, exactly like Enter. Missing in
    /// older configs means enabled.
    #[serde(default = "enabled_by_default")]
    pub shift_enter_newline: bool,
    /// New tabs start in the active tab's shell folder. `false` uses the
    /// launch folder instead. Missing in older configs means enabled.
    #[serde(default = "enabled_by_default")]
    pub inherit_cwd: bool,
    pub profiles: Vec<Profile>,
    /// Detected profile names the user removed or renamed away. They are
    /// filtered out when built-in profiles are merged on the next launch.
    pub hidden_profiles: Vec<String>,
    /// Draw terminal glyphs with the GPU compositor when a wgpu device is
    /// available. `false` always uses the CPU grayscale compositor.
    pub gpu_text: bool,
    /// Ask before closing the window while more than one tab is open.
    /// Missing in older configs means enabled.
    #[serde(default = "enabled_by_default")]
    pub confirm_close_with_tabs: bool,
    /// Ask before pasting text containing newlines or control characters when
    /// bracketed paste is off. Missing in older configs means enabled.
    #[serde(default = "enabled_by_default")]
    pub warn_multiline_paste: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: "Illness Dark".to_string(),
            font_family: "Cascadia Mono".to_string(),
            font_size: 16.0,
            line_height: 1.2,
            material: Material::Solid,
            background: BackgroundMode::Desktop,
            background_path: String::new(),
            background_opacity: 100.0,
            cursor: CursorKind::Block,
            cursor_blink: true,
            scrollback: 10_000,
            padding: 8.0,
            default_profile: String::new(),
            copy_on_select: false,
            keybindings: default_keybindings(),
            shift_enter_newline: true,
            inherit_cwd: true,
            profiles: Vec::new(),
            hidden_profiles: Vec::new(),
            gpu_text: true,
            confirm_close_with_tabs: true,
            warn_multiline_paste: true,
        }
        .sanitized()
    }
}

/// Upper bound on configuration file size read into memory.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

fn read_config_string(path: &Path) -> std::io::Result<String> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("configuration file exceeds {} bytes", MAX_CONFIG_BYTES),
        ));
    }
    std::fs::read_to_string(path)
}

impl Config {
    /// Load configuration from `%APPDATA%\illness\config.toml`.
    ///
    /// Missing, unreadable, or malformed files never fail; they log and yield
    /// defaults.
    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    /// Load an external edit without replacing failures with defaults.
    ///
    /// The caller retains its live configuration when this returns an error.
    /// Unlike startup loading, this never creates a recovery backup.
    pub fn try_load_from(path: &Path) -> Result<Self> {
        let contents = read_config_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let config = toml::from_str::<Self>(&contents)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        Ok(config.sanitized().deduplicated())
    }

    /// Load from an explicit path. Useful for tests and portable installs.
    pub fn load_from(path: &Path) -> Self {
        match read_config_string(path) {
            Ok(contents) => match toml::from_str::<Self>(&contents) {
                // Duplicate names are only collapsed when loading: doing it on
                // every settings edit would delete a profile mid-rename.
                Ok(config) => config.sanitized().deduplicated(),
                Err(error) => {
                    // Parsing is all-or-nothing: one hand-edited bad value
                    // (e.g. `confirm_close_with_tabs = "yes"`) drops every
                    // setting back to defaults, and the next save would
                    // overwrite the user's file.
                    keep_unreadable_config(
                        path,
                        format!("failed to parse {}: {error}", path.display()),
                    );
                    Self::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                // A sharing violation (virus scanner, OneDrive, an editor
                // holding the file) or a non-UTF-8 file leaves a perfectly
                // valid config unread. This is not the user's mistake, and the
                // next save renames over the file, so preserve it exactly as a
                // parse failure would.
                keep_unreadable_config(path, format!("failed to read {}: {error}", path.display()));
                Self::default()
            }
        }
    }

    /// Persist configuration atomically.
    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path())
    }

    /// Persist to an explicit path, creating parent directories.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let contents = toml::to_string_pretty(self).context("serializing configuration")?;

        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }

        let mut temp_name = path
            .file_name()
            .map(OsString::from)
            .unwrap_or_else(|| OsString::from("config.toml"));
        temp_name.push(format!(".{}.tmp", std::process::id()));
        let temp_path = path.with_file_name(temp_name);

        std::fs::write(&temp_path, contents)
            .with_context(|| format!("writing {}", temp_path.display()))?;

        if let Err(error) = std::fs::rename(&temp_path, path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(anyhow::Error::new(error).context(format!("replacing {}", path.display())));
        }

        Ok(())
    }

    /// `%APPDATA%\illness\config.toml`.
    pub fn path() -> PathBuf {
        directories::BaseDirs::new()
            .map(|dirs| dirs.config_dir().join("illness").join("config.toml"))
            .or_else(|| {
                env::var_os("APPDATA")
                    .map(|appdata| PathBuf::from(appdata).join("illness").join("config.toml"))
            })
            .unwrap_or_else(|| PathBuf::from("config.toml"))
    }

    /// Clamp values into supported ranges and resolve the theme.
    ///
    /// Profile names are deliberately left untouched: this runs on every
    /// settings frame, and deduplicating here would delete a profile while the
    /// user is still typing its new name. Uniqueness is enforced by the editor,
    /// while [`Self::deduplicated`] runs only when loading a file.
    pub fn sanitized(mut self) -> Self {
        if self.font_family.trim().is_empty() {
            self.font_family = "Cascadia Mono".to_string();
        } else {
            self.font_family = self.font_family.trim().to_string();
        }
        self.font_size = finite_or(self.font_size, 16.0).clamp(8.0, 40.0);
        self.line_height = finite_or(self.line_height, 1.2).clamp(1.0, 2.0);
        self.padding = finite_or(self.padding, 8.0).clamp(0.0, 32.0);
        self.background_path = self.background_path.trim().to_string();
        self.background_opacity = finite_or(self.background_opacity, 100.0).clamp(0.0, 100.0);
        self.scrollback = if self.scrollback == 0 {
            10_000
        } else {
            self.scrollback.min(200_000)
        };
        self.theme = Theme::by_name(self.theme.trim()).name.to_string();

        let mut seen: Vec<String> = Vec::new();
        self.hidden_profiles.retain(|name| {
            let name = name.trim();
            if name.is_empty()
                || seen
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(name))
            {
                false
            } else {
                seen.push(name.to_string());
                true
            }
        });

        self
    }

    /// Collapse case-insensitive duplicate profile names, keeping the first.
    ///
    /// This is a load/merge-time operation, never an edit-time one.
    pub fn deduplicated(mut self) -> Self {
        dedupe_profiles(&mut self.profiles);
        self
    }

    /// Rewrite `default_profile` when a profile is renamed from `old` to `new`.
    ///
    /// Keeping this in sync while the user types means a rename never leaves
    /// the default pointing at a name that no longer exists.
    pub fn note_profile_rename(&mut self, old: &str, new: &str) {
        let new = new.trim();
        if old.trim().is_empty() || new.is_empty() {
            return;
        }
        if self.default_profile.eq_ignore_ascii_case(old.trim()) {
            self.default_profile = new.to_string();
        }
    }

    /// Remember a detected profile name that should not be merged back in.
    pub fn hide_profile_name(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty()
            || self
                .hidden_profiles
                .iter()
                .any(|hidden| hidden.eq_ignore_ascii_case(name))
        {
            return;
        }
        self.hidden_profiles.push(name.to_string());
    }

    /// Whether `name` is already used by a profile other than `except`.
    pub fn profile_name_taken(&self, name: &str, except: Option<usize>) -> bool {
        let name = name.trim();
        !name.is_empty()
            && self.profiles.iter().enumerate().any(|(index, profile)| {
                Some(index) != except && profile.name.trim().eq_ignore_ascii_case(name)
            })
    }

    /// Whether every profile has a non-empty name. Empty names only exist
    /// transiently while a text field is being edited.
    pub fn has_empty_profile_name(&self) -> bool {
        self.profiles
            .iter()
            .any(|profile| profile.name.trim().is_empty())
    }
}

/// What happened to the backup copy of a config file that cannot be loaded.
enum Backup {
    /// This call copied the unreadable file.
    Copied,
    /// A backup from an earlier failure was already there and was left alone.
    AlreadyPresent,
    /// The copy itself failed.
    Failed(std::io::Error),
}

/// Preserve a config file that could not be read or parsed.
///
/// The next [`Config::save_to`] renames over `config.toml`, so anything not
/// copied here is lost. The original is kept as `config.toml.bak` for manual
/// recovery; an existing backup is never replaced, so a later failure cannot
/// destroy the copy made for an earlier one. Trade-off: the running session
/// still uses defaults; only the file contents are preserved. This is
/// deliberately not a per-field fallback parser.
fn keep_unreadable_config(path: &Path, problem: String) {
    let backup = path.with_extension("toml.bak");
    let outcome = if backup.exists() {
        Backup::AlreadyPresent
    } else {
        match std::fs::copy(path, &backup) {
            Ok(_) => Backup::Copied,
            Err(error) => Backup::Failed(error),
        }
    };

    match outcome {
        Backup::Copied => log::error!(
            "{problem}; kept the unreadable file as {} and using defaults",
            backup.display()
        ),
        // Say exactly what happened: this file is gone after the next save,
        // and a message claiming it was kept would hide that.
        Backup::AlreadyPresent => log::error!(
            "{problem}; the earlier backup at {} was kept, but this file could not be preserved; using defaults",
            backup.display()
        ),
        Backup::Failed(error) => log::error!(
            "{problem}; could not back it up to {}: {error}; using defaults",
            backup.display()
        ),
    }
}

/// Collapse case-insensitive duplicate profile names, keeping the first.
pub fn dedupe_profiles(profiles: &mut Vec<Profile>) {
    let mut seen: Vec<String> = Vec::new();
    profiles.retain(|profile| {
        if seen
            .iter()
            .any(|name| name.eq_ignore_ascii_case(profile.name.trim()))
        {
            false
        } else {
            seen.push(profile.name.trim().to_string());
            true
        }
    });
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::theme::Rgb;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "illness-core-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_profile(name: &str) -> Profile {
        Profile {
            name: name.to_string(),
            program: "pwsh.exe".to_string(),
            args: Vec::new(),
            accent: Rgb::new(0x7e, 0xe7, 0x87),
        }
    }

    #[test]
    fn defaults_match_the_spec() {
        let config = Config::default();
        assert_eq!(config.theme, "Illness Dark");
        assert_eq!(config.font_family, "Cascadia Mono");
        assert_eq!(config.font_size, 16.0);
        assert_eq!(config.line_height, 1.2);
        assert_eq!(config.material, Material::Solid);
        assert_eq!(config.background, BackgroundMode::Desktop);
        assert!(config.background_path.is_empty());
        assert_eq!(config.background_opacity, 100.0);
        assert_eq!(config.cursor, CursorKind::Block);
        assert!(config.cursor_blink);
        assert_eq!(config.scrollback, 10_000);
        assert_eq!(config.padding, 8.0);
        assert!(config.default_profile.is_empty());
        assert!(!config.copy_on_select);
        assert!(config.shift_enter_newline);
        assert!(config.inherit_cwd);
        assert!(config.profiles.is_empty());
        assert!(config.hidden_profiles.is_empty());
        assert!(config.gpu_text);
        assert!(config.confirm_close_with_tabs);
    }

    #[test]
    fn config_roundtrip() {
        let dir = temp_dir();
        let path = dir.join("nested").join("config.toml");
        let config = Config {
            theme: "Nord".to_string(),
            font_size: 15.5,
            line_height: 1.35,
            material: Material::Acrylic,
            background: BackgroundMode::Image,
            background_path: r"C:\Users\me\AppData\Roaming\illness\backgrounds\wall 1.png"
                .to_string(),
            background_opacity: 42.5,
            default_profile: "PowerShell".to_string(),
            inherit_cwd: false,
            profiles: vec![sample_profile("PowerShell")],
            ..Config::default()
        };

        config.save_to(&path).expect("save config");
        config.save_to(&path).expect("replace config");
        assert_eq!(
            std::fs::read_dir(path.parent().expect("parent"))
                .expect("read dir")
                .count(),
            1,
            "save should leave only the config file"
        );

        let loaded = Config::load_from(&path);
        assert_eq!(loaded, config);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_gpu_text_defaults_to_enabled() {
        let parsed: Config = toml::from_str("theme = \"Nord\"\n").expect("parse config");
        assert!(parsed.gpu_text);
    }

    #[test]
    fn missing_inherit_cwd_defaults_to_enabled() {
        let parsed: Config = toml::from_str("theme = \"Nord\"\n").expect("parse config");
        assert!(parsed.inherit_cwd, "older configs inherit the folder");

        let disabled: Config =
            toml::from_str("inherit_cwd = false\n").expect("parse explicit value");
        assert!(!disabled.inherit_cwd);
    }

    #[test]
    fn shift_enter_newline_defaults_to_enabled() {
        assert!(Config::default().shift_enter_newline);

        let parsed: Config = toml::from_str("theme = \"Nord\"\n").expect("parse config");
        assert!(
            parsed.shift_enter_newline,
            "older configs keep sending ESC + CR"
        );

        let disabled: Config =
            toml::from_str("shift_enter_newline = false\n").expect("parse explicit value");
        assert!(!disabled.shift_enter_newline);
    }

    #[test]
    fn missing_confirm_close_defaults_to_enabled() {
        let parsed: Config = toml::from_str("theme = \"Nord\"\n").expect("parse config");
        assert!(
            parsed.confirm_close_with_tabs,
            "older configs confirm before closing with tabs"
        );

        let disabled: Config =
            toml::from_str("confirm_close_with_tabs = false\n").expect("parse explicit value");
        assert!(!disabled.confirm_close_with_tabs);
    }

    #[test]
    fn missing_warn_multiline_paste_defaults_to_enabled() {
        let parsed: Config = toml::from_str("theme = \"Nord\"\n").expect("parse config");
        assert!(
            parsed.warn_multiline_paste,
            "older configs warn before pasting multi-line/control text"
        );

        let disabled: Config =
            toml::from_str("warn_multiline_paste = false\n").expect("parse explicit value");
        assert!(!disabled.warn_multiline_paste);
    }

    #[test]
    fn missing_file_returns_defaults() {
        let dir = temp_dir();
        let loaded = Config::load_from(&dir.join("absent.toml"));
        assert_eq!(loaded, Config::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_toml_returns_defaults() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        std::fs::write(&path, "font_size = [\n").expect("write bad toml");
        let loaded = Config::load_from(&path);
        assert_eq!(loaded, Config::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_config_is_backed_up_once_before_defaults_can_overwrite_it() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        // A valid key with a wrong type: the kind of hand edit that makes the
        // whole parse fail and used to let the next save wipe every setting.
        let original = "theme = \"Nord\"\nconfirm_close_with_tabs = \"yes\"\n";
        std::fs::write(&path, original).expect("write bad config");

        assert_eq!(Config::load_from(&path), Config::default());

        let backup = path.with_extension("toml.bak");
        assert_eq!(
            std::fs::read_to_string(&backup).expect("backup written"),
            original,
            "the unreadable file must survive as config.toml.bak"
        );

        // A second failure keeps the first backup instead of replacing it.
        std::fs::write(&path, "font_size = [\n").expect("write second bad config");
        assert_eq!(Config::load_from(&path), Config::default());
        assert_eq!(
            std::fs::read_to_string(&backup).expect("backup kept"),
            original,
            "an existing backup is never clobbered"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_error_is_backed_up_before_defaults_can_overwrite_it() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        // Valid UTF-8 is required by `read_to_string`, so non-UTF-8 bytes make
        // reading fail without making the file unparseable. That reaches the
        // same branch as a sharing violation or permission error, but unlike
        // those it can be produced deterministically in a test.
        let original: &[u8] = b"theme = \"Nord\"\n# caf\xe9\n";
        std::fs::write(&path, original).expect("write non-utf8 config");

        assert_eq!(Config::load_from(&path), Config::default());

        let backup = path.with_extension("toml.bak");
        assert_eq!(
            std::fs::read(&backup).expect("backup written"),
            original,
            "a read error must preserve the file byte for byte"
        );

        // A second unreadable file keeps the first backup instead of replacing
        // it; the message says so rather than claiming this file was kept.
        std::fs::write(&path, b"theme = \"Nord\"\n# other\n\xff").expect("write second config");
        assert_eq!(Config::load_from(&path), Config::default());
        assert_eq!(
            std::fs::read(&backup).expect("backup kept"),
            original,
            "an existing backup is never clobbered"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn background_mode_serializes_lowercase() {
        let config = Config {
            background: BackgroundMode::Image,
            ..Config::default()
        };
        let text = toml::to_string_pretty(&config).expect("serialize config");
        assert!(text.contains("background = \"image\""), "{text}");

        let parsed: Config = toml::from_str(&text).expect("parse config");
        assert_eq!(parsed.background, BackgroundMode::Image);
        assert_eq!(parsed, config);
    }

    #[test]
    fn sanitize_clamps_background_opacity_and_path() {
        let low = Config {
            background_opacity: -12.0,
            background_path: "  C:\\wallpapers\\one.png  ".to_string(),
            ..Config::default()
        }
        .sanitized();
        assert_eq!(low.background_opacity, 0.0);
        assert_eq!(low.background_path, "C:\\wallpapers\\one.png");

        let high = Config {
            background_opacity: 250.0,
            ..Config::default()
        }
        .sanitized();
        assert_eq!(high.background_opacity, 100.0);

        let nan = Config {
            background_opacity: f32::NAN,
            ..Config::default()
        }
        .sanitized();
        assert_eq!(nan.background_opacity, 100.0);
    }

    #[test]
    fn sanitize_clamps_and_normalizes() {
        let config = Config {
            theme: "nord".to_string(),
            font_size: 2.0,
            line_height: 0.2,
            scrollback: 0,
            padding: -4.0,
            ..Config::default()
        }
        .sanitized();

        assert_eq!(config.theme, "Nord");
        assert_eq!(config.font_size, 8.0);
        assert_eq!(config.line_height, 1.0);
        assert_eq!(config.scrollback, 10_000);
        assert_eq!(config.padding, 0.0);

        let high = Config {
            font_size: 200.0,
            line_height: 3.0,
            scrollback: 999_999,
            padding: 64.0,
            ..Config::default()
        }
        .sanitized();

        assert_eq!(high.font_size, 40.0);
        assert_eq!(high.line_height, 2.0);
        assert_eq!(high.scrollback, 200_000);
        assert_eq!(high.padding, 32.0);
    }

    #[test]
    fn sanitize_keeps_duplicate_profiles_until_load_or_merge() {
        let config = Config {
            profiles: vec![sample_profile("PowerShell"), sample_profile("powershell")],
            ..Config::default()
        }
        .sanitized();
        assert_eq!(
            config.profiles.len(),
            2,
            "editing must not delete a profile with a colliding name"
        );

        let dir = temp_dir();
        let path = dir.join("config.toml");
        config.save_to(&path).expect("save duplicated config");
        let loaded = Config::load_from(&path);
        assert_eq!(loaded.profiles.len(), 1);
        assert_eq!(loaded.profiles[0].name, "PowerShell");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_updates_the_default_profile() {
        let mut config = Config {
            profiles: vec![
                sample_profile("PowerShell"),
                sample_profile("Command Prompt"),
            ],
            default_profile: "PowerShell".to_string(),
            ..Config::default()
        };

        config.note_profile_rename("PowerShell", "PS");
        assert_eq!(config.default_profile, "PS");

        // The caller passes both the previous committed name and the
        // edit-start name, so consecutive keystrokes keep following the rename.
        config.note_profile_rename("PS", "PS7");
        assert_eq!(config.default_profile, "PS7");

        config.note_profile_rename("Command Prompt", "cmd");
        assert_eq!(config.default_profile, "PS7");

        // Clearing a name mid-edit must not repoint the default.
        config.note_profile_rename("PS7", "");
        assert_eq!(config.default_profile, "PS7");
    }

    #[test]
    fn hidden_profile_names_are_unique_and_roundtrip() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        let mut config = Config::default();
        config.hide_profile_name("PowerShell");
        config.hide_profile_name(" powershell ");
        config.hide_profile_name("Command Prompt");
        assert_eq!(config.hidden_profiles, ["PowerShell", "Command Prompt"]);

        config.save_to(&path).expect("save hidden profiles");
        let loaded = Config::load_from(&path);
        assert_eq!(loaded.hidden_profiles, config.hidden_profiles);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn duplicate_profile_names_are_reported() {
        let config = Config {
            profiles: vec![
                sample_profile("PowerShell"),
                sample_profile("Command Prompt"),
            ],
            ..Config::default()
        };
        assert!(config.profile_name_taken("powershell", Some(1)));
        assert!(!config.profile_name_taken("powershell", Some(0)));
        assert!(!config.profile_name_taken("", None));
    }

    #[test]
    fn sanitize_unknown_theme_falls_back() {
        let config = Config {
            theme: "not a theme".to_string(),
            ..Config::default()
        }
        .sanitized();
        assert_eq!(config.theme, "Illness Dark");
    }

    #[test]
    fn sanitize_font_family_keeps_a_name() {
        let empty = Config {
            font_family: "   ".to_string(),
            ..Config::default()
        }
        .sanitized();
        assert_eq!(empty.font_family, "Cascadia Mono");

        let named = Config {
            font_family: "  CaskaydiaCove Nerd Font  ".to_string(),
            ..Config::default()
        }
        .sanitized();
        assert_eq!(named.font_family, "CaskaydiaCove Nerd Font");
    }

    fn expected_default_bindings() -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::from(
            [
                ("new-tab", "ctrl+shift+t"),
                ("close-tab", "ctrl+shift+w"),
                ("next-tab", "ctrl+tab"),
                ("prev-tab", "ctrl+shift+tab"),
                ("select-tab-1", "ctrl+1"),
                ("select-tab-2", "ctrl+2"),
                ("select-tab-3", "ctrl+3"),
                ("select-tab-4", "ctrl+4"),
                ("select-tab-5", "ctrl+5"),
                ("select-tab-6", "ctrl+6"),
                ("select-tab-7", "ctrl+7"),
                ("select-tab-8", "ctrl+8"),
                ("select-tab-9", "ctrl+9"),
                ("palette", "ctrl+shift+p"),
                ("search", "ctrl+shift+f"),
                ("settings", "ctrl+,"),
                ("zoom-in", "ctrl+="),
                ("zoom-out", "ctrl+-"),
                ("zoom-reset", "ctrl+0"),
                ("copy", "ctrl+shift+c"),
                ("paste", "ctrl+shift+v"),
            ]
            .map(|(action, chord)| (action.to_string(), chord.to_string())),
        )
    }

    #[test]
    fn default_bindings_unchanged() {
        assert_eq!(Config::default().keybindings, expected_default_bindings());

        let parsed: Config = toml::from_str("theme = \"Nord\"\n").expect("older config");
        assert_eq!(
            parsed.keybindings,
            expected_default_bindings(),
            "omitting the table must preserve every existing shortcut"
        );
    }

    #[test]
    fn unknown_action_preserves_valid_entries() {
        let parsed: Config = toml::from_str(
            r#"
[keybindings]
copy = "Ctrl+Alt+C"
new-tab = "alt+right"
paste = "ctrl+wat"
unknown-action = "ctrl+u"
"#,
        )
        .expect("valid entries survive unknown actions and chords");

        assert_eq!(
            parsed.keybindings.get("copy").map(String::as_str),
            Some("ctrl+alt+c")
        );
        assert_eq!(
            parsed.keybindings.get("new-tab").map(String::as_str),
            Some("alt+right")
        );
        assert_eq!(
            parsed.keybindings.get("paste").map(String::as_str),
            Some("ctrl+shift+v")
        );
        assert!(!parsed.keybindings.contains_key("unknown-action"));
        assert_eq!(parsed.keybindings.len(), 21);
    }

    #[test]
    fn invalid_binding_values_are_isolated() {
        let parsed: Config = toml::from_str(
            r#"
theme = "Nord"

[keybindings]
copy = "Ctrl+Alt+C"
paste = 17
close-tab = false
new-tab = [ "ctrl", "t" ]
"#,
        )
        .expect("one malformed entry must not reject the whole config");

        assert_eq!(parsed.theme, "Nord");
        assert_eq!(
            parsed.keybindings.get("copy").map(String::as_str),
            Some("ctrl+alt+c")
        );
        assert_eq!(
            parsed.keybindings.get("paste").map(String::as_str),
            Some("ctrl+shift+v")
        );
        assert_eq!(
            parsed.keybindings.get("close-tab").map(String::as_str),
            Some("ctrl+shift+w")
        );
        assert_eq!(
            parsed.keybindings.get("new-tab").map(String::as_str),
            Some("ctrl+shift+t")
        );
    }

    #[test]
    fn external_config_errors_are_returned_without_resetting_live_values() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        std::fs::write(&path, "font_size = 18.0\n").expect("write valid config");
        let live = Config::try_load_from(&path).expect("load valid external edit");
        assert_eq!(live.font_size, 18.0);

        std::fs::write(&path, "font_size = [\n").expect("write malformed external edit");
        assert!(Config::try_load_from(&path).is_err());
        assert_eq!(live.font_size, 18.0);
        assert!(
            !path.with_extension("toml.bak").exists(),
            "reload errors must not create startup recovery backups"
        );

        std::fs::remove_file(&path).expect("remove external config");
        assert!(
            Config::try_load_from(&path).is_err(),
            "a removed file is a failed reload, not permission to reset live values"
        );
        assert_eq!(live.font_size, 18.0);
        assert_eq!(
            Config::load_from(&path),
            Config::default(),
            "initial startup fallback remains unchanged"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn profile_args_roundtrip() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        let mut profile = sample_profile("PowerShell");
        profile.args = vec!["-NoLogo".to_string(), "argument with spaces".to_string()];
        let config = Config {
            profiles: vec![profile],
            ..Config::default()
        };
        config.save_to(&path).expect("save profile arguments");

        let loaded = Config::try_load_from(&path).expect("reload profile arguments");
        assert_eq!(loaded.profiles[0].args, ["-NoLogo", "argument with spaces"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
