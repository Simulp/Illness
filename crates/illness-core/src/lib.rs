pub mod config;
pub mod keybindings;
pub mod profiles;
pub mod theme;
pub mod watch;

pub use config::{Config, CursorKind, Material};
pub use keybindings::{BindingAction, KeyChord, binding_actions, parse_chord};
pub use profiles::{Profile, detect_profiles};
pub use theme::{Rgb, Theme};
pub use watch::ConfigWatcher;
