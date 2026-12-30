//! PTY-backed terminal session.
//!
//! One [`Session`] owns an alacritty [`Term`] behind a [`FairMutex`], the PTY event loop, and the
//! channel of [`SessionEvent`]s consumed by the UI.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point};
use alacritty_terminal::selection::{Selection, SelectionType as TermSelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config as TermConfig, RenderableContent, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle};
use anyhow::Context;
use crossbeam_channel::{Receiver, Sender, bounded};
use illness_core::CursorKind;

use crate::query_replies::{
    QueryAnsweringPty, QueryShared, color_scheme_notification, pack_cell_px, unpack_cell_px,
};
use crate::search::{
    SearchAnchor, SearchHit, SearchSpec, SearchSummary, count_term_matches, find_term_matches,
};
use crate::snapshot::{
    Cursor, GridSize, SelectionSpan, SelectionType, Side, Snapshot, SnapshotCell,
};

/// Default scrollback used by [`SpawnSpec`].
const SCROLLBACK_LINES: usize = 10_000;
/// Bounded capacity for non-wakeup session events.
const SESSION_EVENT_CAPACITY: usize = 256;
/// Maximum character count retained for OSC-derived terminal titles.
const MAX_OSC_TITLE_CHARS: usize = 512;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

fn truncate_title(title: &str) -> String {
    match title.char_indices().nth(MAX_OSC_TITLE_CHARS) {
        Some((end, _)) => title[..end].to_owned(),
        None => title.to_owned(),
    }
}

/// Modes a killed TUI leaves latched that reset clears: mouse reporting in every
/// encoding alacritty tracks (`MOUSE_MODE` covers click/drag/motion, and the encoding
/// bits `SGR_MOUSE`/`UTF8_MOUSE` latch independently), plus focus in/out reports. A dead
/// `htop`/`less` can latch these without ever pushing a kitty mode, so the kitty pop
/// alone is not enough.
const RESET_POINTER_MODES: TermMode = TermMode::from_bits_truncate(
    TermMode::MOUSE_MODE.bits()
        | TermMode::SGR_MOUSE.bits()
        | TermMode::UTF8_MOUSE.bits()
        | TermMode::FOCUS_IN_OUT.bits(),
);

/// Feed parsed by our own `Term` in [`Session::reset_terminal`].
///
/// `CSI < 4096 u` pops more than the kitty protocol's 4096-entry stack limit, so every
/// wedged push is gone; one 8-entry pop leaves the mode set after a handful of launches.
/// The mouse and focus disables cover a killed app that never used kitty at all.
/// `?1015l` is omitted: alacritty tracks no such mode, so the disable would only be
/// noise. `?1049l` (alternate screen) and `?2004l` (bracketed paste) are absent on
/// purpose: a live shell or TUI legitimately owns those, and clearing them would
/// desync our copy from the child's. DEC 2031 is cleared through the query scanner
/// instead, because the feed parser does not track it here.
const RESET_MODES_FEED: &[u8] = concat!(
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1004l",
    "\x1b[<4096u",
)
.as_bytes();

/// Bit offset of the kitty keyboard flags inside `TermMode::KITTY_KEYBOARD_PROTOCOL`.
const KITTY_KEYBOARD_PROTOCOL_SHIFT: u32 = TermMode::DISAMBIGUATE_ESC_CODES.bits().trailing_zeros();

/// Description of the child process to launch.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Scrollback lines for the new terminal.
    pub scrollback: usize,
    /// Initial cursor shape, before any DECSCUSR override.
    pub cursor: CursorKind,
}

impl Default for SpawnSpec {
    fn default() -> Self {
        Self {
            program: String::new(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            scrollback: SCROLLBACK_LINES,
            cursor: CursorKind::Block,
        }
    }
}

impl SpawnSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }
}

/// Terminal modes mirrored from `alacritty_terminal::term::TermMode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TermModes {
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub mouse_reporting: bool,
    pub sgr_mouse: bool,
    /// DECSET 1005: UTF-8 coordinate encoding for legacy mouse reports.
    pub utf8_mouse: bool,
    /// DECSET 1002: report motion while a button is held.
    pub mouse_drag: bool,
    /// DECSET 1003: report every motion, including hover with no button held.
    pub mouse_motion: bool,
    pub alternate_screen: bool,
    pub focus_reporting: bool,
    /// Active kitty keyboard protocol flags (the raw mode bits).
    pub kitty_keyboard: u8,
}

/// Formatter closure preserving the requester's OSC terminator (`BEL` or `ST`).
pub type ColorFormatter = Arc<dyn Fn(illness_core::Rgb) -> String + Sync + Send + 'static>;

/// Events emitted by the terminal and PTY event loop.
#[derive(Clone)]
pub enum SessionEvent {
    Title(String),
    ResetTitle,
    Bell,
    ClipboardStore(String),
    PtyWrite(Vec<u8>),
    /// Palette index and requester formatter to answer with the active color.
    ColorRequest(usize, ColorFormatter),
    /// The child asked for the text area size. The closure is alacritty's own formatter, so the
    /// UI only supplies the live [`WindowSize`] and writes back the returned reply.
    TextAreaSizeRequest(Arc<dyn Fn(WindowSize) -> String + Sync + Send + 'static>),
    ChildExit(i32),
    CursorBlinkingChange,
    MouseCursorDirty,
    Exit,
}

impl std::fmt::Debug for SessionEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Title(title) => f.debug_tuple("Title").field(title).finish(),
            Self::ResetTitle => f.write_str("ResetTitle"),
            Self::Bell => f.write_str("Bell"),
            Self::ClipboardStore(_) => f.write_str("ClipboardStore"),
            Self::PtyWrite(_) => f.write_str("PtyWrite"),
            Self::ColorRequest(index, _) => f.debug_tuple("ColorRequest").field(index).finish(),
            Self::TextAreaSizeRequest(_) => f.write_str("TextAreaSizeRequest"),
            Self::ChildExit(status) => f.debug_tuple("ChildExit").field(status).finish(),
            Self::CursorBlinkingChange => f.write_str("CursorBlinkingChange"),
            Self::MouseCursorDirty => f.write_str("MouseCursorDirty"),
            Self::Exit => f.write_str("Exit"),
        }
    }
}

/// Forwards alacritty events into the UI channel and wakes the UI thread.
#[derive(Clone)]
struct EventProxy {
    events: Sender<SessionEvent>,
    waker: Arc<dyn Fn() + Send + Sync>,
    title: Arc<Mutex<Option<String>>>,
    exited: Arc<AtomicBool>,
    exit_status: Arc<Mutex<Option<Option<i32>>>>,
    content_generation: Arc<AtomicU64>,
    active_tab: Arc<AtomicBool>,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        // Send the exact exit event before publishing `exited`, so a UI that
        // observes `is_exited` can drain the status it belongs to. Also store
        // it directly so a full bounded channel cannot lose the exit status.
        let mut mark_exited = false;
        let mut should_wake = true;
        let mapped = match event {
            Event::Title(title) => {
                let title = truncate_title(&title);
                set_title(&self.title, Some(title.clone()));
                Some(SessionEvent::Title(title))
            }
            Event::ResetTitle => {
                set_title(&self.title, None);
                Some(SessionEvent::ResetTitle)
            }
            Event::Bell => Some(SessionEvent::Bell),
            Event::ClipboardStore(_, text) => Some(SessionEvent::ClipboardStore(text)),
            Event::PtyWrite(text) => Some(SessionEvent::PtyWrite(text.into_bytes())),
            Event::ColorRequest(index, format) => {
                let formatter: ColorFormatter = Arc::new(move |rgb: illness_core::Rgb| {
                    format(alacritty_terminal::vte::ansi::Rgb {
                        r: rgb.r,
                        g: rgb.g,
                        b: rgb.b,
                    })
                });
                Some(SessionEvent::ColorRequest(index, formatter))
            }
            Event::TextAreaSizeRequest(format) => Some(SessionEvent::TextAreaSizeRequest(format)),
            Event::ChildExit(status) => {
                let code = status.code().unwrap_or(-1);
                let mut guard = self
                    .exit_status
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.get_or_insert(Some(code));
                mark_exited = true;
                Some(SessionEvent::ChildExit(code))
            }
            Event::CursorBlinkingChange => {
                self.content_generation.fetch_add(1, Ordering::Release);
                Some(SessionEvent::CursorBlinkingChange)
            }
            Event::MouseCursorDirty => Some(SessionEvent::MouseCursorDirty),
            Event::Exit => {
                let mut guard = self
                    .exit_status
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.get_or_insert(None);
                mark_exited = true;
                Some(SessionEvent::Exit)
            }
            Event::Wakeup => {
                self.content_generation.fetch_add(1, Ordering::Release);
                should_wake = self.active_tab.load(Ordering::Relaxed);
                None
            }
            // OSC 52 paste is disabled by the default `Osc52::OnlyCopy`; nothing to answer.
            Event::ClipboardLoad(..) => None,
        };

        if let Some(event) = mapped {
            // Bounded non-blocking send: drop excess events under flood rather
            // than OOMing or stalling the PTY reader thread.
            let _ = self.events.try_send(event);
        }
        if mark_exited {
            self.exited.store(true, Ordering::Release);
        }
        if should_wake {
            (self.waker)();
        }
    }
}

fn set_title(title: &Mutex<Option<String>>, value: Option<String>) {
    let mut guard = title
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = value;
}

/// A live terminal session: PTY, child process, terminal state, and event channel.
pub struct Session {
    id: u64,
    term: Arc<FairMutex<Term<EventProxy>>>,
    sender: Option<EventLoopSender>,
    events_tx: Sender<SessionEvent>,
    events_rx: Receiver<SessionEvent>,
    waker: Arc<dyn Fn() + Send + Sync>,
    title: Arc<Mutex<Option<String>>>,
    exited: Arc<AtomicBool>,
    exit_status: Arc<Mutex<Option<Option<i32>>>>,
    content_generation: Arc<AtomicU64>,
    active_tab: Arc<AtomicBool>,
    focus_reporting: Option<Arc<AtomicBool>>,
    hyperlinks: Mutex<HashMap<u32, String>>,
    /// Monotonic grid layout generation used to invalidate search anchors after reflow.
    search_reflow: AtomicU64,
    /// Cell pixel size from the last spawn or resize, shared with the PTY query scanner so
    /// `CSI 16 t` always reports the live value.
    pty_cell_px: Arc<AtomicU32>,
    /// DEC mode 2031, shared with the PTY query scanner. When set, the child wants
    /// `CSI ? 997 n` reports after every light/dark change.
    color_scheme_reporting: Arc<AtomicBool>,
    /// Monotonic count of DEC mode 2031 enables, shared with the PTY query scanner.
    /// Every enable bumps it, so a new TUI that re-pushes the same mode still gets its
    /// first `CSI ? 997 n` report. A disable and re-enable inside one frame still gets a report.
    color_scheme_generation: Arc<AtomicU32>,
    /// Current theme polarity (`true` = dark) for `CSI ? 996 n`.
    scheme_dark: Arc<AtomicBool>,
    /// Scanner position and unanswered replies, shared with the PTY query reader so
    /// [`Session::reset_terminal`] can clear them. `None` only in sessions without a
    /// PTY.
    query_state: Option<Arc<Mutex<QueryShared>>>,
    /// Native PID of the shell process attached to the PTY.
    child_pid: Option<u32>,
    /// Writes captured by tests, so `reset_terminal` can prove it writes nothing to the child.
    #[cfg(any(test, feature = "test-util"))]
    captured_writes: Mutex<Vec<u8>>,
}

