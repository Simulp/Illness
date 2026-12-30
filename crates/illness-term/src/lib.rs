pub mod input;
mod query_replies;
pub mod search;
pub mod session;
pub mod snapshot;

pub use alacritty_terminal::vte::ansi::Color;
pub use input::{
    Key, KeyInput, KeyModes, Mods, MouseButton, MousePhase, encode_key, encode_mouse,
    encode_mouse_mode, encode_paste,
};
pub use search::{
    CellSpan, SearchAnchor, SearchHit, SearchSpec, SearchSummary, find_visible_matches,
};
pub use session::{ColorFormatter, Session, SessionEvent, SpawnSpec, TermModes};
pub use snapshot::{Cursor, GridSize, SelectionSpan, SelectionType, Side, Snapshot, SnapshotCell};