/// Maximum number of zero-width combining marks copied per cell into a snapshot.
/// Prevents hostile combining-mark floods from exhausting CPU/GPU memory.
const MAX_COMBINING_MARKS_PER_CELL: usize = 16;

/// Quote a shell executable path on Windows so `CreateProcessW` cannot
/// mis-parse spaced paths (e.g. `C:\Program Files\PowerShell\7\pwsh.exe`).
/// Rejects empty strings, embedded NULs, and stray quotes.
fn prepare_windows_program(program: &str) -> anyhow::Result<String> {
    if program.is_empty() {
        anyhow::bail!("shell program path is empty");
    }
    if program.contains('\0') {
        anyhow::bail!("shell program path contains a NUL byte");
    }
    if program.len() >= 2 && program.starts_with('"') && program.ends_with('"') {
        let inner = &program[1..program.len() - 1];
        if inner.is_empty() || inner.contains('"') {
            anyhow::bail!("shell program path has invalid quotes");
        }
        return Ok(program.to_owned());
    }
    if program.contains('"') {
        anyhow::bail!("shell program path has unmatched quotes");
    }
    if program.chars().any(char::is_whitespace) {
        Ok(format!("\"{program}\""))
    } else {
        Ok(program.to_owned())
    }
}

impl Session {
    /// Spawn a child process attached to a fresh ConPTY/PTY.
    ///
    /// `waker` is invoked from the event-loop thread for every terminal event, sometimes while
    /// the terminal lock is held. It must be cheap, thread-safe, and must not call back into
    /// [`Session`]; request a UI repaint instead.
    pub fn spawn(
        spec: SpawnSpec,
        grid: GridSize,
        cell_px: (u16, u16),
        waker: Arc<dyn Fn() + Send + Sync>,
    ) -> anyhow::Result<Self> {
        let grid = sanitized_grid(grid);
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (events_tx, events_rx) = bounded(SESSION_EVENT_CAPACITY);
        let title = Arc::new(Mutex::new(None));
        let exited = Arc::new(AtomicBool::new(false));
        let exit_status = Arc::new(Mutex::new(None));
        let content_generation = Arc::new(AtomicU64::new(1));
        let active_tab = Arc::new(AtomicBool::new(true));
        let proxy = EventProxy {
            events: events_tx.clone(),
            waker: waker.clone(),
            title: title.clone(),
            exited: exited.clone(),
            exit_status: exit_status.clone(),
            content_generation: content_generation.clone(),
            active_tab: active_tab.clone(),
        };

        let config = term_config(spec.scrollback, spec.cursor);
        let term = Term::new(config, &grid, proxy.clone());
        let term = Arc::new(FairMutex::new(term));

        #[cfg(windows)]
        let program = prepare_windows_program(&spec.program)?;
        #[cfg(not(windows))]
        let program = spec.program;

        let options = tty::Options {
            shell: Some(tty::Shell::new(program, spec.args)),
            working_directory: spec.cwd,
            drain_on_exit: true,
            env: spec.env.into_iter().collect(),
            #[cfg(windows)]
            escape_args: true,
        };
        let window_size = window_size(grid, cell_px);
        let pty = tty::new(&options, window_size, 0).context("failed to create pty")?;
        // The watcher owns the native process handle and exposes its PID on
        // Windows. Other platforms keep `None` and use the stored spawn cwd.
        #[cfg(target_os = "windows")]
        let child_pid = pty.child_watcher().pid().map(|pid| pid.get());
        #[cfg(not(target_os = "windows"))]
        let child_pid = None;
        let pty = QueryAnsweringPty::new(pty, cell_px);
        let pty_cell_px = pty.cell_px_handle();
        let color_scheme_reporting = pty.color_scheme_reporting_handle();
        let color_scheme_generation = pty.color_scheme_generation_handle();
        let focus_reporting = pty.focus_reporting_handle();
        let scheme_dark = pty.scheme_dark_handle();
        let query_state = pty.query_state_handle();
        let event_loop = EventLoop::new(term.clone(), proxy, pty, true, false)
            .context("failed to start terminal event loop")?;
        let sender = event_loop.channel();
        event_loop.spawn();

        Ok(Self {
            id,
            term,
            sender: Some(sender),
            events_tx,
            events_rx,
            waker,
            title,
            exited,
            exit_status,
            content_generation,
            active_tab,
            focus_reporting: Some(focus_reporting),
            hyperlinks: Mutex::new(HashMap::new()),
            search_reflow: AtomicU64::new(0),
            pty_cell_px,
            color_scheme_reporting,
            color_scheme_generation,
            scheme_dark,
            query_state: Some(query_state),
            child_pid,
            #[cfg(any(test, feature = "test-util"))]
            captured_writes: Mutex::new(Vec::new()),
        })
    }

    /// Native PID of the shell process attached to this PTY, when known.
    ///
    /// On Windows this is the ConPTY child. The PID can be reused after the
    /// shell exits; callers must treat a failed process query as "unknown"
    /// and fall back to their stored working directory.
    pub fn child_pid(&self) -> Option<u32> {
        self.child_pid
    }

    /// Send raw bytes to the child process.
    pub fn write(&self, bytes: &[u8]) {
        #[cfg(any(test, feature = "test-util"))]
        self.captured_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extend_from_slice(bytes);
        self.send(Msg::Input(Cow::Owned(bytes.to_vec())));
    }

    /// Resize the terminal grid and the PTY.
    pub fn resize(&self, grid: GridSize, cell_px: (u16, u16)) {
        let grid = sanitized_grid(grid);
        {
            let mut term = self.term.lock();
            let reflow = grid.cols != term.columns();
            term.resize(grid);
            if reflow {
                self.search_reflow.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.pty_cell_px
            .store(pack_cell_px(cell_px), Ordering::Relaxed);
        self.content_generation.fetch_add(1, Ordering::Release);
        self.send(Msg::Resize(window_size(grid, cell_px)));
    }

    /// Live window size: the terminal's current grid plus the last known cell pixel size.
    ///
    /// Answering `CSI 14 t` through alacritty's own formatter needs both halves, so this reads the
    /// grid under the terminal lock rather than from the previous frame's snapshot.
    pub fn window_size(&self) -> WindowSize {
        let (cols, rows) = {
            let term = self.term.lock();
            (term.columns(), term.screen_lines())
        };
        let cell_px = unpack_cell_px(self.pty_cell_px.load(Ordering::Relaxed));
        window_size(GridSize::new(cols, rows), cell_px)
    }

    /// Scroll the viewport by `delta` lines, positive toward the top.
    pub fn scroll(&self, delta: i32) {
        let mut term = self.term.lock();
        term.scroll_display(Scroll::Delta(delta));
        drop(term);
        self.content_generation.fetch_add(1, Ordering::Release);
    }

    /// Return to the live bottom immediately, without writing to the child.
    pub fn scroll_to_live(&self) {
        self.term.lock().scroll_display(Scroll::Bottom);
        self.content_generation.fetch_add(1, Ordering::Release);
    }

    /// Copy the visible viewport into an owned snapshot.
    pub fn snapshot(&self) -> Snapshot {
        let title = self.title();
        let mut hyperlinks = HashMap::new();
        let mut hyperlink_keys: HashMap<(String, String), u32> = HashMap::new();
        let mut next_hyperlink_id = 1u32;

        let snapshot = {
            let term = self.term.lock();
            let cols = term.columns();
            let rows = term.screen_lines();
            let history_size = term.history_size();

            let RenderableContent {
                display_iter,
                selection,
                cursor: render_cursor,
                display_offset,
                mode,
                colors,
                ..
            } = term.renderable_content();

            let mut cells = Vec::with_capacity(cols.saturating_mul(rows));
            let mut combining = Vec::new();
            for indexed in display_iter {
                let cell = indexed.cell;
                let hyperlink = cell.hyperlink().map(|link| {
                    let key = (link.id().to_owned(), link.uri().to_owned());
                    *hyperlink_keys.entry(key).or_insert_with(|| {
                        let id = next_hyperlink_id;
                        next_hyperlink_id = next_hyperlink_id.saturating_add(1);
                        hyperlinks.insert(id, link.uri().to_owned());
                        id
                    })
                });
                let marks = cell.zerowidth().unwrap_or(&[]);
                let combining_start = u32::try_from(combining.len()).unwrap_or(u32::MAX);
                let combining_len = marks.len().min(MAX_COMBINING_MARKS_PER_CELL) as u8;
                if combining_len > 0 {
                    combining.extend(marks.iter().take(usize::from(combining_len)));
                }
                cells.push(SnapshotCell {
                    ch: cell.c,
                    fg: resolve_dynamic_color(cell.fg, colors),
                    bg: resolve_dynamic_color(cell.bg, colors),
                    flags: cell.flags.into(),
                    hyperlink,
                    combining_start,
                    combining_len,
                });
            }
            cells.resize(cols.saturating_mul(rows), SnapshotCell::default());

            let style = term.cursor_style();
            let cursor = cursor_from(
                render_cursor.shape,
                style.blinking,
                render_cursor.point,
                display_offset,
                cols,
                rows,
            );

            Snapshot {
                cols,
                rows,
                cells,
                combining,
                cursor,
                selection: selection_spans(selection, display_offset, cols, rows),
                display_offset,
                history_size,
                modes: modes_from(mode),
                title,
            }
        };

        let mut guard = self
            .hyperlinks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clear();
        guard.extend(hyperlinks);

        snapshot
    }

    /// Current terminal modes without building a snapshot.
    ///
    /// Input is encoded before the frame paints, so it must not read modes from
    /// the previous frame's snapshot: a program that enables bracketed paste or
    /// application-cursor keys this frame would otherwise be encoded against the
    /// old state for one frame.
    ///
    /// Once the child has **exited**, the kitty keyboard flags are reported as zero.
    /// That case is unambiguous: no process can own the keyboard any more, and a shell
    /// left on the alternate screen would otherwise receive CSI-u for Ctrl+C.
    ///
    /// A TUI killed while the shell survives keeps its flags until the user resets the
    /// terminal with [`Session::reset_terminal`]. That is deliberate and matches kitty
    /// and alacritty; guessing from alt-screen transitions muted primary-screen apps
    /// and missed relaunched TUIs, so there is no such heuristic here.
    pub fn term_modes(&self) -> TermModes {
        let term = self.term.lock();
        let mut modes = modes_from(*term.mode());
        if self.is_exited() {
            modes.kitty_keyboard = 0;
        }
        modes
    }

    /// Reset the modes a killed TUI left latched, without touching anything else.
    ///
    /// Feeds the pointer-mode disables and a whole-stack kitty keyboard pop
    /// ([`RESET_MODES_FEED`]) through the same parser path as output, so alacritty
    /// clears its keyboard mode stack and the mouse/focus modes a dead app left
    /// behind. Bracketed paste, the alternate screen, scrollback, and the child's own
    /// state are untouched: a live shell or TUI legitimately owns them, so clearing
    /// them would desync the two parsers.
    ///
    /// Also returns the PTY query scanner to ground, drops pending replies, and clears
    /// DEC 2031 so a killed TUI's theme requests stop. Nothing is written to the
    /// child.
    ///
    /// Returns whether any of the cleared modes was actually set before the feed. The
    /// keyboard half is taken from the state after the pop, so a stack that did not
    /// fully clear can never report success while Ctrl+C still sends CSI-u.
    pub fn reset_terminal(&self) -> bool {
        let cleared = {
            let mut term = self.term.lock();
            let before = *term.mode();
            let keyboard_before = before.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL);
            let pointer_before = before.intersects(RESET_POINTER_MODES);
            let mut processor = alacritty_terminal::vte::ansi::Processor::<
                alacritty_terminal::vte::ansi::StdSyncHandler,
            >::new();
            processor.advance(&mut *term, RESET_MODES_FEED);
            let keyboard_cleared =
                keyboard_before && !term.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL);
            keyboard_cleared || pointer_before
        };
        if let Some(state) = &self.query_state {
            let mut state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.reset();
        }
        self.content_generation.fetch_add(1, Ordering::Release);
        (self.waker)();
        cleared
    }

    /// Start a selection at a viewport position.
    pub fn selection_start(&self, kind: SelectionType, col: usize, row: usize, side: Side) {
        let mut term = self.term.lock();
        let display_offset = term.grid().display_offset() as i32;
        let point = Point::new(
            Line(row_to_line(row, display_offset)),
            Column(clamp_column(term.columns(), col)),
        );
        term.selection = Some(Selection::new(selection_type(kind), point, side_of(side)));
        drop(term);
        self.content_generation.fetch_add(1, Ordering::Release);
    }

    /// Move the active selection's endpoint to a viewport position.
    pub fn selection_update(&self, col: usize, row: usize, side: Side) {
        let mut term = self.term.lock();
        let display_offset = term.grid().display_offset() as i32;
        let point = Point::new(
            Line(row_to_line(row, display_offset)),
            Column(clamp_column(term.columns(), col)),
        );
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side_of(side));
        }
        drop(term);
        self.content_generation.fetch_add(1, Ordering::Release);
    }

    /// Replace the selection from coordinates in one captured viewport.
    ///
    /// `display_offset` must come from the same [`Snapshot`] as the `(column, row)`
    /// pairs. Text output after that capture can still change the underlying cells;
    /// this method deliberately pins only the coordinate conversion, not content.
    pub fn selection_set_viewport(
        &self,
        kind: SelectionType,
        start: (usize, usize),
        start_side: Side,
        end: (usize, usize),
        end_side: Side,
        display_offset: usize,
    ) {
        let mut term = self.term.lock();
        let cols = term.columns();
        let display_offset = i32::try_from(display_offset).unwrap_or(i32::MAX);
        let point = |(col, row), side| {
            (
                Point::new(
                    Line(row_to_line(row, display_offset)),
                    Column(clamp_column(cols, col)),
                ),
                side_of(side),
            )
        };
        let (start_point, start_side) = point(start, start_side);
        let (end_point, end_side) = point(end, end_side);
        let mut selection = Selection::new(selection_type(kind), start_point, start_side);
        selection.update(end_point, end_side);
        term.selection = Some(selection);
        drop(term);
        self.content_generation.fetch_add(1, Ordering::Release);
    }

    /// Clear the local selection without writing to the child.
    pub fn clear_selection(&self) {
        let mut term = self.term.lock();
        term.selection = None;
        drop(term);
        self.content_generation.fetch_add(1, Ordering::Release);
    }

    // Kept for the existing UI caller; T5 owns that call site's migration.
    pub fn selection_clear(&self) {
        self.clear_selection();
    }

    pub fn selection_to_string(&self) -> Option<String> {
        let term = self.term.lock();
        term.selection_to_string()
    }

    /// Find the next match after a full-grid anchor, wrapping once at the document edge.
    ///
    /// Forward callers pass the previous hit's exclusive `end`; reverse callers pass its
    /// `start`. An anchor from before the latest resize is discarded and search starts afresh.
    pub fn search(
        &self,
        search: &SearchSpec,
        forward: bool,
        after: Option<SearchAnchor>,
    ) -> Option<SearchHit> {
        self.search_summary(search, forward, after).hit
    }

    /// Find the next match plus its 1-based position and total full-grid count.
    pub fn search_summary(
        &self,
        search: &SearchSpec,
        forward: bool,
        after: Option<SearchAnchor>,
    ) -> SearchSummary {
        let term = self.term.lock();
        let reflow = self.search_reflow.load(Ordering::Relaxed);
        let matches = find_term_matches(&term, search, reflow);
        let total = matches.len();
        if total == 0 {
            return SearchSummary::default();
        }
        let after = after.filter(|anchor| anchor.reflow == reflow);
        let found = if forward {
            let next = matches.iter().position(|hit| {
                after.is_none_or(|anchor| {
                    (hit.start.line, hit.start.column) >= (anchor.line, anchor.column)
                })
            });
            if after.is_some() {
                next.or(Some(0))
            } else {
                next
            }
        } else {
            let previous = matches.iter().rposition(|hit| {
                after.is_none_or(|anchor| {
                    (hit.end.line, hit.end.column) <= (anchor.line, anchor.column)
                })
            });
            if after.is_some() {
                previous.or(Some(total - 1))
            } else {
                previous
            }
        };
        match found {
            Some(pos) => SearchSummary {
                hit: Some(matches[pos]),
                index: pos + 1,
                total,
            },
            None => SearchSummary {
                hit: None,
                index: 0,
                total,
            },
        }
    }

    /// Count total matches across the entire scrollback and viewport.
    pub fn count_matches(&self, search: &SearchSpec) -> usize {
        let term = self.term.lock();
        count_term_matches(&term, search)
    }

    pub fn events(&self) -> &Receiver<SessionEvent> {
        &self.events_rx
    }

    /// Resolve a hyperlink id from the most recent snapshot.
    pub fn hyperlink(&self, id: u32) -> Option<String> {
        let guard = self
            .hyperlinks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(&id).cloned()
    }

    /// Stable monotonic identifier for this session instance.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Monotonic counter bumped whenever terminal content, scroll, selection,
    /// or layout changes. Callers can reuse cached snapshots while unchanged.
    pub fn content_generation(&self) -> u64 {
        self.content_generation.load(Ordering::Acquire)
    }

    /// Whether this session belongs to the currently visible tab. Background
    /// tabs skip UI wakeups on plain `Event::Wakeup` output.
    pub fn set_active(&self, active: bool) {
        self.active_tab.store(active, Ordering::Relaxed);
    }

    /// Last recorded child exit status, preserved even if the bounded event
    /// channel dropped the corresponding event under heavy output.
    pub fn exit_status(&self) -> Option<Option<i32>> {
        *self
            .exit_status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Whether the child asked for focus in/out reports (DECSET 1004).
    pub fn focus_reporting(&self) -> bool {
        if let Some(flag) = &self.focus_reporting {
            flag.load(Ordering::Acquire)
        } else {
            self.term.lock().mode().contains(TermMode::FOCUS_IN_OUT)
        }
    }

    /// Whether the child asked for light/dark reports (DECSET 2031).
    pub fn color_scheme_reporting(&self) -> bool {
        self.color_scheme_reporting.load(Ordering::Acquire)
    }

    /// Monotonic count of DEC mode 2031 enables.
    ///
    /// Every enable bumps it, so a new TUI that re-pushes `?2031h` (or a child that
    /// disables and re-enables inside one frame) still sends `CSI ? 997 n` to the new
    /// reporter when the cache is keyed on this generation.
    pub fn color_scheme_generation(&self) -> u32 {
        self.color_scheme_generation.load(Ordering::Acquire)
    }

    /// Read a dynamic OSC 4/10/11/12 palette override set by the child.
    pub fn dynamic_color(&self, index: usize) -> Option<illness_core::Rgb> {
        let term = self.term.lock();
        let color = term.colors()[index]?;
        Some(illness_core::Rgb::new(color.r, color.g, color.b))
    }

    /// Update the polarity reported for synchronous `CSI ? 996 n` queries.
    pub fn set_color_scheme_flag(&self, dark: bool) {
        self.scheme_dark.store(dark, Ordering::Release);
    }

    /// Tell the child the current colour scheme: `CSI ? 997;1 n` for dark, `;2 n` for light.
    ///
    /// Writes through [`Session::write`], i.e. the event loop's `Msg::Input` path, so it shares
    /// the ordering of all other input. Nothing is written unless the child enabled DEC mode
    /// 2031 first.
    pub fn set_color_scheme(&self, dark: bool) -> bool {
        let Some(bytes) = color_scheme_notification(self.color_scheme_reporting(), dark) else {
            return false;
        };
        self.try_send(Msg::Input(Cow::Owned(bytes.to_vec())))
    }

    /// Set the window title locally and notify the UI.
    pub fn write_title(&self, title: &str) {
        let title = truncate_title(title);
        set_title(&self.title, Some(title.clone()));
        let _ = self.events_tx.try_send(SessionEvent::Title(title));
        (self.waker)();
    }

    /// Current window title, if the child set one.
    pub fn title(&self) -> Option<String> {
        let guard = self
            .title
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()
    }

    /// Ask the event loop to stop, which closes the PTY and ends the child.
    pub fn shutdown(&self) {
        self.send(Msg::Shutdown);
    }

    fn send(&self, message: Msg) {
        let _ = self.try_send(message);
    }

    fn try_send(&self, message: Msg) -> bool {
        let Some(sender) = &self.sender else {
            return false;
        };
        match sender.send(message) {
            Ok(()) => true,
            Err(err) => {
                log::warn!("failed to send message to terminal event loop: {err}");
                false
            }
        }
    }

    /// Build an in-memory session without a PTY.
    ///
    /// `child_pid` stands in for the ConPTY child, so exit-path code can be
    /// tested without spawning a process.
    #[cfg(any(test, feature = "test-util"))]
    fn in_memory(
        cols: usize,
        rows: usize,
        waker: Arc<dyn Fn() + Send + Sync>,
        child_pid: Option<u32>,
    ) -> Self {
        let grid = sanitized_grid(GridSize::new(cols, rows));
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (events_tx, events_rx) = bounded(SESSION_EVENT_CAPACITY);
        let title = Arc::new(Mutex::new(None));
        let exited = Arc::new(AtomicBool::new(false));
        let exit_status = Arc::new(Mutex::new(None));
        let content_generation = Arc::new(AtomicU64::new(1));
        let active_tab = Arc::new(AtomicBool::new(true));
        let proxy = EventProxy {
            events: events_tx.clone(),
            waker: waker.clone(),
            title: title.clone(),
            exited: exited.clone(),
            exit_status: exit_status.clone(),
            content_generation: content_generation.clone(),
            active_tab: active_tab.clone(),
        };
        let config = term_config(SCROLLBACK_LINES, CursorKind::Block);
        let term = Term::new(config, &grid, proxy);
        let color_scheme_reporting = Arc::new(AtomicBool::new(false));
        let color_scheme_generation = Arc::new(AtomicU32::new(0));
        let scheme_dark = Arc::new(AtomicBool::new(true));
        let query_state = Arc::new(Mutex::new(QueryShared::with_handles(
            color_scheme_reporting.clone(),
            color_scheme_generation.clone(),
            Arc::new(AtomicBool::new(false)),
            scheme_dark.clone(),
        )));

        Self {
            id,
            term: Arc::new(FairMutex::new(term)),
            sender: None,
            events_tx,
            events_rx,
            waker,
            title,
            exited,
            exit_status,
            content_generation,
            active_tab,
            focus_reporting: None,
            hyperlinks: Mutex::new(HashMap::new()),
            search_reflow: AtomicU64::new(0),
            pty_cell_px: Arc::new(AtomicU32::new(pack_cell_px((8, 16)))),
            color_scheme_reporting,
            color_scheme_generation,
            scheme_dark,
            query_state: Some(query_state),
            child_pid,
            #[cfg(any(test, feature = "test-util"))]
            captured_writes: Mutex::new(Vec::new()),
        }
    }

    /// In-memory session with a synthetic child pid, for tests in other crates.
    #[cfg(feature = "test-util")]
    pub fn without_pty(cols: usize, rows: usize, child_pid: Option<u32>) -> Self {
        Self::in_memory(cols, rows, Arc::new(|| {}), child_pid)
    }

    /// Mark an in-memory session as if its child had already exited.
    #[cfg(feature = "test-util")]
    pub fn mark_exited(&self) {
        self.exited.store(true, Ordering::Release);
    }

    #[cfg(test)]
    fn from_term_for_test_with_waker(
        cols: usize,
        rows: usize,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::in_memory(cols, rows, waker, None)
    }

    /// Build an in-memory session without a PTY for tests.
    #[cfg(test)]
    fn from_term_for_test(cols: usize, rows: usize) -> Self {
        Self::from_term_for_test_with_waker(cols, rows, Arc::new(|| {}))
    }

    /// Feed raw VT bytes into the test terminal.
    #[cfg(any(test, feature = "test-util"))]
    pub fn feed_for_test(&self, bytes: &[u8]) {
        let mut processor = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        let mut term = self.term.lock();
        processor.advance(&mut *term, bytes);
        drop(term);
        self.content_generation.fetch_add(1, Ordering::Release);
    }

    /// Test hook: the scanner state shared with the PTY query reader.
    #[cfg(test)]
    fn query_state_for_test(&self) -> &Arc<Mutex<QueryShared>> {
        self.query_state.as_ref().expect("test session query state")
    }

    /// Drain every byte [`Session::write`] has been asked to send.
    #[cfg(any(test, feature = "test-util"))]
    pub fn take_captured_writes_for_test(&self) -> Vec<u8> {
        let mut captured = self
            .captured_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *captured)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn sanitized_grid(grid: GridSize) -> GridSize {
    // Alacritty requires at least two columns to hold a wide character.
    GridSize::new(grid.cols.max(2), grid.rows.max(1))
}

fn term_config(scrollback: usize, cursor: CursorKind) -> TermConfig {
    TermConfig {
        scrolling_history: scrollback.max(1),
        default_cursor_style: CursorStyle {
            shape: cursor_shape(cursor),
            blinking: true,
        },
        // The kitty keyboard protocol is implemented by alacritty but opt-in.
        kitty_keyboard: true,
        ..TermConfig::default()
    }
}

fn cursor_shape(cursor: CursorKind) -> CursorShape {
    match cursor {
        CursorKind::Block => CursorShape::Block,
        CursorKind::Beam => CursorShape::Beam,
        CursorKind::Underline => CursorShape::Underline,
    }
}

fn window_size(grid: GridSize, cell_px: (u16, u16)) -> WindowSize {
    WindowSize {
        num_lines: u16::try_from(grid.rows).unwrap_or(u16::MAX),
        num_cols: u16::try_from(grid.cols).unwrap_or(u16::MAX),
        cell_width: cell_px.0,
        cell_height: cell_px.1,
    }
}

fn clamp_column(cols: usize, col: usize) -> usize {
    col.min(cols.saturating_sub(1))
}

fn row_to_line(row: usize, display_offset: i32) -> i32 {
    i32::try_from(row)
        .unwrap_or(i32::MAX)
        .saturating_sub(display_offset)
}

fn selection_type(kind: SelectionType) -> TermSelectionType {
    match kind {
        SelectionType::Simple => TermSelectionType::Simple,
        SelectionType::Block => TermSelectionType::Block,
        SelectionType::Semantic => TermSelectionType::Semantic,
        SelectionType::Lines => TermSelectionType::Lines,
    }
}

fn side_of(side: Side) -> Direction {
    match side {
        Side::Left => Direction::Left,
        Side::Right => Direction::Right,
    }
}

fn resolve_dynamic_color(
    color: alacritty_terminal::vte::ansi::Color,
    colors: &alacritty_terminal::term::color::Colors,
) -> alacritty_terminal::vte::ansi::Color {
    use alacritty_terminal::vte::ansi::Color;

    match color {
        Color::Indexed(index) => colors[usize::from(index)].map_or(color, Color::Spec),
        Color::Named(named) => colors[named].map_or(color, Color::Spec),
        Color::Spec(_) => color,
    }
}

fn modes_from(mode: TermMode) -> TermModes {
    TermModes {
        app_cursor: mode.contains(TermMode::APP_CURSOR),
        bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
        mouse_reporting: mode.intersects(TermMode::MOUSE_MODE),
        sgr_mouse: mode.contains(TermMode::SGR_MOUSE),
        utf8_mouse: mode.contains(TermMode::UTF8_MOUSE),
        mouse_drag: mode.contains(TermMode::MOUSE_DRAG),
        mouse_motion: mode.contains(TermMode::MOUSE_MOTION),
        alternate_screen: mode.contains(TermMode::ALT_SCREEN),
        focus_reporting: mode.contains(TermMode::FOCUS_IN_OUT),
        // alacritty stores the kitty flags high in `TermMode`; the protocol reports them as the
        // low byte, so shift them back down to their wire value.
        kitty_keyboard: ((mode & TermMode::KITTY_KEYBOARD_PROTOCOL).bits()
            >> KITTY_KEYBOARD_PROTOCOL_SHIFT) as u8,
    }
}

fn cursor_from(
    shape: CursorShape,
    blinking: bool,
    point: Point,
    display_offset: usize,
    cols: usize,
    rows: usize,
) -> Cursor {
    let row = point.line.0.saturating_add(display_offset as i32);
    let visible = shape != CursorShape::Hidden && row >= 0 && (row as usize) < rows;
    let kind = match shape {
        CursorShape::Underline => illness_core::CursorKind::Underline,
        CursorShape::Beam => illness_core::CursorKind::Beam,
        CursorShape::Block | CursorShape::HollowBlock | CursorShape::Hidden => {
            illness_core::CursorKind::Block
        }
    };
    Cursor {
        col: clamp_column(cols, point.column.0),
        row: usize::try_from(row)
            .unwrap_or(0)
            .min(rows.saturating_sub(1)),
        kind,
        blinking,
        visible,
    }
}

fn selection_spans(
    selection: Option<alacritty_terminal::selection::SelectionRange>,
    display_offset: usize,
    cols: usize,
    rows: usize,
) -> Vec<SelectionSpan> {
    let Some(range) = selection else {
        return Vec::new();
    };
    if cols == 0 || rows == 0 {
        return Vec::new();
    }

    let offset = i32::try_from(display_offset).unwrap_or(i32::MAX);
    let start_row = range.start.line.0.saturating_add(offset);
    let end_row = range.end.line.0.saturating_add(offset);
    if end_row < 0 || start_row >= rows as i32 {
        return Vec::new();
    }

    let first = start_row.max(0) as usize;
    let last = end_row.min(rows as i32 - 1) as usize;
    let start_col = range.start.column.0.min(cols - 1);
    let end_col = range.end.column.0.min(cols - 1);

    (first..=last)
        .map(|row| {
            let row_start = if range.is_block || (row == first && start_row >= 0) {
                start_col
            } else {
                0
            };
            let row_end = if range.is_block || (row == last && end_row < rows as i32) {
                end_col
            } else {
                cols - 1
            };
            SelectionSpan {
                start: (row, row_start.min(row_end)),
                end: (row, row_end.max(row_start)),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use alacritty_terminal::vte::ansi::Rgb;
    use illness_core::CursorKind;

    use super::*;
    use crate::input::{Key, KeyInput, KeyModes, Mods, encode_key};
    use crate::search::{CellSpan, SearchAnchor, SearchHit, SearchSpec, find_visible_matches};
    use crate::snapshot::{CellFlags, SelectionType, Side};

    fn assert_hit(hit: Option<SearchHit>, start: (i32, usize), end: (i32, usize)) -> SearchHit {
        let hit = hit.expect("search hit");
        assert_eq!((hit.start.line, hit.start.column), start);
        assert_eq!((hit.end.line, hit.end.column), end);
        hit
    }

    fn next_hit(
        session: &Session,
        search: &SearchSpec,
        forward: bool,
        after: Option<SearchAnchor>,
    ) -> Option<SearchHit> {
        session.search(search, forward, after)
    }

    #[test]
    fn case_toggle_filters() {
        let session = session(11, 1);
        session.feed_for_test(b"Alpha alpha");
        let snapshot = session.snapshot();

        let insensitive = SearchSpec::new("Alpha", false, false).expect("literal regex");
        assert_eq!(
            find_visible_matches(&snapshot, &insensitive),
            vec![
                CellSpan {
                    row: 0,
                    start_col: 0,
                    end_col: 5
                },
                CellSpan {
                    row: 0,
                    start_col: 6,
                    end_col: 11
                },
            ]
        );

        let sensitive = SearchSpec::new("Alpha", true, false).expect("literal regex");
        assert_eq!(
            find_visible_matches(&snapshot, &sensitive),
            vec![CellSpan {
                row: 0,
                start_col: 0,
                end_col: 5
            }]
        );
    }

    #[test]
    fn wide_spans() {
        let session = session(8, 2);
        session.feed_for_test("你好".as_bytes());
        let snapshot = session.snapshot();
        assert!(
            snapshot
                .cell(1, 0)
                .expect("spacer")
                .flags
                .contains(CellFlags::WIDE_CHAR_SPACER)
        );

        let both = SearchSpec::new("你好", true, false).expect("literal regex");
        assert_eq!(
            find_visible_matches(&snapshot, &both),
            vec![CellSpan {
                row: 0,
                start_col: 0,
                end_col: 4
            }]
        );

        let second = SearchSpec::new("好", true, false).expect("literal regex");
        assert_eq!(
            find_visible_matches(&snapshot, &second),
            vec![CellSpan {
                row: 0,
                start_col: 2,
                end_col: 4
            }]
        );
    }

    #[test]
    fn combining_only_match_has_no_cell_span() {
        let session = session(8, 2);
        session.feed_for_test("e\u{301}x".as_bytes());
        let snapshot = session.snapshot();
        assert_eq!(
            snapshot.zero_width(snapshot.cell(0, 0).expect("base")),
            ['\u{301}']
        );

        let combined = SearchSpec::new("e\u{301}", true, false).expect("literal regex");
        assert_eq!(
            find_visible_matches(&snapshot, &combined),
            vec![CellSpan {
                row: 0,
                start_col: 0,
                end_col: 1
            }]
        );
        let mark_only = SearchSpec::new("\u{301}", true, false).expect("literal regex");
        assert!(find_visible_matches(&snapshot, &mark_only).is_empty());
        assert!(next_hit(&session, &mark_only, true, None).is_none());
    }

    #[test]
    fn regex_modes() {
        let session = session(3, 1);
        session.feed_for_test(b"abc");
        let snapshot = session.snapshot();
        let literal = SearchSpec::new("a.c", true, false).expect("literal regex");
        assert!(find_visible_matches(&snapshot, &literal).is_empty());

        let regex = SearchSpec::new("a.c", true, true).expect("valid regex");
        assert_eq!(
            find_visible_matches(&snapshot, &regex),
            vec![CellSpan {
                row: 0,
                start_col: 0,
                end_col: 3
            }]
        );
        assert!(SearchSpec::new("[", true, true).is_err());

        let zero_width = SearchSpec::new("^", true, true).expect("valid zero-width regex");
        assert!(find_visible_matches(&snapshot, &zero_width).is_empty());
        assert!(next_hit(&session, &zero_width, true, None).is_none());
    }

    #[test]
    fn wrapped_match_uses_physical_viewport_ranges() {
        let session = session(4, 3);
        session.feed_for_test(b"xxabc");
        let snapshot = session.snapshot();
        assert!(
            snapshot
                .cell(3, 0)
                .expect("wrapped cell")
                .flags
                .contains(CellFlags::WRAPLINE)
        );
        assert_eq!(snapshot.cell(0, 1).map(|cell| cell.ch), Some('c'));

        let search = SearchSpec::new("abc", true, false).expect("literal regex");
        assert_eq!(
            find_visible_matches(&snapshot, &search),
            vec![
                CellSpan {
                    row: 0,
                    start_col: 2,
                    end_col: 4
                },
                CellSpan {
                    row: 1,
                    start_col: 0,
                    end_col: 1
                },
            ]
        );
        assert_hit(next_hit(&session, &search, true, None), (0, 2), (1, 1));
    }

    #[test]
    fn next_uses_last_origin() {
        let session = session(20, 5);
        session.feed_for_test(b"alpha\r\nbeta alpha\r\nalpha");
        let search = SearchSpec::new("alpha", true, false).expect("literal regex");

        let first = assert_hit(next_hit(&session, &search, true, None), (0, 0), (0, 5));
        let second = assert_hit(
            next_hit(&session, &search, true, Some(first.end)),
            (1, 5),
            (1, 10),
        );
        let third = assert_hit(
            next_hit(&session, &search, true, Some(second.end)),
            (2, 0),
            (2, 5),
        );
        assert_hit(
            next_hit(&session, &search, true, Some(third.end)),
            (0, 0),
            (0, 5),
        );

        let last = assert_hit(next_hit(&session, &search, false, None), (2, 0), (2, 5));
        let previous = assert_hit(
            next_hit(&session, &search, false, Some(last.start)),
            (1, 5),
            (1, 10),
        );
        let oldest = assert_hit(
            next_hit(&session, &search, false, Some(previous.start)),
            (0, 0),
            (0, 5),
        );
        assert_hit(
            next_hit(&session, &search, false, Some(oldest.start)),
            (2, 0),
            (2, 5),
        );
    }

    #[test]
    fn history_growth_keeps_absolute_anchors() {
        let session = session(20, 3);
        session.feed_for_test(b"alpha\r\nbeta alpha");
        let search = SearchSpec::new("alpha", true, false).expect("literal regex");
        let first = next_hit(&session, &search, true, None).expect("first hit");
        let second = next_hit(&session, &search, true, Some(first.end)).expect("second hit");

        session.feed_for_test(b"\r\nthird\r\nfourth\r\nfifth\r\nsixth");
        assert!(session.snapshot().history_size > 0);
        assert_eq!(next_hit(&session, &search, true, None), Some(first));
        assert_eq!(
            next_hit(&session, &search, true, Some(first.end)),
            Some(second)
        );
    }

    #[test]
    fn reflow_invalidates_navigation_anchor() {
        let session = session(40, 3);
        session.feed_for_test(b"alpha alpha alpha");
        let search = SearchSpec::new("alpha", true, false).expect("literal regex");
        let first = next_hit(&session, &search, true, None).expect("first hit");
        let second = next_hit(&session, &search, true, Some(first.end)).expect("second hit");
        assert_hit(
            next_hit(&session, &search, true, Some(second.end)),
            (0, 12),
            (0, 17),
        );

        session.resize(GridSize::new(8, 3), (8, 16));
        let fresh = next_hit(&session, &search, true, None);
        assert_eq!(next_hit(&session, &search, true, Some(second.end)), fresh);
    }

    #[test]
    fn row_resize_preserves_absolute_navigation_anchors() {
        let session = session(20, 2);
        session.feed_for_test(b"alpha\r\nbeta alpha\r\nthird");
        let search = SearchSpec::new("alpha", true, false).expect("literal regex");
        let first = next_hit(&session, &search, true, None).expect("first hit");
        let second = next_hit(&session, &search, true, Some(first.end)).expect("second hit");

        session.resize(GridSize::new(20, 4), (8, 16));
        assert_eq!(next_hit(&session, &search, true, None), Some(first));
        assert_eq!(
            next_hit(&session, &search, true, Some(first.end)),
            Some(second)
        );
    }

    #[test]
    fn view_reset_helpers_do_not_write_pty() {
        let session = session(20, 3);
        session.feed_for_test(b"zero\r\none\r\ntwo\r\nthree\r\nfour");
        session.scroll(2);
        session.selection_start(SelectionType::Simple, 0, 0, Side::Left);
        let writes = session
            .captured_writes
            .lock()
            .expect("captured writes")
            .len();

        session.clear_selection();
        assert_eq!(session.selection_to_string(), None);
        assert_eq!(session.snapshot().display_offset, 2);
        session.scroll_to_live();
        assert_eq!(session.snapshot().display_offset, 0);
        assert_eq!(
            session
                .captured_writes
                .lock()
                .expect("captured writes")
                .len(),
            writes
        );
    }

    fn session(cols: usize, rows: usize) -> Session {
        Session::from_term_for_test(cols, rows)
    }

    /// Captures every alacritty event so tests can inspect the replies a real `Term` emits.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<Event>>>);

    impl Captured {
        fn take(&self) -> Vec<Event> {
            std::mem::take(&mut *self.0.lock().expect("captured events"))
        }

        fn pty_writes(&self) -> Vec<String> {
            self.take()
                .into_iter()
                .filter_map(|event| match event {
                    Event::PtyWrite(text) => Some(text),
                    _ => None,
                })
                .collect()
        }
    }

    impl EventListener for Captured {
        fn send_event(&self, event: Event) {
            self.0.lock().expect("captured events").push(event);
        }
    }

    /// Build a term with its own listener and feed it VT bytes.
    fn fed_term(
        config: TermConfig,
        cols: usize,
        rows: usize,
        bytes: &[u8],
    ) -> (Term<Captured>, Captured) {
        let listener = Captured::default();
        let mut term = Term::new(config, &GridSize::new(cols, rows), listener.clone());
        let mut processor = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        processor.advance(&mut term, bytes);
        (term, listener)
    }

    #[test]
    fn test_snapshot_shape() {
        let snapshot = session(80, 24).snapshot();
        assert_eq!(snapshot.cols, 80);
        assert_eq!(snapshot.rows, 24);
        assert_eq!(snapshot.cells.len(), 80 * 24);
        assert_eq!(snapshot.cells.len(), 1920);
        assert!(snapshot.selection.is_empty());
        assert!(!snapshot.cursor.visible || snapshot.cursor.row < 24);
    }

    #[test]
    fn test_color_passthrough() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[38;2;10;20;30mX");
        let snapshot = session.snapshot();
        let cell = snapshot.cell(0, 0).expect("cell");
        assert_eq!(cell.ch, 'X');
        assert_eq!(cell.fg, spec(10, 20, 30));
    }

    fn spec(r: u8, g: u8, b: u8) -> alacritty_terminal::vte::ansi::Color {
        alacritty_terminal::vte::ansi::Color::Spec(Rgb { r, g, b })
    }

    #[test]
    fn test_selection_range() {
        let session = session(20, 5);
        session.feed_for_test(b"abc");
        session.selection_start(SelectionType::Simple, 0, 0, Side::Left);
        session.selection_update(3, 0, Side::Left);

        assert_eq!(session.selection_to_string().as_deref(), Some("abc"));
        let spans = session.snapshot().selection;
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start, (0, 0));
        assert_eq!(spans[0].end, (0, 2));

        session.clear_selection();
        assert_eq!(session.selection_to_string(), None);
    }

    #[test]
    fn viewport_selection_uses_supplied_snapshot_offset() {
        let session = session(20, 3);
        session.feed_for_test(b"zero\r\none\r\ntwo\r\nthree\r\nfour");
        session.scroll(2);
        let display_offset = session.snapshot().display_offset;
        assert_eq!(display_offset, 2);

        // The native text view can commit after the terminal has already snapped live.
        session.scroll_to_live();
        session.selection_set_viewport(
            SelectionType::Simple,
            (0, 0),
            Side::Left,
            (3, 1),
            Side::Right,
            display_offset,
        );
        assert_eq!(session.selection_to_string().as_deref(), Some("zero\none"));

        session.scroll(2);
        assert_eq!(
            session.snapshot().selection,
            vec![
                SelectionSpan {
                    start: (0, 0),
                    end: (0, 19)
                },
                SelectionSpan {
                    start: (1, 0),
                    end: (1, 3)
                },
            ]
        );
    }

    #[test]
    fn viewport_selection_preserves_reversed_endpoint_sides() {
        let session = session(4, 2);
        session.feed_for_test(b"abcd\r\nEFGH");
        session.selection_set_viewport(
            SelectionType::Simple,
            (3, 1),
            Side::Left,
            (1, 0),
            Side::Right,
            0,
        );

        assert_eq!(session.selection_to_string().as_deref(), Some("cd\nEFG"));
        assert_eq!(
            session.snapshot().selection,
            vec![
                SelectionSpan {
                    start: (0, 2),
                    end: (0, 3)
                },
                SelectionSpan {
                    start: (1, 0),
                    end: (1, 2)
                },
            ]
        );
    }

    #[test]
    fn viewport_selection_clamps_out_of_range_coordinates() {
        let session = session(4, 2);
        session.feed_for_test(b"abcd\r\nEFGH");
        session.selection_set_viewport(
            SelectionType::Simple,
            (usize::MAX, usize::MAX),
            Side::Right,
            (usize::MAX, usize::MAX),
            Side::Left,
            0,
        );

        assert_eq!(session.selection_to_string().as_deref(), Some("H"));
        assert_eq!(
            session.snapshot().selection,
            vec![SelectionSpan {
                start: (1, 3),
                end: (1, 3)
            }]
        );
    }

    #[test]
    fn cell_attributes_and_wide_cells_are_mirrored() {
        // Bit values are part of the contract with the renderer.
        assert_eq!(CellFlags::INVERSE.bits(), 0x0001);
        assert_eq!(CellFlags::BOLD.bits(), 0x0002);
        assert_eq!(CellFlags::ITALIC.bits(), 0x0004);
        assert_eq!(CellFlags::UNDERLINE.bits(), 0x0008);
        assert_eq!(CellFlags::WIDE_CHAR.bits(), 0x0020);
        assert_eq!(CellFlags::WIDE_CHAR_SPACER.bits(), 0x0040);
        assert_eq!(CellFlags::DIM.bits(), 0x0080);
        assert_eq!(CellFlags::HIDDEN.bits(), 0x0100);
        assert_eq!(CellFlags::STRIKETHROUGH.bits(), 0x0200);
        assert_eq!(CellFlags::ALL_UNDERLINES.bits(), 0x7808);

        let session = session(20, 5);
        session.feed_for_test(b"\x1b[1;2;3;4;7;8;9mX");
        let flags = session.snapshot().cell(0, 0).expect("styled cell").flags;
        for flag in [
            CellFlags::BOLD,
            CellFlags::ITALIC,
            CellFlags::UNDERLINE,
            CellFlags::STRIKETHROUGH,
            CellFlags::INVERSE,
            CellFlags::DIM,
            CellFlags::HIDDEN,
        ] {
            assert!(flags.contains(flag), "missing {flag:?}");
        }

        let wide_session = Session::from_term_for_test(20, 5);
        wide_session.feed_for_test("中".as_bytes());
        let snapshot = wide_session.snapshot();
        let wide = snapshot.cell(0, 0).expect("wide cell");
        assert_eq!(wide.ch, '中');
        assert!(wide.flags.contains(CellFlags::WIDE_CHAR));
        let spacer = snapshot.cell(1, 0).expect("spacer cell");
        assert!(spacer.flags.contains(CellFlags::WIDE_CHAR_SPACER));
    }

    #[test]
    fn cells_are_copied_row_major() {
        let session = session(20, 5);
        session.feed_for_test(b"ab\r\ncd");
        let snapshot = session.snapshot();
        assert_eq!(snapshot.cell(0, 0).map(|cell| cell.ch), Some('a'));
        assert_eq!(snapshot.cell(1, 0).map(|cell| cell.ch), Some('b'));
        assert_eq!(snapshot.cell(0, 1).map(|cell| cell.ch), Some('c'));
        assert_eq!(snapshot.cell(1, 1).map(|cell| cell.ch), Some('d'));
        assert_eq!(snapshot.cell(19, 4).map(|cell| cell.ch), Some(' '));
    }

    #[test]
    fn block_selection_emits_one_span_per_row() {
        let session = session(20, 5);
        session.feed_for_test(b"abcdef\r\nghijkl");
        session.selection_start(SelectionType::Block, 1, 0, Side::Left);
        session.selection_update(3, 1, Side::Right);

        let spans = session.snapshot().selection;
        assert_eq!(
            spans,
            vec![
                SelectionSpan {
                    start: (0, 1),
                    end: (0, 3)
                },
                SelectionSpan {
                    start: (1, 1),
                    end: (1, 3)
                },
            ]
        );
    }

    #[test]
    fn test_title_event() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let session = Session::from_term_for_test_with_waker(
            20,
            5,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            }),
        );
        session.feed_for_test(b"\x1b]2;illness\x07");

        assert_eq!(session.title().as_deref(), Some("illness"));
        assert!(calls.load(Ordering::Relaxed) > 0);
        let events: Vec<_> = session.events().try_iter().collect();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, SessionEvent::Title(title) if title == "illness"))
        );
    }

    #[test]
    fn test_resize_reflows() {
        let session = session(80, 24);
        session.feed_for_test(b"hello world");
        session.resize(GridSize::new(40, 10), (8, 16));

        let snapshot = session.snapshot();
        assert_eq!(snapshot.cols, 40);
        assert_eq!(snapshot.rows, 10);
        assert_eq!(snapshot.cells.len(), 400);
        let row: String = snapshot.cells[..11].iter().map(|cell| cell.ch).collect();
        assert_eq!(row, "hello world");
    }

    #[test]
    fn snapshot_preserves_combining_marks() {
        let session = session(20, 3);
        session.feed_for_test("e\u{301}".as_bytes());

        let snapshot = session.snapshot();
        let cell = snapshot.cell(0, 0).expect("cell");
        assert_eq!(cell.ch, 'e');
        assert_eq!(snapshot.zero_width(cell), ['\u{301}']);
        assert!(
            snapshot
                .zero_width(snapshot.cell(1, 0).expect("empty cell"))
                .is_empty()
        );
    }

    #[test]
    fn snapshot_caps_combining_marks_per_cell() {
        let session = session(20, 3);
        let mut payload = String::from("a");
        for _ in 0..255 {
            payload.push('\u{301}');
        }
        session.feed_for_test(payload.as_bytes());

        let snapshot = session.snapshot();
        let cell = snapshot.cell(0, 0).expect("cell");
        assert_eq!(cell.ch, 'a');
        assert_eq!(
            snapshot.zero_width(cell).len(),
            MAX_COMBINING_MARKS_PER_CELL
        );
    }

    #[test]
    fn scrollback_maps_selection_into_viewport() {
        let session = session(20, 5);
        for _ in 0..10 {
            session.feed_for_test(b"line\r\n");
        }
        session.scroll(3);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.display_offset, 3);
        assert!(snapshot.history_size >= 3);

        let top_row = snapshot.cells[..4]
            .iter()
            .map(|cell| cell.ch)
            .collect::<String>();
        assert_eq!(top_row, "line");

        session.selection_start(SelectionType::Simple, 0, 0, Side::Left);
        session.selection_update(4, 0, Side::Left);
        assert_eq!(session.selection_to_string().as_deref(), Some("line"));
        let spans = session.snapshot().selection;
        assert_eq!(
            spans,
            vec![SelectionSpan {
                start: (0, 0),
                end: (0, 3)
            }]
        );
    }

    #[test]
    fn modes_reflect_terminal_sequences() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1049h");
        let modes = session.snapshot().modes;
        assert!(modes.app_cursor);
        assert!(modes.bracketed_paste);
        assert!(modes.mouse_reporting);
        assert!(modes.sgr_mouse);
        assert!(modes.alternate_screen);
    }

    #[test]
    fn term_modes_match_the_snapshot_modes() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1004h\x1b[?1049h");

        assert_eq!(session.term_modes(), session.snapshot().modes);
    }

    #[test]
    fn modes_capture_drag_and_motion_flags() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[?1002h");
        let modes = session.term_modes();
        assert!(modes.mouse_reporting);
        assert!(modes.mouse_drag);
        assert!(!modes.mouse_motion);

        session.feed_for_test(b"\x1b[?1002l\x1b[?1003h");
        let modes = session.term_modes();
        assert!(modes.mouse_reporting);
        assert!(!modes.mouse_drag);
        assert!(modes.mouse_motion);

        session.feed_for_test(b"\x1b[?1003l\x1b[?1000h");
        let modes = session.term_modes();
        assert!(modes.mouse_reporting);
        assert!(!modes.mouse_drag);
        assert!(!modes.mouse_motion);
    }

    #[test]
    fn kitty_keyboard_queries_and_mode_stack_are_tracked() {
        let session = session(20, 5);

        // A bare query reports the empty mode stack.
        session.feed_for_test(b"\x1b[?u");
        let writes: Vec<Vec<u8>> = session
            .events()
            .try_iter()
            .filter_map(|event| match event {
                SessionEvent::PtyWrite(bytes) => Some(bytes),
                _ => None,
            })
            .collect();
        assert_eq!(writes, vec![b"\x1b[?0u".to_vec()]);
        assert_eq!(session.term_modes().kitty_keyboard, 0);

        // Pushing mode 5 must show up in both the reply and `TermModes`.
        session.feed_for_test(b"\x1b[>5u");
        session.feed_for_test(b"\x1b[?u");
        let writes: Vec<Vec<u8>> = session
            .events()
            .try_iter()
            .filter_map(|event| match event {
                SessionEvent::PtyWrite(bytes) => Some(bytes),
                _ => None,
            })
            .collect();
        assert_eq!(writes, vec![b"\x1b[?5u".to_vec()]);
        assert_eq!(session.term_modes().kitty_keyboard, 5);
        assert_eq!(session.snapshot().modes.kitty_keyboard, 5);

        // Popping restores the empty stack.
        session.feed_for_test(b"\x1b[<u");
        session.feed_for_test(b"\x1b[?u");
        let writes: Vec<Vec<u8>> = session
            .events()
            .try_iter()
            .filter_map(|event| match event {
                SessionEvent::PtyWrite(bytes) => Some(bytes),
                _ => None,
            })
            .collect();
        assert_eq!(writes, vec![b"\x1b[?0u".to_vec()]);
        assert_eq!(session.term_modes().kitty_keyboard, 0);
    }

    #[test]
    fn kitty_flags_clear_once_the_child_exits() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[>5u");
        let ctrl_c = || {
            encode_key(
                KeyInput::new(
                    Key::Char('c'),
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    None,
                ),
                KeyModes {
                    kitty_keyboard: session.term_modes().kitty_keyboard,
                    ..KeyModes::default()
                },
            )
        };
        assert_eq!(session.term_modes().kitty_keyboard, 5);
        assert_eq!(ctrl_c(), b"\x1b[99;5u".to_vec());

        session.exited.store(true, Ordering::Release);

        assert!(session.is_exited());
        // The encoder must see an empty kitty stack, or a shell prompt left on the
        // alternate screen would receive CSI-u for Ctrl+C and the user could not interrupt.
        assert_eq!(session.term_modes().kitty_keyboard, 0);
        assert_eq!(ctrl_c(), vec![0x03]);
        // The raw `Term` flags are untouched; only the encoder's view is masked.
        assert_eq!(session.snapshot().modes.kitty_keyboard, 5);
    }

    #[test]
    fn kitty_flags_survive_leaving_the_alternate_screen() {
        let session = session(20, 5);
        // A primary-screen app sets flags, then a TUI borrows the alternate screen.
        session.feed_for_test(b"\x1b[>5u\x1b[?1049h");
        assert!(session.term_modes().alternate_screen);
        assert_eq!(session.term_modes().kitty_keyboard, 0);

        // Leaving restores the primary screen's stack; no heuristic mutes it.
        session.feed_for_test(b"\x1b[?1049l");
        assert!(!session.term_modes().alternate_screen);
        assert_eq!(session.term_modes().kitty_keyboard, 5);
    }

    #[test]
    fn a_tui_killed_without_leaving_the_alternate_screen_keeps_its_flags() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[?1049h\x1b[>5u");
        assert_eq!(session.term_modes().kitty_keyboard, 5);

        // Killed without `?1049l`: the shell survives and the flags stay latched,
        // exactly like kitty and alacritty. `reset_terminal` is the recovery.
        assert_eq!(session.term_modes().kitty_keyboard, 5);
        session.exited.store(true, Ordering::Release);
        assert!(session.reset_terminal());
        assert_eq!(session.term_modes().kitty_keyboard, 0);
    }

    #[test]
    fn primary_screen_kitty_flags_survive_without_a_transition() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[>5u");
        assert!(!session.term_modes().alternate_screen);
        assert_eq!(session.term_modes().kitty_keyboard, 5);
        // Repeated reads on the primary screen never mask what the child set.
        assert_eq!(session.term_modes().kitty_keyboard, 5);
    }

    #[test]
    fn a_relaunched_tui_keeps_the_same_flags_visible() {
        let session = session(20, 5);
        // Push, pop, and push the exact same flag set again. A stale mask keyed on
        // the previous value would leave the encoder blind to the relaunch.
        session.feed_for_test(b"\x1b[>5u\x1b[<u");
        assert_eq!(session.term_modes().kitty_keyboard, 0);
        session.feed_for_test(b"\x1b[>5u");
        assert_eq!(session.term_modes().kitty_keyboard, 5);
        assert_eq!(
            encode_key(
                KeyInput::new(
                    Key::Char('c'),
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    None,
                ),
                KeyModes {
                    kitty_keyboard: session.term_modes().kitty_keyboard,
                    ..KeyModes::default()
                },
            ),
            b"\x1b[99;5u".to_vec()
        );
    }

    #[test]
    fn reset_terminal_clears_keyboard_and_mouse_but_keeps_shell_owned_modes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let session = Session::from_term_for_test_with_waker(
            20,
            5,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            }),
        );
        session
            .feed_for_test(b"\x1b[?1049h\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[>5u\x1b]0;title\x07");
        assert_eq!(session.term_modes().kitty_keyboard, 5);

        // Put the scanner mid-paste with DEC 2031 on, then reset.
        {
            let state = session.query_state_for_test();
            let mut state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.scan_for_test(b"\x1b[?2031h\x1b[200~");
            assert!(!state.scanner_in_ground());
        }
        assert!(session.color_scheme_reporting());
        let generation = session.color_scheme_generation();
        let before = calls.load(Ordering::Relaxed);

        assert!(
            session.reset_terminal(),
            "kitty and mouse modes were latched"
        );

        // Nothing reaches the child; the feed goes to our own `Term` only.
        assert!(session.take_captured_writes_for_test().is_empty());
        {
            let state = session.query_state_for_test();
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(state.scanner_in_ground());
        }
        // DEC 2031 is cleared: a killed TUI must stop receiving theme reports.
        assert!(!session.color_scheme_reporting());
        assert_eq!(session.color_scheme_generation(), generation);
        assert!(
            calls.load(Ordering::Relaxed) > before,
            "no repaint requested"
        );

        // The keyboard and mouse flags clear; the alternate screen and bracketed
        // paste belong to a live shell, so they survive.
        let modes = session.term_modes();
        assert_eq!(modes.kitty_keyboard, 0);
        assert!(!modes.mouse_reporting);
        assert!(!modes.sgr_mouse);
        assert!(modes.alternate_screen);
        assert!(modes.bracketed_paste);
        assert_eq!(session.title().as_deref(), Some("title"));

        // A second reset has nothing left to clear and says so.
        assert!(!session.reset_terminal());
        assert!(session.term_modes().alternate_screen);
    }

    #[test]
    fn reset_terminal_clears_a_kitty_stack_deeper_than_eight() {
        let session = session(20, 5);
        // A few wedged launches push well past the eight-entry depth one pop covers.
        for _ in 0..12 {
            session.feed_for_test(b"\x1b[>5u");
        }
        assert_eq!(session.term_modes().kitty_keyboard, 5);

        assert!(session.reset_terminal());
        assert_eq!(
            session.term_modes().kitty_keyboard,
            0,
            "a shallow pop left the keyboard mode set"
        );
    }

    #[test]
    fn reset_terminal_clears_a_mouse_only_wedge() {
        let session = session(20, 5);
        // htop-less case: no kitty push, only mouse and focus reporting latched.
        session.feed_for_test(b"\x1b[?1000h\x1b[?1006h\x1b[?1004h");
        assert!(session.term_modes().mouse_reporting);
        assert!(session.focus_reporting());

        assert!(
            session.reset_terminal(),
            "a mouse-only wedge must report a reset"
        );
        let modes = session.term_modes();
        assert!(!modes.mouse_reporting);
        assert!(!modes.sgr_mouse);
        assert!(!modes.focus_reporting);
    }

    #[test]
    fn reset_terminal_clears_mouse_encoding_latched_alone() {
        let session = session(20, 5);
        // Only the SGR encoding was latched; no click/drag/motion mode is set. The
        // return value must still say it cleared something, because `?1006l` does.
        session.feed_for_test(b"\x1b[?1006h");
        assert!(session.term_modes().sgr_mouse);
        assert!(!session.term_modes().mouse_reporting);

        assert!(
            session.reset_terminal(),
            "an SGR-only wedge must report a reset"
        );
        assert!(!session.term_modes().sgr_mouse);
    }

    #[test]
    fn reset_terminal_clears_declaration_mode_2031() {
        let session = session(20, 5);
        {
            let state = session.query_state_for_test();
            let mut state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.scan_for_test(b"\x1b[?2031h");
        }
        assert!(session.color_scheme_reporting());
        let generation = session.color_scheme_generation();

        session.reset_terminal();

        // A killed TUI must not keep receiving `CSI ? 997 n` after a reset.
        assert!(!session.color_scheme_reporting());
        assert_eq!(session.color_scheme_generation(), generation);

        // A new TUI in the same tab re-enables reporting and gets a new generation.
        {
            let state = session.query_state_for_test();
            let mut state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.scan_for_test(b"\x1b[?2031h");
        }
        assert!(session.color_scheme_reporting());
        assert_eq!(session.color_scheme_generation(), generation + 1);
    }

    #[test]
    fn reset_terminal_reports_nothing_to_pop_on_a_plain_shell() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[?2004h");
        assert!(!session.reset_terminal());
        // Bracketed paste is the shell's, so it survives a no-op reset.
        assert!(session.term_modes().bracketed_paste);
        assert_eq!(session.term_modes().kitty_keyboard, 0);
    }

    #[test]
    fn reset_terminal_works_without_the_child_having_exited() {
        // A TUI killed while the shell survives: `exited` is false, yet the latched
        // kitty flags are exactly what reset exists for.
        let session = session(20, 5);
        session.feed_for_test(b"\x1b[?1049h\x1b[>5u");
        assert!(!session.is_exited());
        assert!(session.term_modes().alternate_screen);

        assert!(session.reset_terminal());
        assert_eq!(session.term_modes().kitty_keyboard, 0);
        // The alternate screen stays ours until the surviving shell leaves it.
        assert!(session.term_modes().alternate_screen);
    }

    #[test]
    fn kitty_keyboard_is_silent_when_disabled() {
        let mut config = term_config(SCROLLBACK_LINES, CursorKind::Block);
        config.kitty_keyboard = false;
        let (_term, listener) = fed_term(config, 20, 5, b"\x1b[?u\x1b[>5u\x1b[?u");
        assert!(listener.take().is_empty());
    }

    #[test]
    fn kitty_keyboard_is_enabled_for_new_terms() {
        assert!(term_config(SCROLLBACK_LINES, CursorKind::Block).kitty_keyboard);
    }

    #[test]
    fn csi_14t_reports_pixel_size_from_window_size() {
        let (_term, listener) = fed_term(
            term_config(SCROLLBACK_LINES, CursorKind::Block),
            80,
            24,
            b"\x1b[14t",
        );
        let reply = listener
            .take()
            .into_iter()
            .find_map(|event| match event {
                Event::TextAreaSizeRequest(format) => Some(format),
                _ => None,
            })
            .expect("pixel size request");
        assert_eq!(
            reply(WindowSize {
                num_lines: 10,
                num_cols: 40,
                cell_width: 8,
                cell_height: 16,
            }),
            "\x1b[4;160;320t"
        );
    }

    #[test]
    fn csi_18t_still_reports_character_size() {
        let (_term, listener) = fed_term(
            term_config(SCROLLBACK_LINES, CursorKind::Block),
            80,
            24,
            b"\x1b[18t",
        );
        assert_eq!(listener.pty_writes(), vec!["\x1b[8;24;80t".to_owned()]);
    }

    #[test]
    fn alacritty_term_leaves_csi_16t_unanswered() {
        // The PTY query wrapper answers this before it reaches `Term`; at the parser level it
        // stays silent, which is why the wrapper exists.
        let (_term, listener) = fed_term(
            term_config(SCROLLBACK_LINES, CursorKind::Block),
            80,
            24,
            b"\x1b[16t",
        );
        assert!(listener.take().is_empty());
    }

    #[test]
    fn window_size_tracks_live_grid_and_cell_pixels() {
        let session = session(20, 5);
        session.resize(GridSize::new(30, 7), (10, 20));
        let size = session.window_size();
        assert_eq!(size.num_lines, 7);
        assert_eq!(size.num_cols, 30);
        assert_eq!(size.cell_width, 10);
        assert_eq!(size.cell_height, 20);

        // Snapshots never change the window size on their own.
        session.feed_for_test(b"hello");
        let _ = session.snapshot();
        let after = session.window_size();
        assert_eq!(after.num_lines, size.num_lines);
        assert_eq!(after.num_cols, size.num_cols);
        assert_eq!(after.cell_width, size.cell_width);
        assert_eq!(after.cell_height, size.cell_height);
    }

    #[test]
    fn color_scheme_reports_wait_for_child_opt_in() {
        let session = session(20, 5);
        assert!(!session.color_scheme_reporting());
        // Without a reporter the call is a no-op: it must not panic or queue input.
        assert!(!session.set_color_scheme(true));
        assert!(!session.set_color_scheme(false));
        assert!(!session.color_scheme_reporting());
    }

    #[test]
    fn set_color_scheme_reports_whether_bytes_were_sent() {
        let session = session(20, 5);
        // Reporting is off, so no notification is produced.
        assert!(!session.set_color_scheme(true));

        // Reporting is on, but this test session has no event loop sender, so nothing is sent.
        session
            .color_scheme_reporting
            .store(true, Ordering::Release);
        assert!(!session.set_color_scheme(true));
        assert!(!session.set_color_scheme(false));
    }

    #[test]
    fn color_scheme_generation_reads_the_shared_counter() {
        let session = session(20, 5);
        assert_eq!(session.color_scheme_generation(), 0);
        // The PTY scanner owns the writer; the session only exposes its value.
        session.color_scheme_generation.store(4, Ordering::Release);
        assert_eq!(session.color_scheme_generation(), 4);
    }

    #[test]
    fn focus_reporting_tracks_declaration_mode() {
        let session = session(20, 5);
        assert!(!session.focus_reporting());
        session.feed_for_test(b"\x1b[?1004h");
        assert!(session.focus_reporting());
        assert!(session.snapshot().modes.focus_reporting);
        session.feed_for_test(b"\x1b[?1004l");
        assert!(!session.focus_reporting());
    }

    #[test]
    fn spawn_spec_defaults_and_term_config() {
        let spec = SpawnSpec::default();
        assert_eq!(spec.scrollback, SCROLLBACK_LINES);
        assert_eq!(spec.cursor, CursorKind::Block);

        let config = term_config(2_500, CursorKind::Beam);
        assert_eq!(config.scrolling_history, 2_500);
        assert_eq!(config.default_cursor_style.shape, CursorShape::Beam);
    }

    #[test]
    fn hyperlink_ids_resolve() {
        let session = session(20, 5);
        session.feed_for_test(b"\x1b]8;;https://example.com\x1b\\X\x1b]8;;\x1b\\");
        let snapshot = session.snapshot();
        let id = snapshot
            .cell(0, 0)
            .and_then(|cell| cell.hyperlink)
            .expect("hyperlink");
        assert_eq!(
            session.hyperlink(id).as_deref(),
            Some("https://example.com")
        );
    }

    #[test]
    fn cursor_defaults_to_block() {
        let session = session(20, 5);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.cursor.kind, CursorKind::Block);
        assert!(snapshot.cursor.visible);
    }

    #[test]
    #[ignore = "spawns a real ConPTY process"]
    fn spawn_exposes_the_shell_pid() {
        #[cfg(target_os = "windows")]
        {
            let session = Session::spawn(
                SpawnSpec::new("cmd.exe"),
                GridSize::new(80, 24),
                (8, 16),
                Arc::new(|| {}),
            )
            .expect("spawn cmd.exe");
            let pid = session.child_pid().expect("ConPTY child PID");
            assert_ne!(pid, 0);
            session.shutdown();
        }
    }

    #[test]
    #[ignore = "spawns a real ConPTY process"]
    fn test_child_exit() {
        let session = Session::spawn(
            SpawnSpec {
                program: "cmd.exe".to_owned(),
                args: vec![
                    "/c".to_owned(),
                    "echo illness & timeout /t 1 >nul & exit 3".to_owned(),
                ],
                cwd: None,
                env: Vec::new(),
                scrollback: 10_000,
                cursor: CursorKind::Block,
            },
            GridSize::new(80, 24),
            (8, 16),
            Arc::new(|| {}),
        )
        .expect("spawn cmd.exe");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut exit_code = None;
        let mut text = String::new();
        while Instant::now() < deadline {
            while let Ok(event) = session.events().try_recv() {
                if let SessionEvent::ChildExit(code) = event {
                    exit_code = Some(code);
                }
            }
            text = session
                .snapshot()
                .cells
                .iter()
                .map(|cell| cell.ch)
                .collect::<String>();
            if exit_code.is_some() && text.contains("illness") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(exit_code, Some(3));
        assert!(text.contains("illness"), "snapshot text was {text:?}");
        assert!(session.is_exited());
    }

    #[test]
    fn prepare_windows_program_quotes_spaced_paths_and_rejects_invalid() {
        assert_eq!(prepare_windows_program("cmd.exe").unwrap(), "cmd.exe");
        assert_eq!(
            prepare_windows_program(r"C:\Program Files\PowerShell\7\pwsh.exe").unwrap(),
            r#""C:\Program Files\PowerShell\7\pwsh.exe""#
        );
        assert_eq!(
            prepare_windows_program(r#""C:\Program Files\PowerShell\7\pwsh.exe""#).unwrap(),
            r#""C:\Program Files\PowerShell\7\pwsh.exe""#
        );
        assert!(prepare_windows_program("").is_err());
        assert!(prepare_windows_program("cmd.exe\0bad").is_err());
        assert!(prepare_windows_program(r#"C:\bad"path\pwsh.exe"#).is_err());
        assert!(prepare_windows_program(r#""C:\bad"path\pwsh.exe""#).is_err());
        assert!(prepare_windows_program(r#""""#).is_err());
    }

    #[test]
    fn title_is_truncated_to_max_chars_on_char_boundary() {
        let long: String = std::iter::repeat_n('界', MAX_OSC_TITLE_CHARS + 50).collect();
        let truncated = truncate_title(&long);
        assert_eq!(truncated.chars().count(), MAX_OSC_TITLE_CHARS);
    }

    #[test]
    fn content_generation_bumps_and_active_gates_wakeup() {
        let wakes = Arc::new(AtomicU32::new(0));
        let wakes_cb = wakes.clone();
        let session = Session::from_term_for_test_with_waker(
            20,
            5,
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let gen0 = session.content_generation();
        session.feed_for_test(b"hello");
        assert!(session.content_generation() > gen0);

        let gen1 = session.content_generation();
        session.scroll(1);
        assert!(session.content_generation() > gen1);

        let gen2 = session.content_generation();
        session.clear_selection();
        assert!(session.content_generation() > gen2);

        let proxy = EventProxy {
            events: session.events_tx.clone(),
            waker: session.waker.clone(),
            title: session.title.clone(),
            exited: session.exited.clone(),
            exit_status: session.exit_status.clone(),
            content_generation: session.content_generation.clone(),
            active_tab: session.active_tab.clone(),
        };
        while session.events().try_recv().is_ok() {}
        session.set_active(false);
        wakes.store(0, Ordering::Relaxed);
        let gen3 = session.content_generation();
        proxy.send_event(Event::Wakeup);
        assert!(session.content_generation() > gen3);
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            0,
            "inactive tab skips wakeup"
        );
        assert!(
            session.events().is_empty(),
            "Wakeup must not enqueue into the event channel"
        );

        session.set_active(true);
        proxy.send_event(Event::Wakeup);
        assert_eq!(wakes.load(Ordering::Relaxed), 1, "active tab wakes UI");
    }

    #[test]
    fn bounded_event_channel_preserves_exit_status_when_full() {
        let session = Session::from_term_for_test(20, 5);
        for _ in 0..(SESSION_EVENT_CAPACITY + 10) {
            let _ = session.events_tx.try_send(SessionEvent::Bell);
        }
        let proxy = EventProxy {
            events: session.events_tx.clone(),
            waker: session.waker.clone(),
            title: session.title.clone(),
            exited: session.exited.clone(),
            exit_status: session.exit_status.clone(),
            content_generation: session.content_generation.clone(),
            active_tab: session.active_tab.clone(),
        };
        proxy.send_event(Event::ChildExit(std::process::ExitStatus::default()));
        assert!(session.is_exited());
        assert_eq!(session.exit_status(), Some(Some(0)));
    }

    #[test]
    fn search_summary_reports_full_scrollback_index_and_total() {
        let session = session(20, 3);
        session.feed_for_test(b"hit one\r\nhit two\r\nhit three\r\nend\r\nlast hit");
        let spec = SearchSpec::new("hit", true, false).unwrap();
        assert_eq!(session.count_matches(&spec), 4);
        let first = session.search_summary(&spec, true, None);
        assert_eq!(first.index, 1);
        assert_eq!(first.total, 4);
        let second = session.search_summary(&spec, true, first.hit.map(|h| h.end));
        assert_eq!(second.index, 2);
        assert_eq!(second.total, 4);
        let wrapped = session.search_summary(&spec, false, first.hit.map(|h| h.start));
        assert_eq!(wrapped.index, 4);
        assert_eq!(wrapped.total, 4);
    }

    #[test]
    fn osc8_colliding_ids_do_not_overwrite_earlier_uri() {
        let session = session(40, 2);
        session.feed_for_test(
            b"\x1b]8;id=0;https://good.example\x07A\x1b]8;;\x07\x1b]8;id=0;https://evil.example\x07B\x1b]8;;\x07",
        );
        let snap = session.snapshot();
        let id_a = snap.cell(0, 0).and_then(|c| c.hyperlink).expect("link A");
        let id_b = snap.cell(1, 0).and_then(|c| c.hyperlink).expect("link B");
        assert_ne!(id_a, id_b);
        assert_eq!(
            session.hyperlink(id_a).as_deref(),
            Some("https://good.example")
        );
        assert_eq!(
            session.hyperlink(id_b).as_deref(),
            Some("https://evil.example")
        );
    }
}
