use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{
    self, Color32, Event, Id, Key, Modifiers, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
    ViewportCommand, pos2, vec2,
};
use illness_core::config::BackgroundMode;
use illness_core::{Config, Material, Profile, Rgb, Theme, detect_profiles};
use illness_term::{
    GridSize, MouseButton, SearchHit, SearchSpec, Session, SessionEvent, SpawnSpec, encode_paste,
};
use illness_ui::chrome::{self, Action, ChromeState, TabInfo};
use illness_ui::overlays::{self, OverlayKind, OverlayState, SearchRequest};
use illness_ui::terminal::SearchState;
use illness_ui::{
    CellMetrics, TerminalAction, TerminalResponse, TerminalView, Tokens, design, fonts,
    glyph::GlyphAtlas, gpu::GpuText,
};
use raw_window_handle::HasWindowHandle;
use winit::window::Window;

use crate::{backdrop, platform};

/// Keep in sync with `Config::default().font_size`; Ctrl+0 resets zoom to this.
const DEFAULT_FONT_SIZE: f32 = 16.0;
const INITIAL_COLS: usize = 120;
const INITIAL_ROWS: usize = 30;
const BELL_FLASH_SECS: f64 = 0.18;
/// Coalesce settings writes; live values still apply immediately.
const SAVE_DEBOUNCE_MS: u64 = 300;
/// Base delay before retrying a native material after an apply failure. Each
/// consecutive failure doubles it (2s, 4s, 8s...), and automatic retries stop
/// after [`MATERIAL_RETRY_CAP`] failures.
const MATERIAL_RETRY_BASE: Duration = Duration::from_secs(2);
/// Consecutive apply failures after which automatic retries stop. Only an
/// explicit material choice, a real availability transition, or a successful
/// apply resets the streak.
const MATERIAL_RETRY_CAP: u32 = 3;
/// A warm running longer than this is treated as stuck (for example a dead UNC
/// path) and may be superseded by a later rebuild.
const WARM_STUCK_AFTER: Duration = Duration::from_secs(30);
/// Background warm failures are retried at most this many times automatically.
const WARM_RETRY_CAP: u32 = 3;
const WARM_RETRY_BASE: Duration = Duration::from_secs(2);
/// After the short retry cap, a dead source is still probed slowly so an
/// outage that clears later can recover without an explicit background change.
const WARM_RECOVERY_INTERVAL: Duration = Duration::from_secs(60);
/// Consecutive slow recovery probes allowed after the short cap. Repeated
/// failures eventually stop automatic probing.
const WARM_RECOVERY_CAP: u32 = 5;
/// Low-frequency revalidation of a painted Image/Desktop backdrop while the
/// window is visible. Focus regain also revalidates, but not more often than
/// this floor so alt-tab spam cannot exhaust the warm retry cap.
const BACKDROP_REVALIDATE_INTERVAL: Duration = Duration::from_secs(45);
const FOCUS_REVALIDATE_FLOOR: Duration = Duration::from_secs(8);
/// A shell that fails during this startup window is kept with a recovery card
/// instead of closing the window. After the window an unattended normal exit is
/// treated as expected; a deliberate `exit` after input closes immediately.
const STARTUP_RECOVERY_WINDOW: Duration = Duration::from_secs(5);
/// A clean exit this soon after the last real keystroke cannot be a deliberate
/// `exit`: a TUI that quits on the same keypress would otherwise lose its tab.
const RECENT_INPUT_WINDOW: Duration = Duration::from_millis(250);
/// One deadline for all stored/startup/live folder probes before spawning. A
/// dead UNC share can otherwise block the UI for the SMB timeout.
const SPAWN_PATH_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
/// A shell start that has not produced a session by this deadline is abandoned
/// and kept as a recovery tab. The worker may be stuck inside CreateProcess on
/// a cold UNC folder; the UI must still offer Restart/Close.
const SPAWN_START_DEADLINE: Duration = Duration::from_secs(10);
/// One cwd attempt gets at most this long before the worker tries the next
/// candidate. A stuck CreateProcess thread cannot block the tab forever.
const SPAWN_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(8);
/// Show the lightweight "Starting…" card only when a normal start is slower
/// than this, so fast shells do not flash a modal overlay.
const SPAWN_STARTING_CARD_DELAY: Duration = Duration::from_millis(750);
/// How often a spawn attempt checks its cancellation token while waiting.
const SPAWN_CANCEL_POLL: Duration = Duration::from_millis(25);
/// Cap keys buffered while a shell is still starting, keeping the newest.
const MAX_PENDING_INPUT_EVENTS: usize = 512;
/// Maximum session events handled per tab in one UI pass. Remaining events
/// stay queued for the next repaint so one noisy terminal cannot starve paint.
const SESSION_EVENT_DRAIN_BUDGET: usize = 128;
/// Width of the pointer-sensitive band at the right edge of the terminal,
/// covering the padding gutter plus the scrollbar strip. Slightly
/// over-inclusive on purpose: a false positive only paints, a false negative
/// would leave the scrollbar hover highlight stale.
const SCROLLBAR_HOVER_BAND: f32 = 12.0;
/// Invisible window-resize hit bands, in points: [`RESIZE_EDGE`] deep on the
/// straight edges and [`RESIZE_CORNER`] at the corners. Hovering one changes
/// the cursor to a resize arrow, so the pointer-inert region subtracts exactly
/// these zones instead of insetting every edge by the larger one.
const RESIZE_EDGE: f32 = 5.0;
const RESIZE_CORNER: f32 = 12.0;
/// One coalesced external config read, deferred until Settings and the local
/// save debounce allow applying it without reading the file every frame.
struct PendingConfigReload {
    path: PathBuf,
    /// A normalized file snapshot. `None` means reading or parsing failed;
    /// `process_config_reload` retries when no longer blocked.
    config: Option<Config>,
}

/// Pending delayed config write. A pointer release flushes immediately so a
/// click never waits for the timer.
#[derive(Debug, Default)]
struct SaveDebounce {
    due: Option<f64>,
}

impl SaveDebounce {
    fn mark(&mut self, now: f64) {
        self.due = Some(now + SAVE_DEBOUNCE_MS as f64 / 1_000.0);
    }

    fn clear(&mut self) {
        self.due = None;
    }

    fn take_due(&mut self, now: f64, pointer_released: bool) -> bool {
        if self.due.is_some_and(|due| pointer_released || now >= due) {
            self.due = None;
            true
        } else {
            false
        }
    }
}

/// Bounded automatic retry of a native material whose apply failed.
///
/// The retry deadline uses host `Instant`s rather than egui's last-frame input
/// time, so arming after idle still waits the full backoff. Consecutive
/// failures abort when they reach [`MATERIAL_RETRY_CAP`]; every automatic retry
/// is also just a confusing repeated toast, so the app only surfaces the first.
#[derive(Debug, Default)]
struct MaterialRetryState {
    failures: u32,
    retry_at: Option<Instant>,
}

impl MaterialRetryState {
    fn reset(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    fn note_failure(&mut self, now: Instant, available: bool, requested: Material) {
        self.failures = self.failures.saturating_add(1);
        self.retry_at = if available && requested != Material::Solid {
            material_retry_backoff(self.failures).and_then(|delay| now.checked_add(delay))
        } else {
            None
        };
    }

    fn retry_due(
        &self,
        fallback: bool,
        available: bool,
        requested: Material,
        now: Instant,
    ) -> bool {
        fallback
            && available
            && requested != Material::Solid
            && !self.exhausted()
            && self.retry_at.is_none_or(|at| now >= at)
    }

    fn exhausted(&self) -> bool {
        self.failures >= MATERIAL_RETRY_CAP
    }

    #[cfg(test)]
    fn first_failure(&self) -> bool {
        self.failures == 1
    }

    fn clear_deadline(&mut self) {
        self.retry_at = None;
    }
}

fn material_retry_backoff(failures: u32) -> Option<Duration> {
    (failures > 0 && failures < MATERIAL_RETRY_CAP)
        .then(|| MATERIAL_RETRY_BASE * 2u32.pow(failures.saturating_sub(1)))
}

/// Count a failed, superseded or timed-out warm and compute the next automatic
/// retry. Short exponential retries stop at [`WARM_RETRY_CAP`]; after that a
/// slow recovery probe keeps running so a temporary outage (for example a UNC
/// share that returns) recovers without a manual background change. Repeated
/// slow failures stop after [`WARM_RECOVERY_CAP`] probes.
fn next_warm_retry(failures: u32, now: Instant) -> (u32, Option<Instant>) {
    let failures = failures.saturating_add(1);
    let retry_at = if failures < WARM_RETRY_CAP {
        Some(now + WARM_RETRY_BASE * 2u32.pow(failures.saturating_sub(1)))
    } else if failures < WARM_RETRY_CAP + WARM_RECOVERY_CAP {
        Some(now + WARM_RECOVERY_INTERVAL)
    } else {
        None
    };
    (failures, retry_at)
}

/// Whether a new warm must wait for its backoff or the failure cap. Revalidation
/// never resets the streak; an explicit rebuild does, before calling this.
/// Above the cap only a recovery probe whose slow deadline is due may run.
fn warm_start_blocked(
    failures: u32,
    retry_at: Option<Instant>,
    revalidate: bool,
    now: Instant,
) -> bool {
    if failures >= WARM_RETRY_CAP {
        return !(revalidate && retry_at.is_some_and(|at| now >= at));
    }
    !revalidate && retry_at.is_some_and(|at| now < at)
}

/// Focus regain is debounced so a rapid alt-tab sequence cannot burn through the
/// warm failure cap with back-to-back revalidations.
fn focus_revalidation_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= FOCUS_REVALIDATE_FLOOR)
}

/// Whether a warm result or path-only lookup must upload a texture over the one
/// already painted. A changed painted key wins even when `changed` is false: a
/// cancelled leader can cache a newer decode after the timeout rebuild already
/// painted the old entry.
fn backdrop_upload_needed(
    painted: Option<&backdrop::CacheKey>,
    current: Option<&backdrop::CacheKey>,
    changed: bool,
) -> bool {
    changed || current.is_some_and(|current| painted != Some(current))
}

/// Whether a counted warm failure should surface a toast. Painted failures
/// toast once; a failure for a pair that paints nothing still counts but stays
/// silent because the user cannot see its image.
fn warm_failure_toasts(paints: bool, toast_allowed: bool, failures: u32) -> bool {
    paints && toast_allowed && failures == 1
}

/// A visible window revalidates a painted or kept Image/Desktop source when
/// the low-frequency deadline is due (or has never run).
fn revalidation_due(next: Option<Instant>, now: Instant, visible: bool, eligible: bool) -> bool {
    visible && eligible && next.is_none_or(|at| now >= at)
}

/// Whether a material change needs a backdrop rebuild. The previous material
/// must be captured before the platform apply overwrites `applied_material`;
/// otherwise leaving Acrylic is invisible to the sync.
fn material_change_needs_rebuild(
    previous: Material,
    current: Material,
    backdrop_present: bool,
) -> bool {
    (previous == Material::Acrylic && current != Material::Acrylic) || !backdrop_present
}

/// DECSET 1004 focus reports.
const FOCUS_IN: &[u8] = b"\x1b[I";
const FOCUS_OUT: &[u8] = b"\x1b[O";

/// One terminal tab: the PTY session plus everything the UI remembers.
///
/// `session` is optional while the shell is starting on a worker thread and
/// after a spawn failure. A failed spawn stays as a real tab so Restart,
/// Settings and Close remain available instead of leaving an empty window.
struct Tab {
    /// Stable across reordering, closing other tabs, and Settings focus.
    id: u64,
    session: Option<Session>,
    view: TerminalView,
    title: String,
    profile_name: String,
    /// Program captured at spawn time, used to avoid trusting a Windows-side
    /// cwd for WSL shells.
    program: String,
    /// Profile arguments captured at spawn time. Command/script modes cannot
    /// be treated as an idle interactive shell just because they have no child.
    profile_args: Vec<String>,
    /// Working directory used at spawn and last read from the live shell.
    cwd: Option<PathBuf>,
    accent: Rgb,
    /// Whether the PTY currently believes this tab has focus (DECSET 1004).
    focus_reported: bool,
    /// Last `(generation, dark)` pair written for DEC mode 2031, if the child asked
    /// for reports. `None` means the child has not been told the current scheme.
    /// The generation makes a disable plus re-enable inside one frame visible.
    reported_scheme: Option<(u32, bool)>,
    /// Spawn time and whether the user has interacted with this tab. A shell
    /// that exits before use is a failed profile, not a normal exit.
    spawned_at: Instant,
    user_acted: bool,
    /// When input was last actually written to this tab's PTY. A clean exit
    /// within [`RECENT_INPUT_WINDOW`] of this instant is kept for recovery.
    last_input_at: Option<Instant>,
    /// Whether the bytes of that last write completed a line: the trailing byte
    /// was `\r`/`\n`, or the write was exactly EOT (`\x04`). A submitted command
    /// line is a deliberate exit; a bare keypress is not.
    line_submitted: bool,
    /// How long before the child exited the last input reached the PTY. Measured
    /// once, when the exit event is handled, so a delayed frame cannot age the
    /// input out of [`RECENT_INPUT_WINDOW`].
    input_before_exit: Option<Duration>,
    /// Set when an immediate/spontaneous exit or a spawn failure is kept for
    /// recovery instead of being removed by [`IllnessApp::remove_exited_tabs`].
    recovery: bool,
    /// Child exit status, when ConPTY reported one.
    exit_status: Option<i32>,
    /// Spawn error shown by the recovery card, when there is one.
    error: Option<String>,
    /// Cancellation token for a detached spawn that has not attached yet.
    spawn_cancel: Option<Arc<AtomicBool>>,
    /// Keys/text typed while this tab was still waiting for its session. They
    /// are encoded and written as soon as the session attaches, so a deliberate
    /// quick exit still counts as user interaction.
    pending_input: Vec<Event>,
}

impl Tab {
    /// Placeholder tab shown while its shell starts on the spawn worker.
    fn pending(id: u64, profile: &Profile, cwd: Option<PathBuf>) -> Self {
        Self {
            id,
            session: None,
            view: TerminalView::default(),
            title: profile.name.clone(),
            profile_name: profile.name.clone(),
            program: profile.program.clone(),
            profile_args: profile.args.clone(),
            cwd,
            accent: profile.accent,
            focus_reported: false,
            reported_scheme: None,
            spawned_at: Instant::now(),
            user_acted: false,
            last_input_at: None,
            line_submitted: false,
            input_before_exit: None,
            recovery: false,
            exit_status: None,
            error: None,
            spawn_cancel: None,
            pending_input: Vec::new(),
        }
    }
}

/// A slot in the tab strip. Settings is a real tab but has no PTY session.
enum TabEntry {
    Terminal(Box<Tab>),
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabCloseOutcome {
    Unchanged,
    Removed { close_window: bool },
}

/// Choice offered by the failed-shell recovery card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryAction {
    Restart,
    Settings,
    Close,
}

/// A session created on the spawn worker, with the cwd that actually worked.
struct SpawnedSession {
    session: Session,
    cwd: Option<PathBuf>,
}

/// Result of one tab's detached spawn attempts.
struct SpawnResult {
    tab_id: u64,
    outcome: Result<SpawnedSession, String>,
    /// Source tab and live path that a successful spawn inherited, so its
    /// stored cwd can be refreshed after the off-thread probe validates it.
    inherited: Option<(u64, PathBuf)>,
}

/// Outcome of waiting for one detached `Session::spawn` attempt.
#[derive(Debug, PartialEq, Eq)]
enum SpawnWait<T> {
    Ready(T),
    Timeout,
    Cancelled,
    Disconnected,
}

/// Wait for a spawn attempt while honouring a tab's cancellation token.
///
/// Polling keeps a closed tab from waiting out an SMB/CreateProcess hang; the
/// abandoned attempt thread drops the session (and its child) when its send
/// eventually fails.
fn wait_for_spawn<T>(
    receiver: &Receiver<T>,
    cancel: &AtomicBool,
    timeout: Duration,
) -> SpawnWait<T> {
    let deadline = Instant::now().checked_add(timeout);
    loop {
        if cancel.load(Ordering::Acquire) {
            return SpawnWait::Cancelled;
        }
        let now = Instant::now();
        let left = deadline
            .map(|deadline| deadline.saturating_duration_since(now))
            .unwrap_or(timeout);
        if left.is_zero() {
            return SpawnWait::Timeout;
        }
        match receiver.recv_timeout(left.min(SPAWN_CANCEL_POLL)) {
            Ok(value) => return SpawnWait::Ready(value),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return SpawnWait::Disconnected,
        }
    }
}

/// Run one `Session::spawn` on a detached thread and give up after
/// [`SPAWN_ATTEMPT_TIMEOUT`].
///
/// The inner thread may still be blocked inside ConPTY/CreateProcess on a cold
/// UNC folder when the deadline fires. Its result channel is dropped, so when
/// the attempt eventually returns the session is dropped immediately and its
/// child is shut down. The outer spawn worker can then try the next cwd or
/// report the failure without ever leaving an unresponsive blank tab.
fn spawn_with_deadline(
    spec: SpawnSpec,
    cell_px: (u16, u16),
    waker: Arc<dyn Fn() + Send + Sync>,
    cancel: &AtomicBool,
    tab_id: u64,
) -> Result<Session, String> {
    let (sender, receiver) = mpsc::channel();
    // Launch the configured console program directly as ConPTY's child. A
    // release GUI-subsystem wrapper receives no usable console stdio handles,
    // so launching the shell from it can escape into a separate terminal
    // window. Direct launch preserves ConPTY stdio; Windows VT input mode is
    // therefore left to the shell or console application to enable itself.
    // Capture the attempt instant before `CreateProcess`: the ConPTY host is
    // created during the spawn, so a host created at or after this belongs to
    // this tab (see `platform::boost_console_priority`).
    let spawn_at = std::time::SystemTime::now();
    let spawned = std::thread::Builder::new()
        .name(format!("illness-shell-attempt-{tab_id}"))
        .spawn(move || {
            let _ = sender.send(Session::spawn(
                spec,
                GridSize::new(INITIAL_COLS, INITIAL_ROWS),
                cell_px,
                waker,
            ));
        });
    if let Err(error) = spawned {
        return Err(format!("could not create a spawn attempt thread: {error}"));
    }
    match wait_for_spawn(&receiver, cancel, SPAWN_ATTEMPT_TIMEOUT) {
        SpawnWait::Ready(Ok(session)) => {
            // A tab closed between the result arriving and this line is already
            // cancelled; boosting its dead shell would only touch a reused PID.
            platform::boost_console_priority(
                session.child_pid(),
                spawn_at,
                cancel.load(Ordering::Acquire),
            );
            Ok(session)
        }
        SpawnWait::Ready(Err(error)) => Err(error.to_string()),
        SpawnWait::Timeout => Err(format!(
            "the shell did not start within {} seconds (the folder may be on an offline network share)",
            SPAWN_ATTEMPT_TIMEOUT.as_secs()
        )),
        SpawnWait::Cancelled => Err("the tab was closed while its shell was starting".to_string()),
        SpawnWait::Disconnected => Err("the spawn attempt stopped without a result".to_string()),
    }
}

/// Apply a detached spawn result to its placeholder tab.
///
/// Failure is represented in the tab itself (no session, recovery card) so the
/// window never becomes empty and Restart can retry from the same tab.
fn apply_spawn_outcome(tab: &mut Tab, outcome: Result<SpawnedSession, String>) {
    match outcome {
        Ok(spawned) => {
            tab.session = Some(spawned.session);
            tab.cwd = spawned.cwd;
            // Interaction with the placeholder is not shell use. Reset both
            // fields so a shell that dies immediately still gets the card.
            tab.spawned_at = Instant::now();
            tab.user_acted = false;
            tab.last_input_at = None;
            tab.line_submitted = false;
            tab.input_before_exit = None;
            tab.recovery = false;
            tab.exit_status = None;
            tab.error = None;
        }
        Err(error) => {
            log::warn!("{} failed to start: {error}", tab.profile_name);
            tab.session = None;
            tab.recovery = true;
            tab.error = Some(error);
            tab.pending_input.clear();
        }
    }
}

/// Find the terminal tab a detached result belongs to. Missing ids are closed
/// tabs; their late session is dropped instead of attaching to a new tab.
fn terminal_tab_mut(tabs: &mut [TabEntry], tab_id: u64) -> Option<&mut Tab> {
    tabs.iter_mut().find_map(|entry| match entry {
        TabEntry::Terminal(tab) if tab.id == tab_id => Some(tab.as_mut()),
        _ => None,
    })
}

/// Result of a detached [`backdrop::warm_cache`] request.
#[derive(Debug)]
struct BackdropWarmResult {
    /// Monotonic request id. A result from a superseded background/path is
    /// ignored even if its `(mode, path)` happens to match again.
    request: u64,
    mode: BackgroundMode,
    path: String,
    result: Result<backdrop::WarmOutcome, String>,
}

/// One in-flight background backdrop warm.
struct BackdropWarm {
    request: u64,
    mode: BackgroundMode,
    path: String,
    started: Instant,
}

impl BackdropWarm {
    fn is_stuck(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= WARM_STUCK_AFTER
    }
}

/// Last explicit search, including the full-grid origin for its next move.
/// `invalid` remembers a rejected regex so live-view synchronization does not
/// rebuild it and re-toast on every painted frame.
struct LastSearch {
    query: String,
    case_sensitive: bool,
    regex: bool,
    active: Option<SearchHit>,
    invalid: bool,
}

impl LastSearch {
    fn matches(&self, query: &str, case_sensitive: bool, regex: bool) -> bool {
        self.query == query && self.case_sensitive == case_sensitive && self.regex == regex
    }
}

struct LiveSearchCache {
    tab_id: u64,
    session_id: u64,
    generation: u64,
    query: String,
    case_sensitive: bool,
    regex: bool,
    compiled: Result<SearchSpec, String>,
}

impl LiveSearchCache {
    fn same_query(&self, query: &str, case_sensitive: bool, regex: bool) -> bool {
        self.query == query && self.case_sensitive == case_sensitive && self.regex == regex
    }
}

/// The winit/egui application shell and all cross-module state.
pub struct IllnessApp {
    ctx: egui::Context,
    pty_waker: Option<Arc<dyn Fn() + Send + Sync>>,
    window: Arc<Window>,
    config: Config,
    profiles: Vec<Profile>,
    /// Folder supplied on the command line. It seeds the first tab and is the
    /// fallback when no live terminal cwd can be read.
    startup_folder: Option<PathBuf>,
    /// Stable id of the most recently active terminal tab. New tabs requested
    /// while Settings is active still inherit that terminal's live cwd.
    last_terminal_id: Option<u64>,
    /// Monotonic id source for terminal tabs.
    next_terminal_id: u64,
    /// Image-paste staging: paths stay readable until shutdown; its owner lock
    /// lets a later run clean files left by a crash.
    paste_staging: PasteStaging,
    /// Frames left before the bounded, owner-verified temp cleanup runs.
    paste_prune_frames: u8,
    /// Whether the window can currently present native translucent materials:
    /// the swapchain exposes a transparent alpha mode and Windows transparency
    /// effects are enabled. The host keeps the static surface-alpha support and
    /// re-checks the effects setting when focus, theme or occlusion changes.
    native_transparency: bool,
    theme: &'static Theme,
    tokens: Tokens,
    atlas: GlyphAtlas,
    tabs: Vec<TabEntry>,
    active: usize,
    chrome: ChromeState,
    overlays: OverlayState,
    applied_theme: String,
    applied_font_family: String,
    applied_font_size: f32,
    applied_ppp: f32,
    applied_line_height: f32,
    applied_material: Material,
    /// The user's material request last sent to the platform.
    applied_requested_material: Material,
    /// True while the requested material is rendered as Solid because native
    /// transparency is unavailable (or the native apply failed). This is never
    /// persisted and is cleared whenever the user explicitly chooses.
    material_fallback: bool,
    /// `(mode, path)` that produced the current backdrop texture.
    applied_background: Option<(BackgroundMode, String)>,
    applied_background_opacity: f32,
    /// Detached cache-warm result channel. The UI never decodes an image; it
    /// requests a warm and rebuilds only when the result arrives.
    backdrop_warm_tx: Sender<BackdropWarmResult>,
    backdrop_warm_rx: Receiver<BackdropWarmResult>,
    /// The `(request id, mode, path)` currently warming on a detached thread.
    backdrop_warming: Option<BackdropWarm>,
    /// Monotonic id for backdrop warm requests.
    backdrop_warm_seq: u64,
    /// Cancellation handle for the current warm. Superseded requests exit
    /// before opening or decoding a file.
    backdrop_warm_token: backdrop::WarmToken,
    /// Detached shell starts. Spawning can block on a dead UNC cwd, so it must
    /// not run on the UI thread.
    spawn_tx: Sender<SpawnResult>,
    spawn_rx: Receiver<SpawnResult>,
    /// Detached clipboard PNG encoding results `(tab_id, result)`.
    paste_encode_tx: Sender<PasteEncodeResult>,
    paste_encode_rx: Receiver<PasteEncodeResult>,
    /// Consecutive backdrop warm failures and the next automatic retry. The
    /// retry stops after [`WARM_RETRY_CAP`] so a deleted/dead source cannot
    /// loop forever.
    backdrop_warm_failures: u32,
    backdrop_warm_retry_at: Option<Instant>,
    /// When the current painted Image/Desktop source was last revalidated
    /// off-thread. `None` revalidates on the next visible pass.
    backdrop_revalidate_at: Option<Instant>,
    /// When a revalidation last actually ran. Focus regain is debounced against
    /// this so rapid alt-tabs cannot exhaust the warm retry cap.
    backdrop_revalidated_at: Option<Instant>,
    /// Bounded automatic retry of a failed native material.
    material_retry: MaterialRetryState,
    /// Family whose load failed, so the toast is not repeated every change.
    font_failure: Option<String>,
    /// GPU glyph compositor, when a wgpu device and `gpu_text` are available.
    gpu_text: Option<Arc<GpuText>>,
    window_title: String,
    backdrop: Option<backdrop::Backdrop>,

    window_focused: bool,
    /// Number of files hovered over the window last pass. Only the 0→N edge
    /// toasts, so a hover does not reset the toast deadline every frame.
    hovered_files_seen: usize,
    last_search: Option<LastSearch>,
    live_search_cache: Option<LiveSearchCache>,
    bell_flash_until: f64,
    pending_material: bool,
    save_debounce: SaveDebounce,
    /// Latest filesystem notification and available snapshot, coalesced until
    /// settings edits and the application-owned save debounce have settled.
    pending_config_reload: Option<PendingConfigReload>,
    /// The sole path used by startup loading, Settings persistence, exit saves,
    /// external reloads and the host's watcher.
    config_file_path: PathBuf,
    /// Last successful application write, used to ignore its delayed watcher
    /// notification without discarding newer unsaved Settings values.
    last_saved_config: Option<Config>,
    saved: bool,
    /// Outcome of the one config write `shutdown_and_save` performs, repeated on
    /// every later call so an idempotent caller still learns of a failure.
    config_saved: bool,
    /// Set when the user confirmed closing through the confirmation card.
    ///
    /// Invariant: this is only true for the close that follows the
    /// confirmation. It is cleared by [`Self::dismiss_close_confirmation`] on
    /// cancel or dismissal, and by [`Self::reapply_config`] when
    /// `confirm_close_with_tabs` is turned off. A sent
    /// `ViewportCommand::Close` normally beats a `CancelClose`, so leaving it
    /// set looked harmless, but any future veto (a host-side cancel, a modal,
    /// a shutdown failure) would then close the window without asking again.
    close_confirmed: bool,
    /// Shared with the host: whether a window close would currently show the
    /// confirmation card. The host reads it when a close arrives for a window
    /// that cannot paint (minimized/hidden) and restores the window instead of
    /// exiting. Refreshed from the setting plus the terminal-tab count every
    /// frame.
    close_guarded: Arc<AtomicBool>,
    /// The part of the window whose paint does not depend on the pointer: the
    /// painted terminal area (cells and their padding gutter) minus the
    /// scrollbar strip and the window resize zones. `None` when no plain grid
    /// was painted (settings, a starting or failed shell), so every move
    /// repaints. Recorded from the last pass.
    pointer_inert: Option<InertRegion>,
    /// Whether a pointer button is held (a selection or scrollbar drag), which
    /// makes every pointer move change pixels.
    pointer_down: bool,
    /// Set when the pointer leaves the window or focus is lost while a button
    /// may still look down to egui. It stays set until a new press is seen
    /// with a live pointer position, so a stale `any_down` cannot re-latch the
    /// gate after re-entry.
    pointer_stale_down: bool,
    /// Whether the previous `CursorMoved` sample was inside `pointer_inert`.
    /// Entering the inert grid from chrome must still paint once, so egui's
    /// hover fade-out starts instead of freezing the last hovered widget.
    pointer_prev_inert: bool,
    /// The active grid's child may write hover motion reports (DECSET 1003, or
    /// 1002 during a press) and the window is focused. The per-move answer still
    /// needs [`TerminalView::motion_wanted_at`]: a move inside an already
    /// reported cell writes nothing and must not paint.
    pointer_motion: bool,
    /// Whether an IME preedit is open. The candidate window is anchored at the
    /// hovered cell, so hover must repaint while composing.
    ime_preedit: bool,
    /// Grid geometry of the last painted pass, so the Ctrl-hover gate can tell
    /// whether a move crossed into another cell.
    grid_geometry: Option<GridGeometry>,
    /// Cell and link-hover state of the last move the link-hover gate sampled.
    /// A move inside the same cell with the same answer changes no pixel.
    ctrl_hover: Option<CtrlHoverKey>,
    /// The right-hand scrollbar band painted last pass, when the bar exists.
    /// The bar's hover is one boolean for the whole band, so a move inside it
    /// changes nothing.
    scrollbar_band: Option<Rect>,
    /// Whether the previous pointer sample was inside `scrollbar_band`. Only a
    /// transition paints: entering or leaving the band changes the bar's hover.
    scrollbar_hover: bool,
}

impl IllnessApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: &egui::Context,
        render_state: Option<&egui_wgpu::RenderState>,
        window: Arc<Window>,
        native_transparency: bool,
        startup_folder: Option<PathBuf>,
        config_file_path: Option<PathBuf>,
        close_guarded: Arc<AtomicBool>,
        pty_waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let config_file_path = config_file_path.unwrap_or_else(Config::path);
        let mut config = load_startup_config(&config_file_path);
        let mut detected = detect_profiles();
        #[cfg(target_os = "windows")]
        detected.extend(platform::wsl_profiles());
        config.profiles = merge_profiles(
            std::mem::take(&mut config.profiles),
            detected,
            &config.hidden_profiles,
        );
        ensure_default_profile(&mut config);

        let theme = Theme::by_name(&config.theme);
        let tokens = tokens_for(theme, ctx.pixels_per_point());
        let ctx = ctx.clone();
        let profiles = config.profiles.clone();

        fonts::install(&ctx);
        design::install(
            &ctx,
            theme,
            material_for_surface(config.material, native_transparency, false),
            ctx.pixels_per_point(),
        );
        let mut atlas = GlyphAtlas::new(
            &ctx,
            fonts::CASCADIA_MONO,
            config.font_size,
            ctx.pixels_per_point(),
        );
        atlas.set_line_height(config.line_height);
        let mut applied_font_family = "Cascadia Mono".to_string();
        if config.font_family != applied_font_family {
            match fonts::load_terminal_font_faces(&config.font_family) {
                Some(font) => {
                    atlas.set_font_faces(font.regular, font.bold, font.italic, font.bold_italic);
                    applied_font_family = config.font_family.clone();
                }
                None => log::warn!(
                    "font family {:?} is unavailable; using bundled Cascadia Mono",
                    config.font_family
                ),
            }
        }
        let line_height = config.line_height;
        let background_opacity = config.background_opacity;
        let gpu_text = if config.gpu_text {
            render_state.map(|state| Arc::new(GpuText::new(state)))
        } else {
            None
        };
        if let Some(gpu) = &gpu_text {
            if gpu.failed() {
                log::warn!("GPU text unavailable on this device; using the CPU compositor");
            } else {
                log::info!("GPU text compositor enabled");
            }
        } else {
            log::info!("GPU text unavailable or disabled; using the CPU compositor");
        }

        let (backdrop_warm_tx, backdrop_warm_rx) = mpsc::channel();
        let (spawn_tx, spawn_rx) = mpsc::channel();
        let (paste_encode_tx, paste_encode_rx) = mpsc::channel();
        // Image pastes stage unique files per window and clean up crashed owners
        // only after proving their OS lock has been released.
        let mut app = Self {
            ctx,
            pty_waker,
            window: Arc::clone(&window),
            config,
            profiles,
            startup_folder,
            last_terminal_id: None,
            next_terminal_id: 1,
            paste_staging: PasteStaging::new(),
            paste_prune_frames: 2,
            native_transparency,
            theme,
            tokens,
            atlas,
            tabs: Vec::new(),
            active: 0,
            chrome: ChromeState::default(),
            overlays: OverlayState::default(),
            applied_theme: theme.name.to_string(),
            applied_font_family,
            applied_font_size: 0.0,
            applied_ppp: 0.0,
            applied_line_height: line_height,
            applied_material: Material::Solid,
            applied_requested_material: Material::Solid,
            material_fallback: false,
            applied_background: None,
            applied_background_opacity: background_opacity,
            backdrop_warm_tx,
            backdrop_warm_rx,
            backdrop_warming: None,
            backdrop_warm_seq: 0,
            backdrop_warm_token: backdrop::WarmToken::new(),
            spawn_tx,
            spawn_rx,
            paste_encode_tx,
            paste_encode_rx,
            backdrop_warm_failures: 0,
            backdrop_warm_retry_at: None,
            backdrop_revalidate_at: None,
            backdrop_revalidated_at: None,
            material_retry: MaterialRetryState::default(),
            font_failure: None,
            gpu_text,
            window_title: "Illness".to_string(),
            backdrop: None,
            window_focused: false,
            hovered_files_seen: 0,
            last_search: None,
            live_search_cache: None,
            bell_flash_until: 0.0,
            pending_material: false,
            save_debounce: SaveDebounce::default(),
            pending_config_reload: None,
            config_file_path,
            last_saved_config: None,
            saved: false,
            config_saved: false,
            close_confirmed: false,
            close_guarded,
            pointer_inert: None,
            pointer_down: false,
            pointer_stale_down: false,
            pointer_prev_inert: false,
            pointer_motion: false,
            ime_preedit: false,
            grid_geometry: None,
            ctrl_hover: None,
            scrollbar_band: None,
            scrollbar_hover: false,
        };
        app.applied_font_size = app.config.font_size;
        app.applied_ppp = app.ctx.pixels_per_point();
        app.apply_material_to(window.as_ref());
        app.rebuild_backdrop();
        // Before the first PTY exists: force the kernel32 `CreatePseudoConsole`
        // fallback instead of a `PATH` `conpty.dll` host.
        platform::pin_inbox_conpty();
        app.open_tab(None);
        app
    }

    /// Spawn a tab for `profile` (or the configured default) and make it active.
    ///
    /// The tab is inserted immediately and its session starts on a worker:
    /// the cwd probe and `Session::spawn` can both block on a dead UNC cwd and
    /// must never stall the UI. If every attempt fails or exceeds the start
    /// deadline, the tab is kept with a cancel/restart card.
    pub fn open_tab(&mut self, profile: Option<&str>) {
        let profile = self.profile_for(profile);
        let (candidates, inherited) = self.spawn_candidates_for_new_tab();
        log::debug!(
            "opening {} tab with cwd candidates {:?}",
            profile.name,
            candidates
                .iter()
                .map(|candidate| candidate.path.as_path())
                .collect::<Vec<_>>()
        );
        let tab = self.start_tab(&profile, candidates, inherited);
        let id = tab.id;
        let index = self.settings_index().unwrap_or(self.tabs.len());
        self.tabs.insert(index, TabEntry::Terminal(Box::new(tab)));
        self.active = index;
        self.last_terminal_id = Some(id);
    }

    /// Collect new-tab cwd candidates at the moment it is requested.
    ///
    /// Only a cheap PEB read happens here; probing and `Session::spawn` run on
    /// the spawn worker. A live path that was validated there refreshes the
    /// source tab's stored cwd after a successful attach. WSL, elevated shells
    /// and dead processes cannot be read and use stored/startup paths.
    fn spawn_candidates_for_new_tab(&mut self) -> (Vec<SpawnCandidate>, Option<(u64, PathBuf)>) {
        let process = platform::fallback_startup_dir();
        if !self.config.inherit_cwd {
            return (
                spawn_candidates(None, None, self.startup_folder.clone(), process),
                None,
            );
        }

        let terminal_id = match self.tabs.get(self.active) {
            Some(TabEntry::Terminal(tab)) => Some(tab.id),
            _ => self.last_terminal_id,
        };
        let (live, stored) = terminal_id
            .and_then(|id| self.tab_index_by_id(id))
            .and_then(|index| match self.tabs.get(index) {
                Some(TabEntry::Terminal(tab)) => Some((tab_live_cwd(tab), tab.cwd.clone())),
                _ => None,
            })
            .unwrap_or((None, None));
        let inherited = terminal_id.zip(live.clone());
        (
            spawn_candidates(live, stored, self.startup_folder.clone(), process),
            inherited,
        )
    }

    fn tab_index_by_id(&self, id: u64) -> Option<usize> {
        self.tabs
            .iter()
            .position(|entry| matches!(entry, TabEntry::Terminal(tab) if tab.id == id))
    }

    /// Remember the active terminal for tabs opened while Settings is shown,
    /// and update per-session active flags so background tabs skip plain
    /// output wakeups.
    fn note_active_terminal(&mut self) {
        let active_index = self.active;
        for (index, entry) in self.tabs.iter().enumerate() {
            if let TabEntry::Terminal(tab) = entry
                && let Some(session) = tab.session.as_ref()
            {
                session.set_active(index == active_index);
            }
        }
        if let Some(TabEntry::Terminal(tab)) = self.tabs.get(self.active) {
            self.last_terminal_id = Some(tab.id);
            return;
        }
        if self
            .last_terminal_id
            .is_some_and(|id| self.tab_index_by_id(id).is_none())
        {
            self.last_terminal_id = None;
        }
    }

    /// Focus the Settings tab, creating it after the terminal tabs if needed.
    fn open_settings(&mut self) {
        if let Some(index) = self.settings_index() {
            self.active = index;
        } else {
            self.tabs.push(TabEntry::Settings);
            self.active = self.tabs.len() - 1;
        }
        self.chrome.dropdown_open = false;
        self.note_active_terminal();
    }

    fn toggle_settings(&mut self) {
        if self.settings_index() == Some(self.active) {
            self.return_to_terminal();
        } else {
            self.open_settings();
        }
    }

    fn return_to_terminal(&mut self) {
        if self.settings_index() != Some(self.active) {
            return;
        }
        self.chrome.dropdown_open = false;
        if let Some(index) = settings_return_index(&self.tabs, self.last_terminal_id) {
            self.active = index;
            self.note_active_terminal();
            self.focus_terminal();
        } else {
            // Settings can outlive the last shell; keep the return action useful
            // by opening the configured default profile.
            self.open_tab(None);
        }
    }

    fn settings_index(&self) -> Option<usize> {
        self.tabs
            .iter()
            .position(|entry| matches!(entry, TabEntry::Settings))
    }

    fn active_terminal(&self) -> Option<&Tab> {
        match self.tabs.get(self.active) {
            Some(TabEntry::Terminal(tab)) => Some(tab),
            _ => None,
        }
    }

    fn active_terminal_mut(&mut self) -> Option<&mut Tab> {
        match self.tabs.get_mut(self.active) {
            Some(TabEntry::Terminal(tab)) => Some(tab.as_mut()),
            _ => None,
        }
    }

    fn active_terminal_index(&self) -> Option<usize> {
        matches!(self.tabs.get(self.active), Some(TabEntry::Terminal(_))).then_some(self.active)
    }

    /// Insert a placeholder tab and start planning/spawning on a worker.
    fn start_tab(
        &mut self,
        profile: &Profile,
        candidates: Vec<SpawnCandidate>,
        inherited: Option<(u64, PathBuf)>,
    ) -> Tab {
        let id = self.next_terminal_id;
        self.next_terminal_id = self.next_terminal_id.saturating_add(1);
        let cwd = candidates
            .iter()
            .find(|candidate| !candidate.process || candidate.explicit)
            .map(|candidate| candidate.path.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let mut tab = Tab::pending(id, profile, cwd);
        tab.spawn_cancel = Some(Arc::clone(&cancel));
        self.launch_spawn(
            id,
            profile.clone(),
            self.config.clone(),
            candidates,
            inherited,
            cancel,
        );
        tab
    }

    /// Probe cwd candidates, build specs, and try each one on a worker thread.
    ///
    /// Nothing here runs on the UI thread. Each `Session::spawn` attempt has its
    /// own deadline and checks the tab's cancellation token, so a closed tab
    /// does not wait out an SMB timeout or leave a child behind.
    fn launch_spawn(
        &self,
        tab_id: u64,
        profile: Profile,
        config: Config,
        candidates: Vec<SpawnCandidate>,
        inherited: Option<(u64, PathBuf)>,
        cancel: Arc<AtomicBool>,
    ) {
        let metrics = self.atlas.metrics();
        let cell_px = (cell_pixel(metrics.width_px), cell_pixel(metrics.height_px));
        let waker: Arc<dyn Fn() + Send + Sync> = if let Some(waker) = &self.pty_waker {
            Arc::clone(waker)
        } else {
            let ctx = self.ctx.clone();
            Arc::new(move || ctx.request_repaint())
        };
        let done = Arc::clone(&waker);
        let sender = self.spawn_tx.clone();
        let profile_name = profile.name.clone();
        let thread_error =
            format!("Could not start {profile_name}: could not create the spawn worker");
        let worker_error = thread_error.clone();
        let reported_inherited = inherited.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("illness-shell-spawn-{tab_id}"))
            .spawn(move || {
                let dirs = plan_spawn_cwds(&candidates, Some(&cancel));
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let specs = spawn_specs(&profile, &config, &dirs);
                let mut last_error = worker_error;
                for spec in specs {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    let cwd = spec.cwd.clone();
                    match spawn_with_deadline(spec, cell_px, Arc::clone(&waker), &cancel, tab_id) {
                        Ok(session) => {
                            if cancel.load(Ordering::Acquire) {
                                session.shutdown();
                                return;
                            }
                            let _ = sender.send(SpawnResult {
                                tab_id,
                                outcome: Ok(SpawnedSession { session, cwd }),
                                inherited: inherited.clone(),
                            });
                            done();
                            return;
                        }
                        Err(error) => {
                            last_error = format!("Could not start {profile_name}: {error}");
                        }
                    }
                }
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let _ = sender.send(SpawnResult {
                    tab_id,
                    outcome: Err(last_error),
                    inherited: inherited.clone(),
                });
                done();
            });
        if spawned.is_err() {
            let _ = self.spawn_tx.send(SpawnResult {
                tab_id,
                outcome: Err(thread_error),
                inherited: reported_inherited,
            });
            self.ctx.request_repaint();
        }
    }

    /// Drain completed detached spawns and fill or mark their tabs.
    ///
    /// This runs before this frame's input is read, so a result that arrived
    /// while the tab was pending attaches its session and any buffered keys
    /// first. Results for tabs closed meanwhile are discarded (the session is
    /// dropped, shutting its child down).
    fn apply_spawn_results(&mut self) {
        let modifiers = self.ctx.input(|input| input.modifiers);
        let shift_enter_newline = self.config.shift_enter_newline;
        let mut cwd_updates = Vec::new();
        let active_index = self.active;
        let mut attached_ids = Vec::new();
        while let Ok(result) = self.spawn_rx.try_recv() {
            let Some(tab) = terminal_tab_mut(&mut self.tabs, result.tab_id) else {
                continue;
            };
            let inherited = result.inherited.clone();
            tab.spawn_cancel = None;
            apply_spawn_outcome(tab, result.outcome);
            let Some(session) = tab.session.as_ref() else {
                continue;
            };
            attached_ids.push(tab.id);
            if let Some((source, live)) = &inherited
                && tab.cwd.as_ref() == Some(live)
            {
                cwd_updates.push((*source, live.clone()));
            }
            let pending = std::mem::take(&mut tab.pending_input);
            if pending.is_empty() || session.is_exited() {
                continue;
            }
            write_encoded_input(tab, &pending, modifiers, shift_enter_newline);
        }
        for (index, entry) in self.tabs.iter().enumerate() {
            if let TabEntry::Terminal(tab) = entry
                && attached_ids.contains(&tab.id)
                && let Some(session) = tab.session.as_ref()
            {
                session.set_active(index == active_index);
            }
        }
        for (source, live) in cwd_updates {
            if let Some(index) = self.tab_index_by_id(source)
                && let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(index)
            {
                tab.cwd = Some(live);
            }
        }
    }

    /// Give a tab that never receives a session a visible, cancellable state.
    fn expire_stalled_spawns(&mut self) {
        let now = Instant::now();
        for entry in &mut self.tabs {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            if tab.session.is_some() || tab.recovery {
                continue;
            }
            if now.saturating_duration_since(tab.spawned_at) < SPAWN_START_DEADLINE {
                continue;
            }
            tab.recovery = true;
            tab.pending_input.clear();
            if let Some(cancel) = tab.spawn_cancel.take() {
                cancel.store(true, Ordering::Release);
            }
            tab.error = Some(format!(
                "{} did not start within {} seconds. The launch folder may be on an offline network share.",
                tab.profile_name,
                SPAWN_START_DEADLINE.as_secs()
            ));
            log::warn!(
                "{} did not start within {:?}; offering recovery actions",
                tab.profile_name,
                SPAWN_START_DEADLINE
            );
        }
    }

    fn profile_for(&self, requested: Option<&str>) -> Profile {
        if let Some(name) = requested
            && let Some(profile) = self
                .profiles
                .iter()
                .find(|profile| profile.name.eq_ignore_ascii_case(name))
        {
            return profile.clone();
        }

        if !self.config.default_profile.is_empty()
            && let Some(profile) = self.profiles.iter().find(|profile| {
                profile
                    .name
                    .eq_ignore_ascii_case(&self.config.default_profile)
            })
        {
            return profile.clone();
        }

        self.profiles.first().cloned().unwrap_or_default()
    }

    /// Invisible resize hit-testing for the frameless window.
    fn resize_edges(&self, ui: &mut egui::Ui) {
        let zones = resize_zones(ui.ctx().content_rect());

        for (index, (direction, zone, cursor)) in zones.into_iter().enumerate() {
            let response = ui.interact(
                zone,
                Id::unique(("illness_resize", index)),
                Sense::click_and_drag(),
            );
            if response.hovered() {
                ui.ctx().set_cursor_icon(cursor);
            }
            if response.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx()
                    .send_viewport_cmd(ViewportCommand::BeginResize(direction));
            }
        }
    }

    fn apply_material_to(&mut self, window: &impl HasWindowHandle) {
        let dark = !self.theme.is_light();
        let theme_bg = self.theme.bg;
        let opacity = self.config.background_opacity;
        // `config.material` is always the user's request. A session fallback is
        // represented by `material_fallback` and never rewritten into config,
        // so an explicit Solid is the only thing that persists as Solid.
        let requested = self.config.material;
        let attempted_native = requested != Material::Solid;
        let unavailable = attempted_native && !self.native_transparency;
        let was_fallback = self.material_fallback;
        // A theme change or other pending apply while the failure streak is
        // exhausted must stay on Solid; only an explicit selection or a real
        // availability transition may start a new native attempt.
        let exhausted_fallback = self.material_fallback && self.material_retry.exhausted();
        let mut effective =
            material_for_surface(requested, self.native_transparency, exhausted_fallback);
        if unavailable {
            self.material_fallback = true;
            if !was_fallback {
                self.overlays
                    .set_toast("Native materials unavailable; using Solid");
                log::warn!(
                    "surface alpha or Windows transparency effects unavailable; {} forced to Solid",
                    material_name(requested)
                );
            } else {
                log::debug!(
                    "{} still unavailable; Solid fallback remains",
                    material_name(requested)
                );
            }
        }
        let now = Instant::now();
        if let Err(error) = platform::apply(window, effective, dark, theme_bg, opacity) {
            if effective != Material::Solid {
                let first = self.material_retry.failures == 0;
                self.material_fallback = true;
                self.material_retry
                    .note_failure(now, self.native_transparency, requested);
                if first {
                    log::warn!(
                        "window material {} (dark={dark}) failed: {error}",
                        material_name(effective)
                    );
                    self.overlays.set_toast(format!(
                        "{} is unavailable here; using Solid",
                        material_name(requested)
                    ));
                } else {
                    log::debug!(
                        "window material {} retry {} failed: {error}",
                        material_name(effective),
                        self.material_retry.failures
                    );
                }
                effective = Material::Solid;
            } else {
                // A failed Solid apply cannot be improved by another attempt.
                log::warn!("solid material unavailable: {error}");
                self.material_retry.reset();
            }
            if let Err(error) = platform::apply(window, Material::Solid, dark, theme_bg, opacity) {
                log::warn!("solid material unavailable: {error}");
            }
        } else {
            log::info!(
                "window material {} (dark={dark}) applied",
                material_name(effective)
            );
            // Only a successful native apply (or an explicit Solid request)
            // ends the failure streak; applying the fallback Solid must not
            // reset the retry cap.
            if effective != Material::Solid || !attempted_native {
                self.material_fallback = false;
                self.material_retry.reset();
            }
        }
        if !attempted_native {
            self.material_fallback = false;
            self.material_retry.reset();
        }
        self.applied_material = effective;
        self.applied_requested_material = requested;
        if self.material_fallback {
            self.arm_material_retry();
        } else {
            self.material_retry.clear_deadline();
        }
        // A fallback to Solid leaves any prewarmed texture unused; drop it
        // without decoding or toasting. Acrylic+Desktop keeps its texture.
        self.drop_unneeded_backdrop();
        // The panel fill follows the effective material: opaque for Solid,
        // transparent so the native backdrop can show through otherwise. This
        // also covers a fallback to Solid when the request is unavailable.
        design::install(
            &self.ctx,
            self.theme,
            effective,
            self.ctx.pixels_per_point(),
        );
        self.ctx.request_repaint();
    }

    /// The material the window actually renders. `config.material` keeps the
    /// user's request; Solid is substituted while a native material cannot be
    /// presented or its apply failed.
    fn effective_material(&self) -> Material {
        material_for_surface(
            self.config.material,
            self.native_transparency,
            self.material_fallback,
        )
    }

    /// The material this pass should paint. While a material apply is pending,
    /// the platform still renders the previously applied one; painting that
    /// keeps the panel fill, clear colour and native surface in step until the
    /// deferred apply runs at the start of the next pass.
    fn surface_material(&self) -> Material {
        if self.pending_material {
            self.applied_material
        } else {
            self.effective_material()
        }
    }

    /// Re-check native transparency after the host observes a theme, focus or
    /// occlusion change. Turning effects off falls back immediately; turning
    /// them back on retries the requested Mica/Acrylic without a restart.
    ///
    /// A failed apply can leave `available == true` unchanged, so focus/theme
    /// notifications still retry after the bounded backoff rather than
    /// returning early forever. Only a real availability transition resets the
    /// failure streak; unchanged availability keeps counting toward the cap.
    pub fn set_native_transparency(&mut self, available: bool) -> bool {
        let now = Instant::now();
        let transition = self.native_transparency != available;
        let retry = self.material_retry.retry_due(
            self.material_fallback,
            available,
            self.config.material,
            now,
        );
        if !transition && !retry {
            return false;
        }
        if transition {
            self.material_retry.reset();
        } else {
            self.material_retry.clear_deadline();
        }
        self.native_transparency = available;
        // A stale fallback must not block a retry when effects return.
        self.material_fallback = false;
        let previous = self.applied_material;
        let window = Arc::clone(&self.window);
        self.apply_material_to(window.as_ref());
        // A retry may need the painted backdrop that the Solid fallback
        // dropped; falling back drops it again without decoding.
        self.sync_backdrop_for_material(previous);
        true
    }

    /// Schedule a repaint for the retry deadline `note_failure` computed.
    /// Effects being off means availability, not apply failure, is the cause;
    /// recovering waits for the host's transparency re-check instead.
    fn arm_material_retry(&mut self) {
        if let Some(at) = self.material_retry.retry_at {
            self.ctx
                .request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
    }

    /// Retry a fallback material once its backoff expires. This covers sessions
    /// where no focus/theme event follows the failure, without polling. Stops
    /// permanently once the consecutive-failure cap is reached.
    fn maybe_retry_material(&mut self) {
        if !self.material_fallback
            || !self.native_transparency
            || self.config.material == Material::Solid
            || self.material_retry.exhausted()
        {
            self.material_retry.clear_deadline();
            return;
        }
        match self.material_retry.retry_at {
            Some(at) => {
                let now = Instant::now();
                if now >= at {
                    self.material_retry.clear_deadline();
                    self.pending_material = true;
                    self.ctx.request_repaint();
                } else {
                    self.ctx.request_repaint_after(at - now);
                }
            }
            // A fallback without an armed deadline retries immediately.
            None => {
                self.pending_material = true;
                self.ctx.request_repaint();
            }
        }
    }

    /// Retry the requested native material after the user re-selects it while
    /// the session is in a Solid fallback.
    fn retry_material(&mut self) {
        if self.config.material == Material::Solid {
            return;
        }
        let requested = self.config.material;
        choose_material(
            &mut self.config.material,
            &mut self.material_fallback,
            requested,
        );
        self.material_retry.reset();
        self.pending_material = true;
        // Apply and sync before the next paint so the retried material, panel
        // fill, clear colour and backdrop agree.
        self.ctx.request_repaint();
    }

    /// Reload the backdrop for the current mode and path.
    ///
    /// Called when the mode, path, a gradient-producing theme, or the effective
    /// material changes; opacity is applied at paint time. Images are never
    /// decoded here: a warmed `(path, mtime)` entry uploads in a few
    /// milliseconds. A cold painted backdrop starts a detached warm and this
    /// pass paints the native material/theme with no texture, then the warm
    /// result requests a rebuild. A pair that paints no backdrop -- Solid,
    /// fallback Solid, any material with `BackgroundMode::None` -- drops the
    /// texture and starts no warm: a backdrop that never paints is never
    /// decoded. Acrylic+Desktop keeps/warms only for a later switch.
    fn rebuild_backdrop(&mut self) {
        self.rebuild_backdrop_inner(true);
    }

    /// `revalidate` schedules an mtime/existence check even when the path-only
    /// cache already produced a texture. Warm-result rebuilds pass `false` so an
    /// unchanged revalidation does not validate itself forever.
    fn rebuild_backdrop_inner(&mut self, revalidate: bool) {
        let mode = self.config.background;
        let path = self.config.background_path.clone();
        let material = self.effective_material();
        let plan = backdrop_plan(material, mode);
        if revalidate {
            self.backdrop_warm_failures = 0;
            self.backdrop_warm_retry_at = None;
            self.backdrop_revalidated_at = Some(Instant::now());
            // A warm will resolve this source now; do not also revalidate on
            // the first visible pass.
            if keeps_backdrop(material, mode) {
                self.backdrop_revalidate_at = Some(Instant::now() + BACKDROP_REVALIDATE_INTERVAL);
                self.ctx.request_repaint_after(BACKDROP_REVALIDATE_INTERVAL);
            }
        }
        // Resolve the live wallpaper sources once for this rebuild. The warm
        // thread resolves its own copy; the UI lookup stays path-only.
        let desktop = if mode == BackgroundMode::Desktop {
            backdrop::desktop_candidates()
        } else {
            Vec::new()
        };
        let stale_warm = self
            .backdrop_warming
            .as_ref()
            .is_some_and(|warming| warming.mode != mode || warming.path != path);
        if plan == BackdropPlan::Drop || stale_warm {
            self.cancel_backdrop_warm();
        }

        match plan {
            BackdropPlan::Drop => {
                // Solid never paints a texture and a None background has
                // nothing to paint. Drop it without decoding the wallpaper or
                // reporting a misleading image failure.
                self.backdrop = None;
                self.applied_background = Some((mode, path));
                self.applied_background_opacity = self.config.background_opacity;
                self.ctx.request_repaint();
                log::debug!("backdrop dropped for {material:?}+{mode:?}: not needed");
                return;
            }
            BackdropPlan::Keep => {
                // Acrylic+Desktop paints native blur instead, but an existing
                // texture is retained for a later switch to Mica/Image. The
                // cache is warmed with no texture upload so leaving Acrylic
                // only pays the upload.
                self.applied_background = Some((mode, path.clone()));
                self.applied_background_opacity = self.config.background_opacity;
                self.start_backdrop_warm_with(mode, path, false, &desktop);
                self.ctx.request_repaint();
                log::debug!("backdrop kept for {material:?}+{mode:?}: not painted");
                return;
            }
            BackdropPlan::Build => {}
        }

        let started = Instant::now();
        match backdrop::build_with(&self.ctx, self.theme, mode, &path, &desktop) {
            backdrop::BackdropBuild::Ready(backdrop) => {
                let from_image = backdrop
                    .as_ref()
                    .is_some_and(|backdrop| backdrop.from_image);
                self.backdrop = backdrop;
                if self.backdrop.is_none() && mode == BackgroundMode::Image {
                    self.overlays.set_toast(if path.trim().is_empty() {
                        "Choose a background image".to_string()
                    } else {
                        format!("Could not load background \"{}\"", path)
                    });
                }
                // A lower-priority Desktop hit still needs its preferred
                // wallpaper warmed; Image and gradient hits are complete. A
                // cached image is revalidated off-thread so an in-place
                // wallpaper replacement at the same path becomes visible.
                self.start_backdrop_warm_with(
                    mode,
                    path.clone(),
                    revalidate && from_image,
                    &desktop,
                );
            }
            backdrop::BackdropBuild::Warming => {
                self.backdrop = None;
                self.start_backdrop_warm_with(mode, path.clone(), false, &desktop);
            }
            backdrop::BackdropBuild::Failed(error) => {
                self.backdrop = None;
                self.overlays.set_toast(error);
            }
        }

        self.applied_background = Some((mode, path));
        self.applied_background_opacity = self.config.background_opacity;
        self.ctx.request_repaint();
        log::debug!(
            "backdrop rebuilt for {mode:?} in {:?} (image={})",
            started.elapsed(),
            self.backdrop
                .as_ref()
                .is_some_and(|backdrop| backdrop.from_image)
        );
    }

    /// Decode/blur the current backdrop on a detached thread.
    ///
    /// Used only when the effective material paints the texture now, or for the
    /// Acrylic+Desktop cache-only prewarm. A cold Mica/Image switch paints the
    /// native material/theme until the warm result uploads. Solid/fallback and
    /// None never reach this method with a request that would decode.
    fn start_backdrop_warm(&mut self, mode: BackgroundMode, path: String) {
        let desktop = if mode == BackgroundMode::Desktop {
            backdrop::desktop_candidates()
        } else {
            Vec::new()
        };
        self.start_backdrop_warm_with(mode, path, false, &desktop);
    }

    fn start_backdrop_warm_with(
        &mut self,
        mode: BackgroundMode,
        path: String,
        revalidate: bool,
        desktop: &[std::path::PathBuf],
    ) {
        if mode == BackgroundMode::None {
            return;
        }
        if mode == BackgroundMode::Image && path.trim().is_empty() {
            return;
        }
        if !revalidate && !backdrop::needs_warm_with(mode, &path, desktop) {
            return;
        }
        if mode == BackgroundMode::Desktop && backdrop::all_candidates_failed(desktop) {
            // A failed candidate set is cooling down. Revalidation must not
            // stat the same dead UNC path again before the cooldown expires.
            return;
        }
        let now = Instant::now();
        if warm_start_blocked(
            self.backdrop_warm_failures,
            self.backdrop_warm_retry_at,
            revalidate,
            now,
        ) {
            log::debug!(
                "backdrop warm {mode:?} deferred after {} failure(s)",
                self.backdrop_warm_failures
            );
            return;
        }
        if let Some(warming) = &self.backdrop_warming
            && warming.mode == mode
            && warming.path == path
        {
            let elapsed = now.saturating_duration_since(warming.started);
            if !warming.is_stuck(now) {
                self.ctx.request_repaint_after(WARM_STUCK_AFTER - elapsed);
                return;
            }
            log::warn!("backdrop warm {mode:?} has been running for {elapsed:?}; superseding it");
            self.cancel_backdrop_warm();
            // A warm that outlived the timeout is a failure even when it is
            // replaced instead of reporting an error; count it so a dead
            // source cannot bypass the retry cap.
            self.note_backdrop_warm_superseded(mode, &path);
            if warm_start_blocked(
                self.backdrop_warm_failures,
                self.backdrop_warm_retry_at,
                revalidate,
                Instant::now(),
            ) {
                return;
            }
        }
        // A different request supersedes the old one. Cancelling lets its
        // worker exit before opening another file instead of decoding work the
        // UI can no longer use.
        self.cancel_backdrop_warm();

        self.backdrop_warm_seq = self.backdrop_warm_seq.wrapping_add(1);
        let request = self.backdrop_warm_seq;
        let token = backdrop::WarmToken::new();
        self.backdrop_warm_token = token.clone();
        let theme = self.theme;
        let ctx = self.ctx.clone();
        let tx = self.backdrop_warm_tx.clone();
        let worker_path = path.clone();
        self.backdrop_warming = Some(BackdropWarm {
            request,
            mode,
            path: path.clone(),
            started: Instant::now(),
        });
        let spawned = std::thread::Builder::new()
            .name("illness-backdrop-warm".to_string())
            .spawn(move || {
                let started = Instant::now();
                // A panic in the decoder must not leave the pair marked as
                // warming forever; turn it into a normal error result.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    backdrop::warm_cache(theme, mode, &worker_path, &token)
                }))
                .unwrap_or_else(|_| Err("Background warm failed unexpectedly".to_string()));
                log::debug!(
                    "backdrop warm {mode:?} finished in {:?}: {result:?}",
                    started.elapsed()
                );
                let _ = tx.send(BackdropWarmResult {
                    request,
                    mode,
                    path: worker_path,
                    result,
                });
                ctx.request_repaint();
            });
        if let Err(error) = spawned {
            log::warn!("could not start the backdrop warm thread: {error}");
            self.backdrop_warming = None;
            self.note_backdrop_warm_failure(
                mode,
                &path,
                format!("Could not start the background load: {error}"),
            );
        } else {
            self.ctx.request_repaint_after(WARM_STUCK_AFTER);
        }
    }

    /// Cancel the active backdrop warm, if any. Its result is stale and ignored.
    fn cancel_backdrop_warm(&mut self) {
        if self.backdrop_warming.take().is_some() {
            self.backdrop_warm_token.cancel();
        }
    }

    /// Supersede a warm that has outlived [`WARM_STUCK_AFTER`], so a dead UNC
    /// path cannot keep a pair marked as warming forever. Completed work is
    /// drained first: a warm that finished while minimized/occluded must
    /// upload instead of being cancelled and dropped.
    fn poll_backdrop_warm(&mut self) {
        self.drain_backdrop_warm();
        let Some(warming) = self.backdrop_warming.as_ref() else {
            return;
        };
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(warming.started);
        if !warming.is_stuck(now) {
            self.ctx.request_repaint_after(WARM_STUCK_AFTER - elapsed);
            return;
        }
        let mode = warming.mode;
        let path = warming.path.clone();
        log::warn!("backdrop warm {mode:?} timed out after {elapsed:?}; retrying");
        self.cancel_backdrop_warm();
        self.note_backdrop_warm_superseded(mode, &path);
        // A cancelled leader may have cached its completed decode just before
        // observing the token. Rebuild path-only so that result uploads; a
        // cache miss paints the fallback and waits for the armed retry.
        if paints_backdrop(self.effective_material(), mode) {
            self.rebuild_backdrop_inner(false);
        }
    }

    /// Retry a failed background warm a bounded number of times. A deleted
    /// image or unreachable UNC is retried after a short delay, then left
    /// alone until the user rebuilds the background.
    fn maybe_retry_backdrop_warm(&mut self) {
        let Some(at) = self.backdrop_warm_retry_at else {
            return;
        };
        if self.backdrop_warming.is_some() {
            return;
        }
        let now = Instant::now();
        if now < at {
            self.ctx.request_repaint_after(at - now);
            return;
        }
        let mode = self.config.background;
        if !keeps_backdrop(self.effective_material(), mode) {
            self.backdrop_warm_retry_at = None;
            return;
        }
        let path = self.config.background_path.clone();
        let desktop = if mode == BackgroundMode::Desktop {
            backdrop::desktop_candidates()
        } else {
            Vec::new()
        };
        // Upload a newer cache entry even when the painted texture is present.
        // A cancelled leader can fill the cache after the post-timeout rebuild
        // already painted the old entry; `needs_warm` is false for that state.
        let current = backdrop::current_key(self.theme, mode, &path, &desktop);
        if backdrop_upload_needed(
            self.backdrop.as_ref().map(|backdrop| &backdrop.key),
            current.as_ref(),
            false,
        ) {
            self.rebuild_backdrop_inner(false);
            // The retry deadline was consumed: the rebuild either warmed the
            // pair or painted everything the cache already held.
            self.backdrop_warm_retry_at = None;
            return;
        }
        if !backdrop::needs_warm_with(mode, &path, &desktop) {
            self.backdrop_warm_retry_at = None;
            return;
        }
        let recovery = self.backdrop_warm_failures >= WARM_RETRY_CAP;
        self.start_backdrop_warm_with(mode, path, recovery, &desktop);
        if self.backdrop_warming.is_some() {
            self.backdrop_warm_retry_at = None;
        }
    }

    /// Revalidate a visible Image/Desktop source off-thread on a low-frequency
    /// timer. The UI path stays path-only: metadata and decoding happen on the
    /// warm thread, and the app uploads only when the warm reports a change.
    fn maybe_revalidate_backdrop(&mut self) {
        let material = self.surface_material();
        let mode = self.config.background;
        let recovery_available =
            self.backdrop_warm_failures < WARM_RETRY_CAP || self.backdrop_warm_retry_at.is_some();
        let eligible = keeps_backdrop(material, mode)
            && recovery_available
            && match mode {
                BackgroundMode::None => false,
                BackgroundMode::Image => !self.config.background_path.trim().is_empty(),
                BackgroundMode::Desktop => true,
            };
        let visible = self.window.is_visible().unwrap_or(true)
            && !self.window.is_minimized().unwrap_or(false)
            && !self
                .ctx
                .input(|input| input.viewport().occluded)
                .unwrap_or(false);
        let now = Instant::now();
        if !revalidation_due(self.backdrop_revalidate_at, now, visible, eligible) {
            if visible
                && eligible
                && let Some(at) = self.backdrop_revalidate_at
            {
                self.ctx
                    .request_repaint_after(at.saturating_duration_since(now));
            }
            return;
        }
        self.revalidate_backdrop_now(now);
    }

    /// Run one revalidation now (timer or focus regain). Shares the warm
    /// failure cap: a dead source clears the deadline instead of waking again.
    fn revalidate_backdrop_now(&mut self, now: Instant) {
        if !self.window.is_visible().unwrap_or(true) || self.window.is_minimized().unwrap_or(false)
        {
            return;
        }
        let material = self.surface_material();
        let mode = self.config.background;
        let path = self.config.background_path.clone();
        if !keeps_backdrop(material, mode) {
            self.backdrop_revalidate_at = None;
            return;
        }
        if mode == BackgroundMode::Image && path.trim().is_empty() {
            self.backdrop_revalidate_at = None;
            return;
        }
        let desktop = if mode == BackgroundMode::Desktop {
            backdrop::desktop_candidates()
        } else {
            Vec::new()
        };
        if mode == BackgroundMode::Desktop && desktop.is_empty() {
            // No wallpaper source to stat, but a wallpaper can appear while the
            // app is running. Keep the low-frequency deadline (without arming a
            // warm) so this is checked again instead of looping every frame.
            self.backdrop_revalidate_at = Some(now + BACKDROP_REVALIDATE_INTERVAL);
            self.ctx.request_repaint_after(BACKDROP_REVALIDATE_INTERVAL);
            return;
        }
        if self.backdrop_warm_failures >= WARM_RETRY_CAP && self.backdrop_warm_retry_at.is_none() {
            // The short cap and every slow recovery probe failed. Only an
            // explicit background/material change probes again.
            self.backdrop_revalidate_at = None;
            return;
        }
        if mode == BackgroundMode::Desktop && backdrop::all_candidates_failed(&desktop) {
            // Honor the Desktop candidate cooldown: do not stat a dead UNC path
            // on every revalidation while it is still cooling down.
            self.backdrop_revalidate_at = Some(now + BACKDROP_REVALIDATE_INTERVAL);
            self.ctx.request_repaint_after(BACKDROP_REVALIDATE_INTERVAL);
            return;
        }
        self.backdrop_revalidated_at = Some(now);
        self.backdrop_revalidate_at = Some(now + BACKDROP_REVALIDATE_INTERVAL);
        self.ctx.request_repaint_after(BACKDROP_REVALIDATE_INTERVAL);
        self.start_backdrop_warm_with(mode, path, true, &desktop);
    }

    /// Upload a newer cache entry for the current pair if the painted texture is
    /// stale. Path-only: it never stats or decodes, so it is safe even when the
    /// warm that filled the cache was already superseded.
    fn upload_cached_backdrop_if_changed(&mut self, mode: BackgroundMode, path: &str) -> bool {
        if mode != self.config.background
            || path != self.config.background_path
            || !paints_backdrop(self.effective_material(), mode)
        {
            return false;
        }
        let desktop = if mode == BackgroundMode::Desktop {
            backdrop::desktop_candidates()
        } else {
            Vec::new()
        };
        let current = backdrop::current_key(self.theme, mode, path, &desktop);
        if !backdrop_upload_needed(
            self.backdrop.as_ref().map(|backdrop| &backdrop.key),
            current.as_ref(),
            false,
        ) {
            return false;
        }
        self.rebuild_backdrop_inner(false);
        true
    }

    fn note_backdrop_warm_failure(&mut self, mode: BackgroundMode, path: &str, error: String) {
        self.record_backdrop_warm_failure(mode, path, error, true);
    }

    /// Count a warm failure without a toast (a Desktop fallback gradient is a
    /// valid paint, but the all-candidates-failed attempt still consumes the
    /// retry budget).
    fn note_backdrop_warm_failure_silent(
        &mut self,
        mode: BackgroundMode,
        path: &str,
        error: String,
    ) {
        self.record_backdrop_warm_failure(mode, path, error, false);
    }

    fn record_backdrop_warm_failure(
        &mut self,
        mode: BackgroundMode,
        path: &str,
        error: String,
        toast_allowed: bool,
    ) {
        // Count the failure before the paint gate. An Acrylic+Desktop prewarm
        // paints nothing (native blur does), but its failures and timeouts must
        // still reach the shared cap/backoff instead of retrying forever.
        let paints = paints_backdrop(self.effective_material(), mode);
        let (failures, retry_at) = next_warm_retry(self.backdrop_warm_failures, Instant::now());
        self.backdrop_warm_failures = failures;
        self.backdrop_warm_retry_at = retry_at;
        if warm_failure_toasts(paints, toast_allowed, self.backdrop_warm_failures) {
            log::warn!("backdrop warm {mode:?} for \"{path}\" failed: {error}");
            warm_error_toast(&self.ctx, &mut self.overlays, error);
        } else if !paints {
            log::debug!("backdrop warm {mode:?} failed while unpainted: {error}");
        } else {
            log::debug!(
                "backdrop warm {mode:?} retry {} failed: {error}",
                self.backdrop_warm_failures
            );
        }
        if let Some(at) = self.backdrop_warm_retry_at {
            self.ctx
                .request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
    }

    /// Count a warm that was replaced after [`WARM_STUCK_AFTER`] instead of
    /// reporting an error. It shares the failure streak and backoff with real
    /// failures so a blocked UNC source cannot respawn every 30 seconds.
    fn note_backdrop_warm_superseded(&mut self, mode: BackgroundMode, path: &str) {
        let (failures, retry_at) = next_warm_retry(self.backdrop_warm_failures, Instant::now());
        self.backdrop_warm_failures = failures;
        self.backdrop_warm_retry_at = retry_at;
        log::warn!(
            "backdrop warm {mode:?} for \"{path}\" timed out (failure {}/{WARM_RETRY_CAP})",
            self.backdrop_warm_failures
        );
        if let Some(at) = self.backdrop_warm_retry_at {
            self.ctx
                .request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
    }

    /// Apply finished detached warm results. A matching result uploads the
    /// warmed texture. A superseded result is normally stale, but its completed
    /// decode may have replaced the cache; uploading that newer key is still
    /// path-only and fixes a texture painted before the late decode landed.
    fn drain_backdrop_warm(&mut self) {
        while let Ok(result) = self.backdrop_warm_rx.try_recv() {
            let current = self.backdrop_warming.as_ref().is_some_and(|warming| {
                warming.request == result.request
                    && warming.mode == result.mode
                    && warming.path == result.path
            });
            if current {
                self.backdrop_warming = None;
            }
            let matches_config =
                result.mode == self.config.background && result.path == self.config.background_path;
            if !current {
                // A superseded leader can finish after the post-timeout rebuild
                // painted the older cache entry. Upload its completed decode
                // now instead of waiting for the next 45 s revalidation.
                if matches_config {
                    self.upload_cached_backdrop_if_changed(result.mode, &result.path);
                }
                continue;
            }
            if !matches_config {
                continue;
            }
            match result.result {
                Ok(outcome) => {
                    if outcome.failed {
                        // A Desktop candidate set that all failed still returns
                        // the stable gradient; count it toward the cap without
                        // toasting a fallback the user can already see.
                        self.note_backdrop_warm_failure_silent(
                            result.mode,
                            &result.path,
                            "Desktop wallpaper unavailable".to_string(),
                        );
                    } else {
                        self.backdrop_warm_failures = 0;
                        self.backdrop_warm_retry_at = None;
                    }
                    // The warm just resolved the current source; arm the next
                    // low-frequency revalidation instead of validating twice.
                    let now = Instant::now();
                    self.backdrop_revalidated_at = Some(now);
                    self.backdrop_revalidate_at = Some(now + BACKDROP_REVALIDATE_INTERVAL);
                    self.ctx.request_repaint_after(BACKDROP_REVALIDATE_INTERVAL);
                    // A cold build painted no texture while another warm filled
                    // the cache, so upload even when the decode was unchanged.
                    // A painted key that differs from the result is a late
                    // decode that replaced the cache after the timeout rebuild.
                    let upload = backdrop_upload_needed(
                        self.backdrop.as_ref().map(|backdrop| &backdrop.key),
                        outcome.key.as_ref(),
                        outcome.changed,
                    );
                    if paints_backdrop(self.effective_material(), result.mode) && upload {
                        self.rebuild_backdrop_inner(false);
                    }
                }
                Err(error) if error == backdrop::WARM_CANCELLED => {
                    // A superseded leader can hand this live request a
                    // cancellation; take over rather than toasting it. If the
                    // cancelled leader still cached its completed decode,
                    // upload that instead of decoding again.
                    if keeps_backdrop(self.effective_material(), result.mode) {
                        let desktop = if result.mode == BackgroundMode::Desktop {
                            backdrop::desktop_candidates()
                        } else {
                            Vec::new()
                        };
                        let current =
                            backdrop::current_key(self.theme, result.mode, &result.path, &desktop);
                        let upload = backdrop_upload_needed(
                            self.backdrop.as_ref().map(|backdrop| &backdrop.key),
                            current.as_ref(),
                            false,
                        );
                        if upload {
                            self.rebuild_backdrop_inner(false);
                        } else if backdrop::needs_warm(result.mode, &result.path) {
                            self.start_backdrop_warm(result.mode, result.path.clone());
                        } else {
                            self.rebuild_backdrop_inner(false);
                        }
                    }
                }
                Err(error) => {
                    if paints_backdrop(self.effective_material(), result.mode)
                        && result.mode == BackgroundMode::Image
                    {
                        // The cached image was evicted by the failed
                        // revalidation; do not keep painting a deleted or
                        // corrupt wallpaper.
                        self.backdrop = None;
                    }
                    self.note_backdrop_warm_failure(result.mode, &result.path, error);
                }
            }
        }
    }

    /// Drop a backdrop texture the current effective material/mode cannot keep.
    ///
    /// Returns whether a texture was dropped. No decode or toast occurs.
    fn drop_unneeded_backdrop(&mut self) -> bool {
        let material = self.effective_material();
        let mode = self.config.background;
        if keeps_backdrop(material, mode) {
            return false;
        }
        // A warm for a texture that will never paint is speculative now; stop
        // it before it opens or decodes a wallpaper.
        self.cancel_backdrop_warm();
        if self.backdrop.is_none() {
            return false;
        }
        self.backdrop = None;
        self.applied_background = Some((mode, self.config.background_path.clone()));
        self.applied_background_opacity = self.config.background_opacity;
        self.ctx.request_repaint();
        log::debug!("backdrop dropped for {material:?}+{mode:?}: not needed");
        true
    }

    /// Keep the in-window backdrop in step with a material change.
    ///
    /// Entering Acrylic+Desktop keeps the existing texture (native blur paints
    /// instead) and never builds one. Leaving Acrylic rebuilds only when the
    /// new effective pair actually paints a backdrop, reusing the warmed cache.
    /// Leaving for Solid or None drops it without decoding. `previous_material`
    /// is the material that was applied before the platform call; it must be
    /// captured by the caller because `applied_material` already holds the new
    /// one by the time this runs.
    fn sync_backdrop_for_material(&mut self, previous_material: Material) {
        let material = self.effective_material();
        let mode = self.config.background;
        if self.drop_unneeded_backdrop() {
            return;
        }
        if !paints_backdrop(material, mode) {
            // Acrylic+Desktop keeps/warms the Desktop cache without ever
            // uploading it, so a later switch to Mica+Desktop only uploads.
            if keeps_backdrop(material, mode) {
                self.start_backdrop_warm(mode, self.config.background_path.clone());
            }
            return;
        }
        if material_change_needs_rebuild(previous_material, material, self.backdrop.is_some()) {
            self.rebuild_backdrop();
        }
    }

    fn reapply_config(&mut self) {
        self.reapply_config_inner(true);
    }

    fn reapply_config_inner(&mut self, persist: bool) {
        self.config = self.config.clone().sanitized();
        if !self.config.confirm_close_with_tabs {
            // The guard is off, so a stale confirmation must not survive a
            // later re-enable and close the window without asking.
            self.close_confirmed = false;
        }
        if self.config.profiles != self.profiles {
            self.profiles = self.config.profiles.clone();
        }

        let theme = Theme::by_name(&self.config.theme);
        let mut background_dirty = false;
        if theme.name != self.applied_theme.as_str() {
            design::install(
                &self.ctx,
                theme,
                self.surface_material(),
                self.ctx.pixels_per_point(),
            );
            self.theme = theme;
            self.tokens = tokens_for(theme, self.ctx.pixels_per_point());
            self.applied_theme = theme.name.to_string();
            self.pending_material = true;
            // A loaded image does not depend on the theme; rebuild only the
            // gradient fallback so switching themes never re-decodes a file.
            background_dirty = self
                .backdrop
                .as_ref()
                .is_none_or(|backdrop| !backdrop.from_image);
            self.ctx.request_repaint();
        }

        if self.config.font_family != self.applied_font_family {
            match fonts::load_terminal_font_faces(&self.config.font_family) {
                Some(font) => {
                    self.atlas.set_font_faces(
                        font.regular,
                        font.bold,
                        font.italic,
                        font.bold_italic,
                    );
                    self.atlas.set_size(
                        &self.ctx,
                        self.config.font_size,
                        self.ctx.pixels_per_point(),
                    );
                    self.atlas.set_line_height(self.config.line_height);
                    self.applied_font_family = self.config.font_family.clone();
                    self.applied_font_size = self.config.font_size;
                    self.applied_line_height = self.config.line_height;
                    self.font_failure = None;
                    self.invalidate_terminal_surfaces();
                }
                None => {
                    let family = self.config.font_family.clone();
                    if self.font_failure.as_deref() != Some(family.as_str()) {
                        self.overlays.set_toast(format!(
                            "Font \"{family}\" is unavailable; keeping {}",
                            self.applied_font_family
                        ));
                        self.font_failure = Some(family);
                    }
                }
            }
        }

        if (self.config.font_size - self.applied_font_size).abs() > f32::EPSILON {
            self.atlas.set_size(
                &self.ctx,
                self.config.font_size,
                self.ctx.pixels_per_point(),
            );
            self.applied_font_size = self.config.font_size;
        }

        if (self.config.line_height - self.applied_line_height).abs() > f32::EPSILON {
            self.atlas.set_line_height(self.config.line_height);
            if let Some(gpu) = &self.gpu_text {
                gpu.reset();
            }
            self.applied_line_height = self.config.line_height;
        }

        if !self.config.gpu_text {
            self.gpu_text = None;
        }

        let background = (self.config.background, self.config.background_path.clone());
        let background_changed =
            background_dirty || self.applied_background.as_ref() != Some(&background);
        let opacity_changed =
            (self.config.background_opacity - self.applied_background_opacity).abs() > f32::EPSILON;
        if background_changed {
            self.rebuild_backdrop();
        } else if opacity_changed {
            self.applied_background_opacity = self.config.background_opacity;
            self.ctx.request_repaint();
        }

        if self.config.material != self.applied_requested_material {
            self.pending_material = true;
            // An explicit new request abandons any earlier session fallback and
            // its bounded retry streak; `apply_material_to` re-establishes the
            // failure state if the request still fails.
            self.material_fallback = false;
            self.material_retry.reset();
            // Apply and sync at the start of the next pass, before any shape is
            // built, so the panel fill, clear colour and native material change
            // in the same frame instead of temporarily disagreeing.
            self.ctx.request_repaint();
        }

        // The legacy acrylic accent carries its own tint, so opacity changes
        // must re-apply it. This is intentionally minimal: no design token
        // install and no backdrop rebuild, keeping a live slider drag cheap.
        if opacity_changed
            && self.effective_material() == Material::Acrylic
            && self.applied_material == Material::Acrylic
        {
            let window = Arc::clone(&self.window);
            if let Err(error) = platform::apply_acrylic_tint(
                window.as_ref(),
                self.theme.bg,
                !self.theme.is_light(),
                self.config.background_opacity,
            ) {
                // Do not leave the slider looking live when the tint cannot be
                // reapplied: fall back exactly like a failed material apply.
                // The request stays Acrylic and is retried on a healthy launch.
                let first = self.material_retry.failures == 0;
                self.material_fallback = true;
                self.pending_material = true;
                self.material_retry.note_failure(
                    Instant::now(),
                    self.native_transparency,
                    self.config.material,
                );
                if first {
                    log::warn!("failed to re-apply the acrylic tint: {error}");
                    self.overlays
                        .set_toast("Acrylic tint is unavailable here; using Solid");
                } else {
                    log::debug!(
                        "acrylic tint retry {} failed: {error}",
                        self.material_retry.failures
                    );
                }
                self.arm_material_retry();
                // The fallback apply is deferred to the next pass, before
                // painting, so this frame keeps a coherent Acrylic surface.
                self.ctx.request_repaint();
            }
        }

        if persist {
            self.schedule_persist();
        }
    }

    /// Queue a config write so sliders and text edits do not hit the disk on
    /// every frame. Live values are already applied in memory.
    fn schedule_persist(&mut self) {
        let now = self.ctx.input(|input| input.time);
        self.save_debounce.mark(now);
        self.ctx
            .request_repaint_after(Duration::from_millis(SAVE_DEBOUNCE_MS));
    }

    /// Save the config. `config.material` is always the user's request now, so
    /// a session-only Solid fallback is never written.
    fn save_config(&mut self) -> anyhow::Result<()> {
        save_config_to_path(&self.config, &self.config_file_path)?;
        self.last_saved_config = Some(self.config.clone());
        Ok(())
    }

    pub(crate) fn config_file_path(&self) -> &Path {
        &self.config_file_path
    }

    fn persist(&mut self) {
        self.save_debounce.clear();
        match persist_current_config(
            &self.config,
            &self.config_file_path,
            self.pending_config_reload.as_ref(),
        ) {
            Ok(true) => self.last_saved_config = Some(self.config.clone()),
            Ok(false) => {}
            Err(error) => {
                log::warn!("failed to save config: {error}");
                self.overlays
                    .set_toast(format!("Could not save config: {error}"));
            }
        }
    }

    /// Receive the real ConfigWatcher callback through the host event loop.
    /// The latest notification's own snapshot is read once, not each frame.
    /// Repeated notifications retain the existing redraw while settings edits
    /// and the application-owned save debounce are still settling.
    pub fn config_changed(&mut self, path: PathBuf) {
        let needs_redraw = self.pending_config_reload.is_none();
        self.pending_config_reload = prepare_config_reload(path, self.last_saved_config.as_ref());
        if needs_redraw && self.pending_config_reload.is_some() {
            self.window.request_redraw();
        }
    }

    fn process_config_reload(&mut self) {
        if self.pending_config_reload.is_none() {
            return;
        }
        let settings_active = matches!(self.tabs.get(self.active), Some(TabEntry::Settings));
        if config_reload_blocked(settings_active, self.save_debounce.due.is_some()) {
            return;
        }
        let pending = self
            .pending_config_reload
            .take()
            .expect("a pending reload was checked above");
        let config = match pending.config {
            Some(config) => config,
            None => {
                let mut config = match load_external_config(&pending.path) {
                    Ok(config) => config,
                    Err(error) => {
                        self.last_saved_config = None;
                        log::warn!("failed to reload config: {error:#}");
                        self.overlays
                            .set_toast(format!("Could not reload config: {error:#}"));
                        return;
                    }
                };
                normalize_external_config(&mut config);
                config
            }
        };

        let own_save = is_own_config_save(
            pending.path.exists(),
            &config,
            self.last_saved_config.as_ref(),
        );
        if !own_save {
            self.last_saved_config = None;
        }
        if own_save || config == self.config {
            return;
        }
        self.config = config;
        self.reapply_config_inner(false);
    }

    /// Hold back an OS close request when the setting asks for confirmation.
    ///
    /// One terminal tab, a disabled setting, or an already-confirmed close
    /// falls through to the host, which saves and exits as before. Otherwise
    /// the request is cancelled and the confirmation card is shown.
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }

        // A second press while the card is up must not stack another prompt.
        // It still re-checks the count: a background shell may have exited, so
        // the card's number and the veto must not disagree.
        if matches!(self.overlays.kind, OverlayKind::ConfirmClose) {
            if self.would_confirm_close() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            } else {
                // Only one terminal is left, so the guard no longer applies:
                // dismiss the stale card and let this close proceed unguarded.
                self.dismiss_close_confirmation();
            }
            return;
        }

        if !self.would_confirm_close() {
            return;
        }

        self.open_close_confirmation();
        ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        ctx.request_repaint();
    }

    /// Every terminal tab, whether or not its shell attached.
    ///
    /// The Settings tab owns no session, so counting it would turn one shell
    /// into a "2 tabs are open" prompt. A pending or failed spawn *is* counted:
    /// the card covers the tabs the user can see, and such a tab is still one
    /// of them.
    pub(crate) fn terminal_tab_count(&self) -> usize {
        terminal_tab_count(&self.tabs)
    }

    /// Whether a close request would currently show the confirmation card.
    fn would_confirm_close(&self) -> bool {
        should_confirm_close(
            self.terminal_tab_count(),
            self.config.confirm_close_with_tabs,
            self.close_confirmed,
        )
    }

    /// Dismiss the close card without closing, forgetting the confirmation.
    ///
    /// Clearing `close_confirmed` keeps the invariant that a confirmation
    /// covers only the close request it answered.
    fn dismiss_close_confirmation(&mut self) {
        self.close_confirmed = false;
        self.overlays.close();
    }

    /// Replace whatever overlay is open with the close confirmation.
    ///
    /// The previous overlay is dismissed rather than restored: a palette
    /// query or search field typed before the prompt is not kept hidden behind
    /// a modal, and cancelling therefore leaves no stale overlay state.
    fn open_close_confirmation(&mut self) {
        self.overlays.close();
        self.overlays.kind = OverlayKind::ConfirmClose;
        self.ctx.request_repaint();
    }

    /// Terminate every terminal tab's child process through `terminate`.
    ///
    /// The hard-exit path never runs alacritty's `Conpty::drop`, so the shells
    /// would otherwise outlive the window. Every terminal tab is visited,
    /// including one whose shell has already exited: a stale pid only makes the
    /// open fail, while skipping a live shell would orphan it. Settings and a
    /// tab that never attached a session have no pid to visit.
    pub(crate) fn terminate_session_children(&self, terminate: impl FnMut(u32)) -> usize {
        terminate_session_children(&self.tabs, terminate)
    }

    /// Save the session and stop the shells.
    ///
    /// Idempotent: the first call does the work and later calls report the
    /// stored outcome, so every close path can route here without saving twice
    /// or contradicting an earlier failure. Returns whether the config write
    /// succeeded; the caller decides how loudly to report a failure.
    pub fn shutdown_and_save(&mut self) -> bool {
        if self.saved {
            return self.config_saved;
        }
        self.saved = true;

        // Keep staged image paths readable until the window closes, then remove
        // only the files this window successfully created.
        self.paste_staging.discard();

        for entry in &self.tabs {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            if let Some(cancel) = &tab.spawn_cancel {
                cancel.store(true, Ordering::Release);
            }
            if let Some(session) = &tab.session {
                session.shutdown();
            }
        }

        // If the window closes while a name field is focused and empty, restore
        // the name it had when editing began so the exit save stays valid.
        if let Some((index, start)) = self.overlays.profile_name_edit.take()
            && let Some(profile) = self.config.profiles.get_mut(index)
            && profile.name.trim().is_empty()
        {
            profile.name = start;
        }

        if self.pending_config_reload.is_some() {
            // Closing must not turn an unprocessed external notification into
            // an opportunity for the stale in-memory Config to replace it.
            self.config_saved = true;
        } else if let Err(error) = self.save_config() {
            log::warn!("failed to save config on exit: {error}");
            self.config_saved = false;
        } else {
            self.config_saved = true;
        }
        self.config_saved
    }

    fn set_font_size(&mut self, size: f32) {
        let size = zoom_size(size, 0.0);
        if (size - self.config.font_size).abs() < f32::EPSILON {
            return;
        }
        self.config.font_size = size;
        self.atlas
            .set_size(&self.ctx, size, self.ctx.pixels_per_point());
        if let Some(gpu) = &self.gpu_text {
            gpu.reset();
        }
        self.applied_font_size = size;
        self.persist();
    }

    /// Drops per-tab software surfaces after a font swap.
    ///
    /// The surface cache key covers font geometry but not the face identity, so
    /// two faces with identical metrics would otherwise keep the old pixels.
    /// Public view state (scroll, search, pointer/IME anchors) is preserved.
    fn invalidate_terminal_surfaces(&mut self) {
        if let Some(gpu) = &self.gpu_text {
            gpu.reset();
        }
        for entry in &mut self.tabs {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            let previous = std::mem::take(&mut tab.view);
            tab.view.scroll_target = previous.scroll_target;
            tab.view.search = previous.search;
            tab.view.last_click = previous.last_click;
            tab.view.ime_pos = previous.ime_pos;
        }
    }

    fn close_tab(&mut self, index: usize) {
        let previous_overlay = self.overlays.kind;
        let outcome =
            Self::request_close_tab(&mut self.tabs, &mut self.active, &mut self.overlays, index);
        self.finish_tab_close(outcome);
        if previous_overlay != self.overlays.kind
            && matches!(self.overlays.kind, OverlayKind::ConfirmCloseTab(_))
        {
            self.ctx.request_repaint();
        }
    }

    /// Apply a chrome or keyboard close request to the real tab and overlay state.
    fn request_close_tab(
        tabs: &mut Vec<TabEntry>,
        active: &mut usize,
        overlays: &mut OverlayState,
        index: usize,
    ) -> TabCloseOutcome {
        let live_tab_id = match tabs.get(index) {
            Some(TabEntry::Terminal(tab)) => tab.session.as_ref().and_then(|session| {
                if session.is_exited() {
                    return None;
                }
                let needs_confirmation =
                    profile_args_require_close_confirmation(&tab.program, &tab.profile_args)
                        || tab_close_requires_confirmation(session.child_pid().and_then(|pid| {
                            platform::interactive_shell_has_descendants(&tab.program, pid)
                        }));
                needs_confirmation.then_some(tab.id)
            }),
            _ => None,
        };
        if let Some(id) = live_tab_id {
            // A close confirmation already owns the modal; never replace its
            // target or turn this request into a window confirmation.
            if matches!(
                overlays.kind,
                OverlayKind::ConfirmClose | OverlayKind::ConfirmCloseTab(_)
            ) {
                return TabCloseOutcome::Unchanged;
            }
            overlays.close();
            overlays.kind = OverlayKind::ConfirmCloseTab(id);
            return TabCloseOutcome::Unchanged;
        }
        Self::remove_tab_from_state(tabs, active, index)
    }

    fn confirm_close_tab(
        tabs: &mut Vec<TabEntry>,
        active: &mut usize,
        overlays: &mut OverlayState,
        tab_id: u64,
    ) -> TabCloseOutcome {
        if overlays.kind != OverlayKind::ConfirmCloseTab(tab_id) {
            return TabCloseOutcome::Unchanged;
        }
        overlays.close();
        let Some(index) = tabs
            .iter()
            .position(|entry| matches!(entry, TabEntry::Terminal(tab) if tab.id == tab_id))
        else {
            return TabCloseOutcome::Unchanged;
        };
        Self::remove_tab_from_state(tabs, active, index)
    }

    fn cancel_close_tab(overlays: &mut OverlayState, tab_id: u64) -> bool {
        if overlays.kind != OverlayKind::ConfirmCloseTab(tab_id) {
            return false;
        }
        overlays.close();
        true
    }

    /// Remove one tab and keep the strip usable.
    ///
    /// Manual close and shell exit share this path. Removing the active tab
    /// selects the nearest remaining terminal or Settings tab; removing the
    /// last tab asks the host to close the window.
    fn remove_tab(&mut self, index: usize) {
        let outcome = Self::remove_tab_from_state(&mut self.tabs, &mut self.active, index);
        self.finish_tab_close(outcome);
    }

    fn remove_tab_from_state(
        tabs: &mut Vec<TabEntry>,
        active: &mut usize,
        index: usize,
    ) -> TabCloseOutcome {
        if index >= tabs.len() {
            return TabCloseOutcome::Unchanged;
        }
        if let Some(TabEntry::Terminal(tab)) = tabs.get_mut(index)
            && let Some(cancel) = tab.spawn_cancel.take()
        {
            cancel.store(true, Ordering::Release);
        }
        tabs.remove(index);
        if removal_closes_window(tabs.len()) {
            *active = 0;
            return TabCloseOutcome::Removed { close_window: true };
        }

        *active = next_active_after_close(*active, index, tabs.len());
        TabCloseOutcome::Removed {
            close_window: false,
        }
    }

    fn finish_tab_close(&mut self, outcome: TabCloseOutcome) {
        let TabCloseOutcome::Removed { close_window } = outcome else {
            return;
        };
        self.note_active_terminal();
        if close_window {
            // The host saves and exits after this pass; shutting down here
            // would break a later CancelClose.
            self.ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    /// Drop every terminal whose shell has exited, including several that
    /// exited between two frames.
    ///
    /// A profile that fails immediately is the exception: removing it used to
    /// leave no tab at all, so the window closed before Settings could be
    /// reached. Keep that tab, mark it for recovery, and let the card offer
    /// Restart/Settings/Close. A shell that exits after use is removed normally.
    fn remove_exited_tabs(&mut self) {
        let now = Instant::now();
        let mut exited = Vec::new();
        for (index, entry) in self.tabs.iter_mut().enumerate() {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            let Some(session) = &tab.session else {
                // A pending or failed spawn has no process to remove.
                continue;
            };
            if !session.is_exited() || tab.recovery {
                continue;
            }
            // ChildExit can sit behind a busy event backlog for several
            // frames. Keep the session until the bounded drain reaches it so
            // a temporarily missing status cannot create a false recovery tab.
            if exit_status_may_be_pending(session.is_exited(), !session.events().is_empty()) {
                continue;
            }
            let elapsed = now.saturating_duration_since(tab.spawned_at);
            if should_keep_exited_tab(tab, now) {
                tab.recovery = true;
                log::warn!(
                    "keeping exited {} tab for recovery (spawned {:?} ago, user acted: {}, last input: {:?} before exit, line submitted: {}, exit: {:?})",
                    tab.profile_name,
                    elapsed,
                    tab.user_acted,
                    tab.input_before_exit,
                    tab.line_submitted,
                    tab.exit_status
                );
            } else {
                log::info!(
                    "removing exited tab {index} ({}): {elapsed:?} since spawn, exit: {:?}, user acted: {}, last input: {:?} before exit, line submitted: {}",
                    tab.profile_name,
                    tab.exit_status,
                    tab.user_acted,
                    tab.input_before_exit,
                    tab.line_submitted
                );
                exited.push(index);
            }
        }
        for index in exited.into_iter().rev() {
            self.remove_tab(index);
        }
    }

    /// Restart a failed tab in place, preserving its profile and last cwd.
    ///
    /// The replacement is inserted immediately as a pending tab; a second
    /// failed spawn keeps the recovery card instead of leaving a toast-only
    /// dead end.
    fn restart_tab(&mut self, index: usize) {
        let Some(TabEntry::Terminal(tab)) = self.tabs.get(index) else {
            return;
        };
        let profile_name = tab.profile_name.clone();
        let cwd = tab.cwd.clone();
        let profile = self.profile_for(Some(&profile_name));
        if let Some(TabEntry::Terminal(old)) = self.tabs.get_mut(index)
            && let Some(cancel) = old.spawn_cancel.take()
        {
            cancel.store(true, Ordering::Release);
        }
        let candidates = spawn_candidates(
            None,
            cwd,
            self.startup_folder.clone(),
            platform::fallback_startup_dir(),
        );
        let tab = self.start_tab(&profile, candidates, None);
        let id = tab.id;
        self.tabs[index] = TabEntry::Terminal(Box::new(tab));
        self.active = index;
        self.last_terminal_id = Some(id);
    }

    fn move_tab(&mut self, from: usize, to: usize) {
        let len = self.tabs.len();
        if from >= len || to >= len || from == to {
            return;
        }
        self.active = active_after_move(self.active, from, to);
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.note_active_terminal();
    }

    fn copy_selection(&mut self) {
        let Some(text) = self.selection_text() else {
            return;
        };
        self.ctx.copy_text(text);
    }

    fn selection_text(&self) -> Option<String> {
        let text = self
            .active_terminal()?
            .session
            .as_ref()?
            .selection_to_string()?;
        let text = trim_copy(&text);
        (!text.is_empty()).then_some(text)
    }

    /// Paste clipboard text, or the temp path of a clipboard image.
    ///
    /// The clipboard is only ever read: an image paste stages a PNG under the
    /// temp directory and pastes its path, so the user's clipboard survives.
    /// Nothing is staged unless a live terminal will receive the paste.
    fn paste_clipboard(&mut self) {
        if let Some(toast) = self.paste_refusal() {
            self.overlays.set_toast(toast.to_owned());
            return;
        }
        match read_clipboard_payload() {
            Ok(Some(PastePayload::Text(text))) => {
                self.paste_text(&text);
            }
            Ok(Some(PastePayload::Image(image))) => {
                let target_tab_id = self.active_terminal().and_then(|tab| {
                    tab.session
                        .as_ref()
                        .filter(|session| !session.is_exited())
                        .map(|_| tab.id)
                });
                let Some(tab_id) = target_tab_id else {
                    self.overlays
                        .set_toast("No running terminal to paste into".to_owned());
                    return;
                };
                let tx = self.paste_encode_tx.clone();
                let waker = self.pty_waker.clone();
                let ctx = self.ctx.clone();
                if let Err(error) = std::thread::Builder::new()
                    .name("illness-paste-encode".to_owned())
                    .spawn(move || {
                        let result = encode_rgba_png(image.width, image.height, &image.rgba);
                        let _ = tx.send((tab_id, result));
                        if let Some(waker) = waker {
                            waker();
                        }
                        ctx.request_repaint();
                    })
                {
                    self.overlays
                        .set_toast(format!("Could not paste image: {error}"));
                }
            }
            Ok(Some(PastePayload::TooLarge { width, height })) => self
                .overlays
                .set_toast(paste_image_too_large(width, height)),
            Ok(None) => {}
            Err(error) => self
                .overlays
                .set_toast(format!("Clipboard unavailable: {error}")),
        }
    }

    /// Drain completed detached paste-image encodes and stage/paste them
    /// only if the original target tab is still active and live.
    fn apply_paste_encode_results(&mut self) {
        while let Ok(encoded) = self.paste_encode_rx.try_recv() {
            let paste_allowed = self.paste_refusal().is_none();
            let outcome = if paste_allowed {
                resolve_encoded_paste(&self.tabs, self.active, &mut self.paste_staging, encoded)
            } else {
                match encoded.1 {
                    Err(error) => Err(format!("Could not paste image: {error}")),
                    Ok(_) => Err("Image paste cancelled: active tab changed".to_owned()),
                }
            };
            match outcome {
                Ok(path) => {
                    // Generated names skip the drop filter: `%TEMP%` may
                    // contain a shell-hostile character.
                    self.paste_generated_paths(&[path]);
                }
                Err(toast) => self.overlays.set_toast(toast),
            }
        }
    }

    /// Whether the active tab has a running shell.
    fn has_live_session(&self) -> bool {
        self.active_terminal()
            .and_then(|tab| tab.session.as_ref())
            .is_some_and(|session| !session.is_exited())
    }

    /// Why this pass cannot paste, or `None` once the keyboard is clear.
    ///
    /// Only an open overlay refuses outright. A lingering `TextEdit` focus (a
    /// Settings field, or the palette that closed in this same pass) is handed
    /// to the terminal like a grid click does, so the palette's Paste command
    /// and a right-click after visiting Settings both work. A text field that
    /// still owns the keyboard after that transfer gets its own toast, and a
    /// field on a tab with no live shell keeps the keyboard.
    fn paste_refusal(&mut self) -> Option<&'static str> {
        match paste_gate(
            terminal_overlay_blocks_input(self.overlays.kind),
            self.ctx.text_edit_focused()
                || (self.overlays.kind == OverlayKind::Search
                    && self.overlays.search_keyboard_focused),
            self.has_live_session(),
        ) {
            PasteGate::Allowed => None,
            PasteGate::OverlayOpen => Some(PASTE_OVERLAY_TOAST),
            // Settings is a tab too: with no live shell there is nowhere for
            // the paste to go, so the field keeps the keyboard (its own
            // `lost_focus` rollback stays valid) instead of being stolen.
            PasteGate::NoLiveSession => Some(PASTE_NO_SESSION_TOAST),
            PasteGate::TextFieldOwnsKeyboard => {
                self.focus_terminal();
                self.ctx
                    .text_edit_focused()
                    .then_some(PASTE_TEXT_FIELD_TOAST)
            }
        }
    }

    /// Paste dropped paths as one space-joined paste.
    ///
    /// Returns whether the paste reached a live session. No live session or an
    /// open overlay is a toast, never a panic or a silent drop.
    fn paste_paths(&mut self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let (text, skipped) = dropped_paths_text(paths);
        self.paste_quoted_paths(text, skipped)
    }

    /// Paste paths this process generated, using the same shell-safe quoting
    /// rules as dropped paths.
    fn paste_generated_paths(&mut self, paths: &[PathBuf]) -> bool {
        let (text, skipped) = staged_paths_text(paths);
        self.paste_quoted_paths(text, skipped)
    }

    /// Write already-quoted paths, toasting any that the filter skipped.
    fn paste_quoted_paths(&mut self, text: String, skipped: usize) -> bool {
        if let Some(toast) = self.paste_refusal() {
            self.overlays.set_toast(toast.to_owned());
            return false;
        }
        if skipped > 0 {
            self.overlays.set_toast(format!(
                "Skipped {skipped} path(s) that cannot be quoted for the shell"
            ));
        }
        if text.is_empty() {
            return false;
        }
        self.focus_terminal();
        self.paste_text(&text)
    }

    /// Write `text` to the active terminal through its bracketed-paste mode.
    fn paste_text(&mut self, text: &str) -> bool {
        if let Some(toast) = self.paste_refusal() {
            self.overlays.set_toast(toast.to_owned());
            return false;
        }
        let target = self.active_terminal().and_then(|tab| {
            tab.session
                .as_ref()
                .filter(|session| !session.is_exited())
                .map(|session| (tab.id, session.term_modes().bracketed_paste))
        });
        let Some((tab_id, bracketed)) = target else {
            self.overlays
                .set_toast("No running terminal to paste into".to_owned());
            return false;
        };
        if needs_paste_confirmation(text, bracketed, self.config.warn_multiline_paste) {
            self.overlays
                .open_paste_confirmation(tab_id, text.to_owned());
            self.ctx.request_repaint();
            return false;
        }
        if let Some(tab) = self.active_terminal_mut()
            && tab
                .session
                .as_ref()
                .is_some_and(|session| !session.is_exited())
        {
            write_formatted_paste(tab, text, bracketed);
        }
        true
    }

    fn confirm_pending_paste(&mut self) {
        let outcome =
            Self::confirm_pending_paste_state(&mut self.tabs, self.active, &mut self.overlays);
        if !outcome {
            self.overlays
                .set_toast("Paste cancelled: active tab changed".to_owned());
        }
        self.ctx.request_repaint();
    }

    fn confirm_pending_paste_state(
        tabs: &mut [TabEntry],
        active: usize,
        overlays: &mut OverlayState,
    ) -> bool {
        let Some(pending) = overlays.pending_paste.take() else {
            overlays.close();
            return false;
        };
        overlays.close();
        let Some(TabEntry::Terminal(tab)) = tabs.get_mut(active) else {
            return false;
        };
        if tab.id != pending.tab_id {
            return false;
        }
        let Some(bracketed) = tab
            .session
            .as_ref()
            .filter(|session| !session.is_exited())
            .map(|session| session.term_modes().bracketed_paste)
        else {
            return false;
        };
        write_formatted_paste(tab, &pending.text, bracketed)
    }

    /// Give the terminal the keyboard without a widget round trip.
    ///
    /// Terminal bytes are gated on a focused *text edit*, not on widget focus,
    /// so releasing any focused widget (an overlay field, the tab dropdown) is
    /// what makes the next keystroke and paste land in the shell.
    fn focus_terminal(&mut self) {
        self.chrome.dropdown_open = false;
        self.ctx.memory_mut(|memory| {
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
        });
        self.ctx.request_repaint();
    }

    fn open_link(&mut self, url: &str) {
        let Some(url) = Self::supported_web_link(url) else {
            self.overlays
                .set_toast("Cannot open link: only valid HTTP and HTTPS links are supported");
            return;
        };
        if let Err(error) = open::that_detached(url.as_str()) {
            self.overlays
                .set_toast(format!("Could not open link: {error}"));
        }
    }

    fn supported_web_link(target: &str) -> Option<url::Url> {
        let url = url::Url::parse(target).ok()?;
        matches!(url.scheme(), "http" | "https")
            .then_some(url)
            .filter(|url| url.host_str().is_some())
    }

    fn reject_search(&mut self, query: String, case_sensitive: bool, regex: bool, error: String) {
        let repeated = self
            .last_search
            .as_ref()
            .is_some_and(|last| last.invalid && last.matches(&query, case_sensitive, regex));
        if let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(self.active) {
            tab.view.search = Some(invalid_search_state(
                query.clone(),
                case_sensitive,
                regex,
                error.clone(),
            ));
        }
        self.last_search = Some(LastSearch {
            query,
            case_sensitive,
            regex,
            active: None,
            invalid: true,
        });
        self.overlays.search_index = Some((0, 0));
        if !repeated {
            self.overlays.set_toast(format!("Invalid regex: {error}"));
        }
    }

    fn run_search(&mut self, request: SearchRequest) {
        let query = request.query;
        if query.is_empty() {
            self.overlays.search_index = None;
            self.last_search = None;
            if let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(self.active) {
                tab.view.search = None;
            }
            return;
        }

        let search = match SearchSpec::new(&query, request.case_sensitive, request.regex) {
            Ok(search) => search,
            Err(error) => {
                self.reject_search(query, request.case_sensitive, request.regex, error);
                return;
            }
        };
        let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(self.active) else {
            self.overlays.search_index = Some((0, 0));
            return;
        };
        let Some(session) = tab.session.as_ref() else {
            self.overlays.search_index = Some((0, 0));
            return;
        };
        let snapshot = session.snapshot();
        let repeated = self.last_search.as_ref().is_some_and(|last| {
            !last.invalid && last.matches(&query, request.case_sensitive, request.regex)
        });
        let after = if repeated {
            self.last_search.as_ref().and_then(|last| {
                search_origin(last.active.map(|hit| (hit.start, hit.end)), request.forward)
            })
        } else {
            None
        };
        let summary = session.search_summary(&search, request.forward, after);
        if summary.hit.is_none() {
            self.overlays
                .set_toast(format!("No matches for \"{query}\""));
        }

        tab.view.search = Some(search_state(
            query.clone(),
            request.case_sensitive,
            request.regex,
            summary.hit,
        ));
        self.overlays.search_index = Some((summary.index, summary.total));
        self.last_search = Some(LastSearch {
            query: query.clone(),
            case_sensitive: request.case_sensitive,
            regex: request.regex,
            active: summary.hit,
            invalid: false,
        });
        self.live_search_cache = Some(LiveSearchCache {
            tab_id: tab.id,
            session_id: session.id(),
            generation: session.content_generation(),
            query,
            case_sensitive: request.case_sensitive,
            regex: request.regex,
            compiled: Ok(search),
        });

        if let Some(hit) = summary.hit {
            let _ = tab.view.reveal_search_hit(session, &snapshot, hit);
        }
    }

    /// Mirrors the search bar's live query into the active terminal view so
    /// highlights and the match count update while typing without recompiling
    /// regexes or locking `Term` on unchanged frames.
    fn sync_live_search(&mut self) {
        if self.overlays.kind != OverlayKind::Search {
            self.overlays.search_index = None;
            self.last_search = None;
            self.live_search_cache = None;
            if let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(self.active)
                && tab.view.search.is_some()
            {
                tab.view.search = None;
            }
            return;
        }

        let query = self.overlays.search.clone();
        let case_sensitive = self.overlays.case_sensitive;
        let regex = self.overlays.regex;
        if query.is_empty() {
            self.overlays.search_index = None;
            self.last_search = None;
            self.live_search_cache = None;
            if let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(self.active) {
                tab.view.search = None;
            }
            return;
        }

        if self
            .last_search
            .as_ref()
            .is_some_and(|last| !last.matches(&query, case_sensitive, regex))
        {
            // Once the effective input changes, recreating an older string
            // later must not resurrect its previous anchor either.
            self.last_search = None;
        }

        let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(self.active) else {
            self.overlays.search_index = Some((0, 0));
            return;
        };
        let Some(session) = tab.session.as_ref() else {
            self.overlays.search_index = Some((0, 0));
            return;
        };
        let tab_id = tab.id;
        let session_id = session.id();
        let generation = session.content_generation();

        let cache_hit = self.live_search_cache.as_ref().is_some_and(|cache| {
            cache.tab_id == tab_id
                && cache.session_id == session_id
                && cache.generation == generation
                && cache.same_query(&query, case_sensitive, regex)
        });
        if cache_hit {
            return;
        }

        let compiled = match self
            .live_search_cache
            .as_ref()
            .filter(|cache| cache.same_query(&query, case_sensitive, regex))
        {
            Some(cache) => cache.compiled.clone(),
            None => SearchSpec::new(&query, case_sensitive, regex),
        };
        let search = match &compiled {
            Ok(search) => search,
            Err(error) => {
                let error = error.clone();
                self.live_search_cache = Some(LiveSearchCache {
                    tab_id,
                    session_id,
                    generation,
                    query: query.clone(),
                    case_sensitive,
                    regex,
                    compiled,
                });
                self.reject_search(query, case_sensitive, regex, error);
                return;
            }
        };
        let count = session.count_matches(search);
        self.live_search_cache = Some(LiveSearchCache {
            tab_id,
            session_id,
            generation,
            query: query.clone(),
            case_sensitive,
            regex,
            compiled,
        });
        let same_search = self
            .last_search
            .as_ref()
            .filter(|last| !last.invalid && last.matches(&query, case_sensitive, regex));
        let active = same_search.and_then(|last| last.active);
        tab.view.search = Some(search_state(query, case_sensitive, regex, active));
        let current = if count == 0 {
            0
        } else {
            match self.overlays.search_index {
                Some((current, total))
                    if same_search.is_some() && total == count && current >= 1 =>
                {
                    current.min(count)
                }
                _ => 1,
            }
        };
        self.overlays.search_index = Some((current, count));
    }

    fn handle_action(&mut self, action: Action) {
        match action {
            Action::NewTab(profile) => {
                log::debug!("new-tab action profile={profile:?}");
                self.open_tab(profile.as_deref());
            }
            Action::CloseTab(index) => {
                log::debug!("close-tab action index={index}");
                self.close_tab(index);
            }
            Action::ActivateTab(index) => {
                if index < self.tabs.len() {
                    self.active = index;
                    self.note_active_terminal();
                }
            }
            Action::MoveTab(from, to) => self.move_tab(from, to),
            Action::OpenPalette => {
                self.chrome.dropdown_open = false;
                self.overlays.kind = OverlayKind::Palette;
            }
            Action::OpenSearch => {
                self.chrome.dropdown_open = false;
                // The Find chord is gated by `settings_active`; the menu item
                // bypasses that gate, so apply the same rule here. Searching a
                // non-terminal tab would show 0/0 and steal focus from its
                // inputs.
                if self.active_terminal().is_some() {
                    self.overlays.open_search();
                }
            }
            Action::OpenSettings => {
                self.open_settings();
            }
            Action::Minimize => self.ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
            Action::Maximize => {
                let maximized = self
                    .ctx
                    .input(|input| input.viewport().maximized.unwrap_or(false));
                self.ctx
                    .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            }
            Action::CloseWindow => {
                log::debug!("close-window action");
                // The titlebar button must ask the same question as the OS
                // close frame instead of bypassing it.
                if self.would_confirm_close() {
                    self.open_close_confirmation();
                } else {
                    // Let the host run the pass, collect the Close command and
                    // save/exit afterwards so a CancelClose can still win.
                    self.ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
            Action::ConfirmCloseWindow => {
                log::debug!("close-window confirmed");
                self.close_confirmed = true;
                self.overlays.close();
                self.ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Action::CancelCloseWindow => {
                log::debug!("close-window cancelled");
                self.dismiss_close_confirmation();
            }
            Action::ConfirmCloseTab(tab_id) => {
                log::debug!("close-tab confirmation id={tab_id}");
                let outcome = Self::confirm_close_tab(
                    &mut self.tabs,
                    &mut self.active,
                    &mut self.overlays,
                    tab_id,
                );
                self.finish_tab_close(outcome);
            }
            Action::CancelCloseTab(tab_id) => {
                log::debug!("close-tab cancellation id={tab_id}");
                Self::cancel_close_tab(&mut self.overlays, tab_id);
            }
            Action::ConfirmPaste => {
                log::debug!("paste confirmation accepted");
                self.confirm_pending_paste();
            }
            Action::ConfigChanged => self.reapply_config(),
            Action::ToggleMaterial => {
                let chosen = next_material(self.config.material);
                choose_material(
                    &mut self.config.material,
                    &mut self.material_fallback,
                    chosen,
                );
                self.material_retry.reset();
                // The next pass applies the material and then syncs the
                // backdrop once, before painting, so a toggle never uploads or
                // drops a texture for the superseded material.
                self.pending_material = true;
                self.ctx.request_repaint();
                self.persist();
            }
            // Clearing modes goes through the session so the shell stops
            // receiving CSI-u reports for Ctrl+C after a TUI dies. The feed pops
            // the whole kitty stack and clears mouse/focus reporting plus DEC 2031,
            // while shell-owned modes (alt screen, bracketed paste) stay.
            Action::ResetTerminal => {
                let reset = self
                    .active_terminal()
                    .and_then(|tab| tab.session.as_ref())
                    .map(|session| session.reset_terminal());
                self.ctx.request_repaint();
                self.overlays
                    .set_toast(reset_terminal_toast(reset).to_owned());
            }
            Action::Copy => self.copy_selection(),
            Action::Paste => self.paste_clipboard(),
            Action::Search(request) => self.run_search(request),
        }
    }

    fn handle_terminal_action(&mut self, action: TerminalAction) {
        match action {
            TerminalAction::Copy(text) => self.ctx.copy_text(trim_copy(&text)),
            TerminalAction::Paste => self.paste_clipboard(),
            TerminalAction::OpenLink(url) => self.open_link(&url),
            TerminalAction::RequestSearch => self.overlays.open_search(),
            TerminalAction::Bell => self.flash_bell(),
        }
    }

    fn flash_bell(&mut self) {
        self.overlays.set_toast("Terminal bell");
        let now = self.ctx.input(|input| input.time);
        self.bell_flash_until = now + BELL_FLASH_SECS;
        self.ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn drain_events(&mut self) {
        let ctx = self.ctx.clone();
        let theme = self.theme;
        let active_index = self.active;
        let window_focused = self.window_focused;
        let mut bell = false;
        let mut blocked_osc52 = false;

        for (index, entry) in self.tabs.iter_mut().enumerate() {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            let Some(session) = tab.session.as_mut() else {
                continue;
            };
            let is_active_focused = window_focused && index == active_index;
            // The session borrow lives for the whole drain, so the exit instant
            // and status are collected and applied to the tab afterwards.
            let mut exit_event: Option<(Instant, Option<i32>)> = None;
            let events = session.events().clone();
            let has_more = drain_event_batch(&events, SESSION_EVENT_DRAIN_BUDGET, |event| {
                match event {
                    SessionEvent::Title(title) => {
                        tab.title = display_title(&title, &tab.profile_name);
                    }
                    SessionEvent::ResetTitle => tab.title = tab.profile_name.clone(),
                    SessionEvent::Bell => bell = true,
                    SessionEvent::ClipboardStore(text) => {
                        if !is_active_focused {
                            return;
                        }
                        if text.len() > MAX_OSC52_BYTES {
                            blocked_osc52 = true;
                            return;
                        }
                        ctx.copy_text(text);
                    }
                    SessionEvent::PtyWrite(bytes) => session.write(&bytes),
                    SessionEvent::ColorRequest(index, format) => {
                        let dynamic = session.dynamic_color(index);
                        session
                            .write(color_response(index, theme, dynamic, Some(&format)).as_bytes());
                    }
                    SessionEvent::TextAreaSizeRequest(format) => {
                        // Alacritty builds the reply; `CSI 14 t` must report pixels, and the
                        // closure is the only place that knows the requested format.
                        let reply = format(session.window_size());
                        session.write(reply.as_bytes());
                    }
                    // `is_exited` is set before the event is sent; the tab is
                    // handled in `sync_tabs`, so only the status and the input
                    // age are recorded. The age is measured at the instant the
                    // exit is observed, so a slow teardown or a delayed frame
                    // cannot age deliberate input past `RECENT_INPUT_WINDOW`.
                    SessionEvent::ChildExit(status) => {
                        log::info!("terminal session reported child exit with status {status}");
                        exit_event.get_or_insert((Instant::now(), Some(status)));
                    }
                    // A missing status is a race, but the input age is still
                    // measured now.
                    SessionEvent::Exit => {
                        exit_event.get_or_insert((Instant::now(), None));
                    }
                    SessionEvent::CursorBlinkingChange | SessionEvent::MouseCursorDirty => {}
                }
            });
            if has_more {
                ctx.request_repaint();
            }
            if let Some((at, status)) = exit_event {
                note_child_exit(tab, status, at);
            } else if tab.exit_status.is_none()
                && session.is_exited()
                && !has_more
                && let Some(status) = session.exit_status()
            {
                note_child_exit(tab, status, Instant::now());
            }
        }

        if bell {
            self.flash_bell();
        }
        if blocked_osc52 {
            self.overlays
                .set_toast("Blocked oversized clipboard write from terminal");
        }
    }

    fn sync_tabs(&mut self) {
        for entry in &mut self.tabs {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            if let Some(title) = tab.session.as_ref().and_then(Session::title) {
                tab.title = display_title(&title, &tab.profile_name);
            }
        }
        self.remove_exited_tabs();
    }

    /// Send focus in/out reports when the window focus or active tab changes,
    /// but only to sessions that enabled DECSET 1004.
    fn sync_focus(&mut self) {
        let active = self.active_terminal_index();
        let window_focused = self.window_focused;
        for (index, entry) in self.tabs.iter_mut().enumerate() {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            let Some(session) = tab.session.as_ref() else {
                tab.focus_reported = false;
                continue;
            };
            let desired = window_focused && Some(index) == active;
            if !session.focus_reporting() {
                tab.focus_reported = false;
                continue;
            }
            if tab.focus_reported != desired {
                session.write(if desired { FOCUS_IN } else { FOCUS_OUT });
                tab.focus_reported = desired;
            }
        }
    }

    /// Tell every live session the current light/dark mode when it changed.
    ///
    /// Runs once per frame: a session that attached this frame gets the scheme
    /// once, a theme switch reaches every tab, and `reported_scheme` makes the
    /// repeat a no-op. A tab whose child has not enabled DEC mode 2031 keeps
    /// `reported_scheme` cleared, so enabling it later still gets a report. The
    /// cache key includes the mode's generation, so a disable plus re-enable in
    /// one frame also reports. Exited and recovery tabs are skipped: their PTY
    /// cannot take the report, and retrying every frame only spams warnings.
    fn sync_color_scheme(&mut self) {
        let dark = scheme_is_dark(self.theme.bg);
        for entry in &mut self.tabs {
            let TabEntry::Terminal(tab) = entry else {
                continue;
            };
            let Some(session) = tab.session.as_ref() else {
                tab.reported_scheme = None;
                continue;
            };
            session.set_color_scheme_flag(dark);
            if tab.recovery || session.is_exited() || !session.color_scheme_reporting() {
                // Clearing also lets a restarted tab report again.
                tab.reported_scheme = None;
                continue;
            }
            let generation = session.color_scheme_generation();
            // Record the report only when the bytes actually reached the PTY: a child
            // that enabled DEC 2031 between the check above and this write must still
            // receive the report on a later frame.
            if scheme_report_due(tab.reported_scheme, generation, dark)
                && session.set_color_scheme(dark)
            {
                tab.reported_scheme = Some((generation, dark));
            }
        }
    }

    fn clamp_active(&mut self) {
        if self.tabs.is_empty() {
            self.active = 0;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.note_active_terminal();
    }

    fn tab_infos(&self) -> Vec<TabInfo> {
        self.tabs
            .iter()
            .map(|entry| match entry {
                TabEntry::Terminal(tab) => TabInfo {
                    id: tab.id,
                    title: tab.title.clone(),
                    profile: tab.profile_name.clone(),
                    accent: tab.accent,
                },
                TabEntry::Settings => TabInfo {
                    // Settings has no terminal id. Keep one stable sentinel so
                    // it can still be dragged and identity-checked.
                    id: u64::MAX,
                    title: "Settings".to_string(),
                    profile: "Settings".to_string(),
                    accent: self.theme.accent,
                },
            })
            .collect()
    }

    fn update_window_title(&mut self, ctx: &egui::Context) {
        let title = match self.tabs.get(self.active) {
            Some(TabEntry::Terminal(tab)) => Some(tab.title.as_str()),
            Some(TabEntry::Settings) => Some("Settings"),
            None => None,
        };
        let desired = window_title_for(title);
        if desired != self.window_title {
            self.window_title = desired.clone();
            ctx.send_viewport_cmd(ViewportCommand::Title(desired));
        }
    }

    fn handle_zoom_wheel(&mut self, ctx: &egui::Context) {
        let notches = ctx.input(|input| {
            input.events.iter().fold(0.0_f32, |sum, event| match event {
                Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } if modifiers.ctrl || modifiers.command => {
                    sum + match unit {
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Point => delta.y / 50.0,
                        egui::MouseWheelUnit::Page => delta.y,
                    }
                }
                _ => sum,
            })
        });

        if let Some(direction) = wheel_zoom_direction(notches) {
            self.set_font_size(self.config.font_size + direction);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, composing: bool) -> bool {
        // Consume every matching press, repeats included: a held shortcut must
        // not fall through and reach the shell as a control key.
        let Some(shortcuts) = ctx.input_mut(|input| {
            take_shortcuts(&mut input.events, &self.config.keybindings, composing)
        }) else {
            return false;
        };

        // A consumed repeat still changes no model, but its key event was
        // removed and the terminal/chrome must observe a consistent frame.
        ctx.request_repaint();
        for shortcut in shortcuts {
            self.execute_shortcut(shortcut);
        }
        // During composition, the removed chords must not block an IME Commit
        // sharing this frame. In all other frames a consumed chord also gates
        // its associated text from the terminal.
        !composing
    }

    fn execute_shortcut(&mut self, shortcut: Shortcut) {
        match shortcut {
            Shortcut::NewTab => self.open_tab(None),
            Shortcut::CloseTab => self.close_tab(self.active),
            Shortcut::NextTab => self.cycle_tab(1),
            Shortcut::PrevTab => self.cycle_tab(-1),
            Shortcut::SelectTab(index) => {
                if index < self.tabs.len() {
                    self.active = index;
                    self.note_active_terminal();
                }
            }
            Shortcut::Palette => {
                self.chrome.dropdown_open = false;
                self.overlays.kind = OverlayKind::Palette;
            }
            Shortcut::Search => {
                self.chrome.dropdown_open = false;
                self.overlays.open_search();
            }
            Shortcut::Settings => self.toggle_settings(),
            Shortcut::ZoomIn => self.set_font_size(self.config.font_size + 1.0),
            Shortcut::ZoomOut => self.set_font_size(self.config.font_size - 1.0),
            Shortcut::ZoomReset => self.set_font_size(DEFAULT_FONT_SIZE),
            Shortcut::Copy => self.copy_selection(),
            Shortcut::Paste => self.paste_clipboard(),
        }
    }

    fn cycle_tab(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            return;
        }
        let len = self.tabs.len() as isize;
        self.active = (self.active as isize + delta).rem_euclid(len) as usize;
        self.note_active_terminal();
    }
}

fn drain_event_batch<T>(
    events: &crossbeam_channel::Receiver<T>,
    budget: usize,
    mut handle: impl FnMut(T),
) -> bool {
    for _ in 0..budget {
        match events.try_recv() {
            Ok(event) => handle(event),
            Err(_) => return false,
        }
    }
    !events.is_empty()
}

fn exit_status_may_be_pending(session_exited: bool, events_pending: bool) -> bool {
    session_exited && events_pending
}

impl IllnessApp {
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Read this frame's drops first: egui clears `raw` after the pass, and
        // a dropped path is only available on the frame it arrives.
        let dropped_paths: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        });
        let hovered_files = ctx.input(|input| input.raw.hovered_files.len());
        // Stale owner directories are removed only when their exclusive OS
        // lock can be acquired and their marker matches the directory token.
        // Keep the scan bounded and let the first frame paint before it runs.
        if self.paste_prune_frames > 0 {
            self.paste_prune_frames -= 1;
            if self.paste_prune_frames == 0 {
                let _ = std::thread::Builder::new()
                    .name("illness-paste-prune".to_owned())
                    .spawn(|| {
                        let pruned =
                            prune_stale_paste_images(&std::env::temp_dir(), PASTE_PRUNE_SCAN_LIMIT);
                        if pruned > 0 {
                            log::info!("pruned {pruned} stale paste image(s)");
                        }
                    });
            }
        }
        if let Some(toast) = hover_toast(&mut self.hovered_files_seen, hovered_files) {
            self.overlays.set_toast(toast);
        }
        // Attach completed spawns before reading this frame's input: buffered
        // pre-attach keys are written first, and chrome/overlay activity is
        // never counted as shell use.
        self.apply_spawn_results();
        self.apply_paste_encode_results();
        self.expire_stalled_spawns();
        // Apply a requested material change before building any shape. The
        // platform call, design tokens, backdrop drop/upload and clear colour
        // then describe one material for the whole pass.
        if self.pending_material {
            self.pending_material = false;
            let previous = self.applied_material;
            let window = Arc::clone(&self.window);
            self.apply_material_to(window.as_ref());
            self.sync_backdrop_for_material(previous);
        }
        self.poll_backdrop_warm();
        self.maybe_retry_backdrop_warm();
        self.maybe_revalidate_backdrop();
        self.maybe_retry_material();

        let ppp = ctx.pixels_per_point();
        if (ppp - self.applied_ppp).abs() > f32::EPSILON {
            self.atlas.set_size(&ctx, self.config.font_size, ppp);
            // Snapped UI sizes are physical-pixel multiples, so a move to a
            // different monitor scale must rebuild the style too.
            design::install(&ctx, self.theme, self.surface_material(), ppp);
            // `design::install` snaps its private token copy; the painters here
            // read `self.tokens`, so it must be snapped with the same ppp.
            self.tokens = tokens_for(self.theme, ppp);
            if let Some(gpu) = &self.gpu_text {
                gpu.reset();
            }
            self.applied_ppp = ppp;
            ctx.request_repaint();
        }

        ui.spacing_mut().item_spacing = Vec2::ZERO;

        // Acrylic blurs the actual windows behind this one; painting the
        // desktop wallpaper here would hide that. Image backgrounds still
        // draw, because the user explicitly chose them.
        let surface_material = self.surface_material();
        if paints_backdrop(surface_material, self.config.background)
            && let Some(backdrop) = &self.backdrop
        {
            let screen = ui.max_rect();
            ui.painter().image(
                backdrop.texture.id(),
                screen,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            let tint = backdrop::tint_alpha(surface_material, self.config.background_opacity);
            ui.painter().rect_filled(
                screen,
                0.0,
                Color32::from_rgba_unmultiplied(
                    self.theme.bg.r,
                    self.theme.bg.g,
                    self.theme.bg.b,
                    tint,
                ),
            );
        }

        self.drain_events();
        self.sync_tabs();
        self.clamp_active();
        if !dropped_paths.is_empty() {
            // The drag ended, so the next hover is a new 0→N edge.
            self.hovered_files_seen = 0;
            self.paste_paths(&dropped_paths);
        }
        self.sync_live_search();
        let focused = ctx
            .input(|input| input.viewport().focused)
            .unwrap_or(self.window_focused);
        if focused
            && !self.window_focused
            && focus_revalidation_due(self.backdrop_revalidated_at, Instant::now())
        {
            // Re-check a replaced image or a Windows slideshow wallpaper as
            // soon as the user returns; the stat/decode stays off-thread. The
            // floor debounces alt-tab spam.
            self.revalidate_backdrop_now(Instant::now());
        }
        self.window_focused = focused;
        // The IME candidate window is anchored at the hovered cell, so a gated
        // grid hover must repaint while a preedit is open.
        let was_composing = self.ime_preedit;
        let preedit_open =
            ctx.input(|input| ime_preedit_active(was_composing, &input.events, focused));
        self.ime_preedit = preedit_open;
        let ime_chords_blocked =
            ctx.input(|input| ime_shortcuts_blocked(was_composing, &input.events));
        self.update_window_title(&ctx);

        let tab_infos = self.tab_infos();
        // Publish the guard decision for the host before handling this frame's
        // close request. The host reads it when the window is minimized or
        // hidden and therefore cannot present the card itself.
        self.close_guarded
            .store(self.would_confirm_close(), Ordering::Relaxed);
        // Runs before the overlay pass so the card paints this same frame and
        // `overlay_open` already sees it.
        self.handle_close_request(&ctx);
        self.chrome.dropdown_shortcuts = chrome::DropdownShortcuts {
            settings: self
                .config
                .keybindings
                .get("settings")
                .map(|c| format_display_chord(c))
                .unwrap_or_default(),
            palette: self
                .config
                .keybindings
                .get("palette")
                .map(|c| format_display_chord(c))
                .unwrap_or_default(),
            search: self
                .config
                .keybindings
                .get("search")
                .map(|c| format_display_chord(c))
                .unwrap_or_default(),
        };
        let mut actions = chrome::show(
            &ctx,
            &mut self.chrome,
            &self.tokens,
            &tab_infos,
            &self.profiles,
            self.active,
            surface_material,
        );

        // The profile dropdown is mouse-driven chrome, not an egui overlay. A
        // keystroke that the shell would receive dismisses it *before* the
        // keyboard gate reads `overlay_open`, so the same keystroke still lands
        // in the shell. `typed` reads this frame's raw events, after chrome's
        // own Escape consumption, and the frame that opens the menu has no
        // typed event, so it cannot dismiss itself immediately.
        let typed = ctx.input(|input| input.events.iter().any(is_terminal_input_event));
        let focus_lost = !focused;
        if chrome::dropdown_should_close(self.chrome.dropdown_open, typed, false, focus_lost) {
            self.chrome.dropdown_open = false;
        }
        let overlay_kind_open = !matches!(self.overlays.kind, OverlayKind::None);
        // The dropdown is no longer part of the keyboard gate: it has just been
        // dismissed by the keystroke that is about to be forwarded.
        let overlay_open = overlay_kind_open;
        // Shortcuts yield to real text entry only. `egui_wants_keyboard_input()`
        // is true whenever *any* widget holds focus — including the terminal
        // grid, which focuses itself on click — so it would disable every
        // shortcut for the rest of the session. See `shortcuts_allowed`.
        let text_edit_focused = ctx.text_edit_focused();
        // Search is a floating, non-modal bar. It owns the keyboard while its
        // TextEdit is focused; after a grid click, terminal input and shortcuts
        // are available even though the bar remains visible.
        let search_keyboard_focused = self.overlays.search_keyboard_focused;
        let keyboard_overlay_open = overlay_blocks_shortcuts(
            self.overlays.kind,
            text_edit_focused,
            search_keyboard_focused,
        );
        let terminal_overlay_blocked = terminal_overlay_blocks_input(self.overlays.kind);
        let terminal_text_edit_focused = text_edit_focused
            || (self.overlays.kind == OverlayKind::Search && search_keyboard_focused);
        route_clipboard_to_text_fields(&ctx);
        // Ctrl+, is the escape path from the Settings tab as well as its
        // entry shortcut. Consume it before the usual text-field gate so the
        // Settings editor cannot trap the user there.
        let settings_shortcut = if keyboard_overlay_open {
            None
        } else {
            ctx.input_mut(|input| {
                take_settings_shortcut(
                    &mut input.events,
                    &self.config.keybindings,
                    ime_chords_blocked,
                )
            })
        };
        let mut shortcut_used = settings_shortcut.is_some();
        if settings_shortcut.is_some() {
            ctx.request_repaint();
        }
        if settings_shortcut == Some(true) {
            self.toggle_settings();
            self.update_window_title(&ctx);
        }
        let settings_active = matches!(self.tabs.get(self.active), Some(TabEntry::Settings));
        if shortcuts_gate(&ctx, keyboard_overlay_open, settings_active) {
            shortcut_used |= self.handle_shortcuts(&ctx, ime_chords_blocked);
            self.handle_zoom_wheel(&ctx);
        }

        // Terminal input invariant: keyboard/text/IME/paste bytes are written
        // to the PTY here, before this frame builds a snapshot or composites
        // anything, so a keystroke never waits on paint work. Because the grid
        // panel below reads the same frame's events, they must not be encoded
        // a second time per frame; `TerminalView::show` must not encode input
        // again.
        // The gate is `terminal_input_allowed`, which blocks only a real text
        // edit: the grid requests focus when clicked, so widget focus is not
        // "someone else owns the keyboard" here.
        if let Some(TabEntry::Terminal(tab)) = self.tabs.get_mut(self.active)
            && let Some(session) = &tab.session
            && terminal_input_allowed(
                terminal_overlay_blocked,
                shortcut_used,
                session.is_exited(),
                terminal_text_edit_focused,
            )
        {
            // Idle frames (no key/text/IME/paste event) must not clone the
            // event vector or take the terminal lock just to learn that.
            let events = ctx.input(|input| {
                input
                    .events
                    .iter()
                    .any(is_terminal_input_event)
                    .then(|| input.events.clone())
            });
            if let Some(events) = events {
                let modifiers = ctx.input(|input| input.modifiers);
                // The shared action reads modes from the live session so this
                // frame's DECCKM / bracketed-paste transition applies already.
                write_encoded_input(tab, &events, modifiers, self.config.shift_enter_newline);
            }
        }

        let titlebar_height = if self.tokens.titlebar_h > 0.0 {
            self.tokens.titlebar_h
        } else {
            40.0
        };
        let _ = ui.allocate_exact_size(vec2(ui.available_width(), titlebar_height), Sense::hover());

        let frame_now = ctx.input(|input| input.time);
        let mut terminal_actions = Vec::new();
        let mut terminal_rect = None;
        let mut grid_inert = None;
        let mut grid_scrollbar = None;
        let mut grid_geometry = None;
        let mut grid_motion = false;
        // The active tab paints a recovery card over its grid, so the grid's
        // hover does not describe the pointer.
        let mut grid_recovery = false;
        let mut right_click_paste = false;
        let mut primary_grid_click = false;
        let mut recovery_action = None;
        let mut starting_action = None;
        let mut settings_outcome = overlays::SettingsOutcome::default();

        if settings_active {
            let backdrop_present = self.backdrop.is_some();
            let tokens = &self.tokens;
            let theme = self.theme;
            let config = &mut self.config;
            let overlay_state = &mut self.overlays;
            let material_fallback = self.material_fallback;
            egui::CentralPanel::no_frame().show(ui, |ui| {
                settings_outcome = overlays::show_settings_panel(
                    ui,
                    tokens,
                    theme,
                    config,
                    overlay_state,
                    backdrop_present,
                    material_fallback,
                );
            });
        } else {
            let active = self.active;
            let config = &self.config;
            let tokens = &self.tokens;
            let theme = self.theme;
            let atlas = &mut self.atlas;
            let tabs = &mut self.tabs;
            let gpu_text = self.gpu_text.as_ref();

            egui::CentralPanel::no_frame().show(ui, |ui| {
                let Some(TabEntry::Terminal(tab)) = tabs.get_mut(active) else {
                    // The host closes the window when the last tab is
                    // removed; paint only the material surface for this pass.
                    ui.painter().rect_filled(
                        ui.available_rect_before_wrap(),
                        0.0,
                        placeholder_fill(tokens, surface_material),
                    );
                    return;
                };
                grid_recovery = tab.recovery;

                if let Some(frame) = draw_active_terminal_grid(
                    ui,
                    tab,
                    TerminalGridStyle {
                        theme,
                        config,
                        tokens,
                        material: surface_material,
                    },
                    atlas,
                    gpu_text,
                ) {
                    terminal_rect = Some(frame.response.response.rect);
                    primary_grid_click |= frame.primary_click;
                    grid_inert = Some(frame.inert);
                    grid_scrollbar = frame.scrollbar;
                    grid_geometry = Some(frame.geometry);
                    grid_motion = frame.motion;
                    terminal_actions = frame.response.actions;
                    right_click_paste |= frame.right_click_paste;
                } else {
                    // Pending spawns and failed spawns have no grid yet. Keep a
                    // material-aware surface (translucent under Mica/Acrylic)
                    // instead of an opaque block over the native backdrop.
                    let rect = ui.available_rect_before_wrap();
                    ui.painter()
                        .rect_filled(rect, 0.0, placeholder_fill(tokens, surface_material));
                    terminal_rect = Some(rect);
                    if !tab.recovery {
                        let elapsed = Instant::now().saturating_duration_since(tab.spawned_at);
                        if elapsed >= SPAWN_STARTING_CARD_DELAY {
                            starting_action = show_starting_card(
                                ui.ctx(),
                                tokens,
                                tab.id,
                                &tab.profile_name,
                                elapsed,
                            )
                            .map(|action| (tab.id, action));
                        }
                        if !keyboard_overlay_open && !shortcut_used {
                            buffer_pending_input(ui, &mut tab.pending_input);
                        }
                        let wait_until = if elapsed < SPAWN_STARTING_CARD_DELAY {
                            SPAWN_STARTING_CARD_DELAY - elapsed
                        } else {
                            SPAWN_START_DEADLINE.saturating_sub(elapsed)
                        };
                        if !wait_until.is_zero() {
                            ui.ctx().request_repaint_after(wait_until);
                        }
                    }
                }
                if tab.recovery {
                    recovery_action = show_recovery_card(
                        ui.ctx(),
                        tokens,
                        tab.id,
                        &tab.profile_name,
                        &tab.title,
                        tab.error.as_deref(),
                        tab.exit_status,
                    )
                    .map(|action| (tab.id, action));
                }
            });
        }

        // Record which pixels the pointer can affect, as painted this pass: a
        // bare grid cell repaints nothing, everything else (chrome, the
        // scrollbar strip, cards, settings) may. A held button is a selection
        // or scrollbar drag and always repaints.
        self.pointer_inert = recorded_inert(grid_inert, grid_recovery);
        self.pointer_motion = recorded_motion(grid_motion, self.window_focused);
        self.grid_geometry = grid_geometry;
        self.scrollbar_band = recorded_inert(grid_scrollbar, grid_recovery);
        self.pointer_down = ctx.input(|input| {
            pointer_down_latched(
                &mut self.pointer_stale_down,
                input.pointer.any_down(),
                input.pointer.any_pressed(),
                input.pointer.latest_pos().is_some(),
            )
        });

        if settings_outcome.changed {
            self.reapply_config();
        }
        if settings_outcome.retry_material {
            self.retry_material();
        }
        if settings_outcome.return_to_terminal {
            self.return_to_terminal();
            self.update_window_title(&ctx);
        }

        if self.bell_flash_until > frame_now
            && let Some(rect) = terminal_rect
        {
            let remaining = (self.bell_flash_until - frame_now) / BELL_FLASH_SECS;
            let alpha = (remaining.clamp(0.0, 1.0) * 180.0) as u8;
            let accent = self.tokens.accent;
            let color = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha);
            ui.painter()
                .rect_stroke(rect, 0.0, Stroke::new(2.0, color), StrokeKind::Inside);
            ctx.request_repaint_after(Duration::from_millis(40));
        }

        for action in terminal_actions {
            self.handle_terminal_action(action);
        }

        if let Some((id, action)) = starting_action.or(recovery_action) {
            let index = self
                .tab_index_by_id(id)
                .or_else(|| self.active_terminal_index());
            match (action, index) {
                (RecoveryAction::Restart, Some(index)) => self.restart_tab(index),
                (RecoveryAction::Settings, _) => self.open_settings(),
                (RecoveryAction::Close, Some(index)) => self.close_tab(index),
                (RecoveryAction::Restart | RecoveryAction::Close, None) => {}
            }
        }

        if right_click_paste {
            self.paste_clipboard();
        }

        // The dropdown is mouse-driven chrome, not an egui overlay, so it needs
        // this explicit dismissal for the remaining paths: a click into the
        // grid or losing window focus. Typing was handled before the keyboard
        // gate; Escape is consumed inside chrome.
        if chrome::dropdown_should_close(
            self.chrome.dropdown_open,
            false,
            primary_grid_click,
            focus_lost,
        ) {
            self.chrome.dropdown_open = false;
        }

        if !overlay_open {
            self.resize_edges(ui);
        }

        let terminal_tabs = self.terminal_tab_count();
        actions.extend(overlays::show(
            &ctx,
            &mut self.overlays,
            &self.tokens,
            &mut self.config,
            &self.profiles,
            &tab_infos,
            terminal_tabs,
        ));

        for action in actions {
            self.handle_action(action);
        }

        let now = ctx.input(|input| input.time);
        let pointer_released = ctx.input(|input| input.pointer.any_released());
        if self.save_debounce.take_due(now, pointer_released) {
            self.persist();
        }
        self.process_config_reload();

        self.drain_backdrop_warm();

        self.clamp_active();
        self.update_window_title(&ctx);
        self.sync_focus();
        self.sync_color_scheme();
    }

    pub fn clear_color(&self) -> [f32; 4] {
        clear_color_for(
            self.surface_material(),
            self.native_transparency,
            self.theme.bg,
        )
    }

    /// Whether a pointer move to `pos` may change a pixel.
    ///
    /// Hovering a bare grid cell changes nothing, but chrome has hover states,
    /// a Ctrl hover over a link shows the pointer cursor when the active view's
    /// [`TerminalView::link_hover_wanted`] says so (Shift override included), an
    /// open overlay or dropdown tracks the pointer, and a held button is a
    /// selection or scrollbar drag. The scrollbar band repaints only when it is
    /// entered or left, because the bar's hover is one boolean. Inside the grid,
    /// the active view's [`TerminalView::motion_wanted_at`] decides per move
    /// whether the child would receive a motion report at the last painted
    /// geometry, and an open IME preedit also depends on the pointer. Entering
    /// the inert grid must paint once so a stale chrome hover fades out.
    /// Everything else (PTY output, animations, explicit `request_repaint`) is
    /// scheduled independently of this gate.
    pub fn pointer_needs_repaint(&mut self, pos: Option<Pos2>, ctrl: bool, shift: bool) -> bool {
        let overlay_open =
            !matches!(self.overlays.kind, OverlayKind::None) || self.chrome.dropdown_open;
        let inert = self.pointer_inert;
        // One containment test per move. No recorded grid (first pass,
        // settings, a card) means the pointer may be over anything, so the
        // move lands in chrome and paints.
        let inside = pos.is_some_and(|pos| inert.is_some_and(|grid| grid.contains(pos)));
        let entered = entered_inert(inside, &mut self.pointer_prev_inert);
        let motion_wanted = inside
            && self.pointer_motion
            && pos.is_some_and(|pos| view_motion_wanted(self.active_view(), pos));
        // The scrollbar band leaves the inert region out, but the bar's hover
        // is one boolean for the whole band: a move along it changes nothing.
        let on_scrollbar =
            pos.is_some_and(|pos| self.scrollbar_band.is_some_and(|band| band.contains(pos)));
        let scrollbar_changed = scrollbar_hover_changed(&mut self.scrollbar_hover, on_scrollbar);
        // The pointing-hand cursor appears while the active view wants a link
        // hover and disappears when Ctrl/Shift change or the pointer crosses
        // into another cell, so a whole sweep must not repaint per move.
        let cell = self
            .grid_geometry
            .and_then(|grid| pos.and_then(|pos| grid.cell_at(pos)));
        let link_hover = self
            .active_view()
            .is_some_and(|view| view.link_hover_wanted(ctrl, shift));
        let link_hover = ctrl_hover_changed(&mut self.ctrl_hover, cell, link_hover);
        pointer_repaints(&PointerSample {
            pos,
            in_chrome: !inside && !on_scrollbar,
            on_scrollbar,
            scrollbar_changed,
            entered_grid: entered,
            motion_wanted,
            ime_preedit: self.ime_preedit,
            ctrl: link_hover,
            overlay_open,
            pointing: self.pointer_down,
        })
    }

    /// The view of the active tab, when it has one.
    fn active_view(&self) -> Option<&TerminalView> {
        match self.tabs.get(self.active) {
            Some(TabEntry::Terminal(tab)) => Some(&tab.view),
            _ => None,
        }
    }

    /// A raw `MouseInput` transition the host observed, folded into the pointer
    /// gate before the next pass reads egui's pointer state.
    ///
    /// Windows delivers the transition even when `egui_winit` drops it for want
    /// of a live pointer position, so this is the only place a drag that
    /// crossed the window edge is repaired: a press clears the stale latch that
    /// [`Self::pointer_left_window`] set, and a swallowed release ends the
    /// press. Only a release egui never delivered reaches the views; the normal
    /// case is already handled by the frame that reports it, and notifying
    /// there would end the press before the selection finalizes. The repaint
    /// that release requests delivers the owed mouse-up.
    ///
    /// `pointer_inside` is the host's winit-tracked presence, not
    /// `pointer.latest_pos()`: egui only updates that at `begin_pass`, so a
    /// release queued right after `CursorLeft` would still read inside.
    pub fn pointer_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        seen_by_egui: bool,
        pointer_inside: bool,
    ) {
        let released = host_button_transition(
            &mut self.pointer_stale_down,
            &mut self.pointer_down,
            pressed,
            seen_by_egui,
        );
        if swallowed_release(released, pointer_inside) {
            for view in terminal_views(&mut self.tabs) {
                view.host_release(button);
            }
        }
    }

    /// Fold a `CursorEntered` into the gate: a button that is still physically
    /// down continues the drag, so no new press will arrive to clear the stale
    /// latch a window exit set.
    pub fn pointer_entered_window(&mut self, held: bool) {
        enter_pointer_window(&mut self.pointer_stale_down, held);
    }

    /// Forget the pointer gate's per-pointer memory after the pointer leaves the
    /// window.
    ///
    /// egui keeps `any_down` set after `PointerGone`, so a drag released outside
    /// the window would otherwise keep [`Self::pointer_down`] latched and force
    /// a repaint on every later move. The grid-entry memory is cleared too, so
    /// re-entering directly onto the grid still paints once to clear a stale
    /// hover. A button the host still sees down keeps the drag alive; only a
    /// gesture that really ended latches the stale state.
    pub fn pointer_left_window(&mut self, held: bool) {
        leave_pointer_window(
            &mut self.pointer_down,
            &mut self.pointer_prev_inert,
            &mut self.pointer_stale_down,
            held,
        );
        self.scrollbar_hover = false;
    }

    /// Forget the pointer gate's per-pointer memory after the window loses
    /// focus. A stale egui button must not keep every later move painting, so
    /// the latch is set here regardless of the physical buttons: an unfocused
    /// window may never be told about the release.
    ///
    /// The views are told too. `Focused(false)` and `Focused(true)` can both
    /// arrive before the next pass, so a view would never observe an unfocused
    /// paint and egui's stale `any_down` would keep a button latched and a
    /// selection's autoscroll loop running.
    pub fn pointer_focus_lost(&mut self) {
        reset_pointer_memory(&mut self.pointer_down, &mut self.pointer_prev_inert);
        self.pointer_stale_down = true;
        self.scrollbar_hover = false;
        notify_focus_lost(&mut self.tabs);
    }
}

/// One `CursorMoved`, reduced to the facts the pointer gate needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PointerSample {
    /// Pointer position; `None` means it left the window.
    pub pos: Option<Pos2>,
    /// Over anything but an inert grid cell (titlebar, tabs, captions,
    /// scrollbar strip, resize bands, a card, settings).
    pub in_chrome: bool,
    /// Over the scrollbar band of a grid that has scrollback. The bar's hover
    /// is one boolean, so only `scrollbar_changed` matters here.
    pub on_scrollbar: bool,
    /// The sample moved into or out of the scrollbar band, which toggles the
    /// bar's hover highlight.
    pub scrollbar_changed: bool,
    /// The pointer just moved into the inert grid from outside it.
    pub entered_grid: bool,
    /// The active view would write a hover motion report for this move, at the
    /// grid geometry and dedupe key of the last painted frame.
    pub motion_wanted: bool,
    /// An IME preedit is open and anchored at the hovered cell.
    pub ime_preedit: bool,
    /// The active view's link-hover answer changed for this move (the
    /// pointing hand may appear or disappear), so the cursor changes.
    pub ctrl: bool,
    /// A modal, menu, or dropdown is open and tracks the pointer.
    pub overlay_open: bool,
    /// A button is held (selection or scrollbar drag).
    pub pointing: bool,
}

/// Whether a pointer move repaints, given what the last pass recorded.
///
/// Pure so the decision is testable without a window. A missing position means
/// the pointer left the window, which must still clear the hover state, and
/// every chrome hit repaints because chrome has hover states, except the
/// scrollbar band, whose hover is one boolean: only entering or leaving it
/// paints. Inside the inert grid the only pointer-dependent pixels are a move
/// that would write a motion report at the last painted geometry, an open IME
/// preedit, and the single frame that clears a stale chrome hover on entry.
pub(crate) fn pointer_repaints(sample: &PointerSample) -> bool {
    let Some(_) = sample.pos else {
        return true;
    };
    if sample.on_scrollbar {
        // The bar's hover is one boolean for the whole band, so a move inside
        // it repaints only when the band is entered or left, or while an open
        // overlay or a scrollbar drag still follows the pointer.
        return sample.scrollbar_changed || sample.overlay_open || sample.pointing;
    }
    if sample.in_chrome || sample.ctrl || sample.overlay_open || sample.pointing {
        return true;
    }
    sample.motion_wanted || sample.ime_preedit || sample.entered_grid
}

/// The frameless window's invisible resize hit zones: direction, hit rect, and
/// the cursor each shows on hover. One geometry for the hit-testing and the
/// pointer gate's inert region, so a zone can never hover without painting.
pub(crate) fn resize_zones(screen: Rect) -> [(egui::ResizeDirection, Rect, egui::CursorIcon); 8] {
    let edge = RESIZE_EDGE;
    let corner = RESIZE_CORNER;
    let (left, top, right, bottom) = (screen.left(), screen.top(), screen.right(), screen.bottom());
    [
        (
            egui::ResizeDirection::North,
            Rect::from_min_max(pos2(left + corner, top), pos2(right - corner, top + edge)),
            egui::CursorIcon::ResizeVertical,
        ),
        (
            egui::ResizeDirection::South,
            Rect::from_min_max(
                pos2(left + corner, bottom - edge),
                pos2(right - corner, bottom),
            ),
            egui::CursorIcon::ResizeVertical,
        ),
        (
            egui::ResizeDirection::West,
            Rect::from_min_max(pos2(left, top + corner), pos2(left + edge, bottom - corner)),
            egui::CursorIcon::ResizeHorizontal,
        ),
        (
            egui::ResizeDirection::East,
            Rect::from_min_max(
                pos2(right - edge, top + corner),
                pos2(right, bottom - corner),
            ),
            egui::CursorIcon::ResizeHorizontal,
        ),
        (
            egui::ResizeDirection::NorthWest,
            Rect::from_min_max(pos2(left, top), pos2(left + corner, top + corner)),
            egui::CursorIcon::ResizeNwSe,
        ),
        (
            egui::ResizeDirection::NorthEast,
            Rect::from_min_max(pos2(right - corner, top), pos2(right, top + corner)),
            egui::CursorIcon::ResizeNeSw,
        ),
        (
            egui::ResizeDirection::SouthWest,
            Rect::from_min_max(pos2(left, bottom - corner), pos2(left + corner, bottom)),
            egui::CursorIcon::ResizeNeSw,
        ),
        (
            egui::ResizeDirection::SouthEast,
            Rect::from_min_max(pos2(right - corner, bottom - corner), pos2(right, bottom)),
            egui::CursorIcon::ResizeNwSe,
        ),
    ]
}

/// Grid geometry of the last painted pass, for the Ctrl-hover dedupe.
///
/// The view keeps its own copy private; this is the same mapping rebuilt from
/// the painted response (`rect`, `cols`, `rows`), the padding used to inset the
/// cells, and the atlas cell metrics, so a move can be reduced to a cell without
/// a second full snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GridGeometry {
    /// Painted terminal area, padding included.
    rect: Rect,
    padding: f32,
    metrics: CellMetrics,
    cells: (usize, usize),
}

impl GridGeometry {
    /// The cell a pointer position maps to, or `None` outside the grid.
    fn cell_at(&self, pos: Pos2) -> Option<(usize, usize)> {
        let padding = self.padding.max(0.0);
        let grid = Rect::from_min_size(
            pos2(self.rect.min.x + padding, self.rect.min.y + padding),
            vec2(
                self.metrics.width * self.cells.0 as f32,
                self.metrics.height * self.cells.1 as f32,
            ),
        );
        TerminalView::cell_at(pos, grid, &self.metrics, self.cells)
    }
}

/// Shared style inputs for one real terminal render. The material is the
/// window's effective material, which may differ from the configuration after
/// host fallback.
#[derive(Clone, Copy)]
struct TerminalGridStyle<'a> {
    theme: &'a Theme,
    config: &'a Config,
    tokens: &'a Tokens,
    material: Material,
}

/// Everything `ui` consumes after the active terminal has painted. The complete
/// `TerminalResponse` stays intact so extraction cannot discard native actions.
struct TerminalGridFrame {
    response: TerminalResponse,
    inert: InertRegion,
    scrollbar: Option<Rect>,
    geometry: GridGeometry,
    motion: bool,
    primary_click: bool,
    right_click_paste: bool,
}

/// Paint a real terminal tab and capture the same geometry and actions as the
/// application shell. This is the one shared rendering path used by app and
/// native-accessibility integration tests.
fn draw_active_terminal_grid(
    ui: &mut egui::Ui,
    tab: &mut Tab,
    style: TerminalGridStyle<'_>,
    atlas: &mut GlyphAtlas,
    gpu_text: Option<&Arc<GpuText>>,
) -> Option<TerminalGridFrame> {
    let session = tab.session.as_ref()?;
    let TerminalGridStyle {
        theme,
        config,
        tokens,
        material: surface_material,
    } = style;
    // A native request carries terminal/TextRun IDs, not a Session identity.
    // Scope those IDs to the stable tab without changing geometry or layout.
    ui.push_id(tab.id, |ui| {
        let response = tab.view.show(
            ui,
            session,
            theme,
            config,
            tokens,
            atlas,
            gpu_text,
            surface_material,
        );
        let primary_click = response.response.clicked_by(egui::PointerButton::Primary);
        // Only a plain grid is pointer-inert. The scrollbar strip at the right edge
        // highlights on hover, and the resize zones change the cursor icon, so both
        // stay out. The padding gutter and the cells themselves are inert.
        let rect = response.response.rect;
        // The scrollbar strip only highlights while a bar exists, and the bar only
        // exists with scrollback. An empty history keeps the whole right band
        // inert, so a plain shell does not repaint at pointer rate over it. The
        // view caches this from its last snapshot; asking the session would build
        // a second full snapshot per frame.
        let has_history = tab.view.has_scrollback();
        let band = scrollbar_hover_band(config.padding, has_history);
        let inert = inert_grid(rect, band, ui.ctx().content_rect());
        // Only a real bar has a hover to dedupe. The recorded band is the exact
        // strip the inert region leaves out.
        let scrollbar = has_history.then(|| scrollbar_band_rect(rect, band));
        let geometry = GridGeometry {
            rect,
            padding: config.padding,
            metrics: atlas.metrics(),
            cells: (response.cols, response.rows),
        };
        let motion = tab.view.wants_motion();
        // A hover motion report is input bytes, but not a user action: it must not
        // hide the startup recovery card.
        if counts_as_user_action(response.input_sent, session.is_exited()) {
            tab.user_acted = true;
            tab.last_input_at = Some(Instant::now());
            // Mouse reports and wheel bytes never submit a line.
            tab.line_submitted = false;
        }
        // A reporting child owns the click. Shift is the paste override, and egui
        // still delivers the release to the grid so no report is lost either way.
        let right_click_paste = response.response.secondary_clicked()
            && right_click_pastes(
                tab.view.mouse_reporting(),
                ui.input(|input| input.modifiers.shift),
            );
        Some(TerminalGridFrame {
            response,
            inert,
            scrollbar,
            geometry,
            motion,
            primary_click,
            right_click_paste,
        })
    })
    .inner
}

/// The part of a painted terminal area whose pixels do not depend on the
/// pointer: the area left of the scrollbar strip, minus the window resize zones
/// whose hover changes the cursor icon.
///
/// A single uniform inset by the corner size would wrongly classify the padding
/// gutter and the first/last cell rows as chrome: the straight bands are only
/// [`RESIZE_EDGE`] deep and do not reach past the padding of a default theme.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct InertRegion {
    /// Terminal area left of the scrollbar strip, padding gutter included.
    area: Rect,
    /// Resize hit zones, subtracted from `area`.
    resize: [Rect; 8],
}

impl InertRegion {
    /// One containment test per move: inside the area and outside every zone.
    pub(crate) fn contains(&self, pos: Pos2) -> bool {
        self.area.contains(pos) && !self.resize.iter().any(|zone| zone.contains(pos))
    }
}

/// The pointer-inert part of a painted terminal area.
///
/// `scrollbar_band` covers the terminal padding plus the scrollbar strip at the
/// right edge, where hover highlights the bar. The padding gutter on the other
/// edges stays inert: a pointer parked there changes no pixels. The resize
/// zones come from the same geometry [`IllnessApp::resize_edges`] hit-tests.
/// Slightly over-inclusive on purpose: a false positive only paints.
pub(crate) fn inert_grid(rect: Rect, scrollbar_band: f32, screen: Rect) -> InertRegion {
    let band = scrollbar_band.max(0.0).min(rect.width());
    let area = Rect::from_min_max(
        rect.min,
        pos2((rect.right() - band).max(rect.left()), rect.bottom()),
    );
    InertRegion {
        area,
        resize: resize_zones(screen).map(|(_, zone, _)| zone),
    }
}

/// Whether a pointer move must repaint the scrollbar band.
///
/// The bar's hover is one boolean over the whole band, so a move that stays in
/// the band changes no pixel. `memory` is the previous sample's answer; only a
/// transition paints. A caller still paints for an open overlay or a held
/// button, which follow the pointer along the band.
pub(crate) fn scrollbar_hover_changed(memory: &mut bool, on_scrollbar: bool) -> bool {
    std::mem::replace(memory, on_scrollbar) != on_scrollbar
}

/// The right-hand band a scrollbar reserves in a painted terminal area: the
/// padding gutter plus the strip. Recorded only while the bar exists.
pub(crate) fn scrollbar_band_rect(rect: Rect, band: f32) -> Rect {
    let band = band.max(0.0).min(rect.width());
    Rect::from_min_max(pos2(rect.right() - band, rect.top()), rect.max)
}

/// Cell and link-hover state of the last pointer sample the gate used.
type CtrlHoverKey = (Option<(usize, usize)>, bool);

/// Whether a pointer move can change what a Ctrl/link hover paints.
///
/// The pointing hand only appears or disappears when the pointer crosses into
/// another cell or the view's answer changes, so a sweep across an inert grid
/// must not repaint per move. `memory` holds the last sampled cell and answer;
/// the result is `true` for the first hover sample, for a new cell while the
/// hand is (or was) shown, and for the move that clears it. A plain button-less
/// move with no hover involvement never forces a paint.
pub(crate) fn ctrl_hover_changed(
    memory: &mut Option<CtrlHoverKey>,
    cell: Option<(usize, usize)>,
    ctrl: bool,
) -> bool {
    let key = (cell, ctrl);
    if *memory == Some(key) {
        return false;
    }
    let was_ctrl = memory.is_some_and(|(_, previous)| previous);
    *memory = Some(key);
    ctrl || was_ctrl
}

/// The payload a pass records for the pointer gate.
///
/// A recovery card floats over the grid with hoverable buttons, so a recovering
/// tab records no inert region and no scrollbar band at all: every move may
/// change the card's hover feedback and must paint.
pub(crate) fn recorded_inert<T>(grid: Option<T>, recovery: bool) -> Option<T> {
    if recovery { None } else { grid }
}

/// Whether the active view would write a motion report for a move to `pos`.
///
/// The view keeps the last painted grid geometry, mouse modes, and motion
/// dedupe key, so asking it here makes a move inside an already reported cell
/// free while a move into a new cell paints. Without a view the caller is over
/// chrome, which paints anyway.
pub(crate) fn view_motion_wanted(view: Option<&TerminalView>, pos: Pos2) -> bool {
    view.is_some_and(|view| view.motion_wanted_at(pos))
}

/// The hover-motion flag a pass records for the pointer gate.
///
/// The view drops hover reports while the window is unfocused, so recording the
/// child's want then would make every background move repaint for nothing.
pub(crate) fn recorded_motion(wants_motion: bool, focused: bool) -> bool {
    wants_motion && focused
}

/// Fold one pointer move into the gate's "inside the inert grid" memory and
/// report whether this move just entered it.
///
/// `inside` is computed once by the caller so a move costs a single
/// containment test.
pub(crate) fn entered_inert(inside: bool, prev_inert: &mut bool) -> bool {
    let entered = inside && !*prev_inert;
    *prev_inert = inside;
    entered
}

/// Whether a held button is a real drag, and latch the stale-down memory.
///
/// egui keeps `any_down` set after `PointerGone`, so one drag released outside
/// the window would otherwise latch the gate into painting forever. A press
/// that began before the pointer left stays stale until a new press is seen
/// with a live position; merely re-entering and moving must not revive it.
pub(crate) fn pointer_down_latched(
    stale_down: &mut bool,
    any_down: bool,
    any_pressed: bool,
    has_pos: bool,
) -> bool {
    if any_pressed && has_pos {
        *stale_down = false;
    }
    (any_down || any_pressed) && !*stale_down && has_pos
}

/// Fold a raw mouse-button transition into the gate's pointer memory.
///
/// A press always proves a button is now held, so it clears the stale latch a
/// window exit set and latches the drag: a drag that crossed the window edge
/// and came back must keep counting as a selection or scrollbar drag for the
/// rest of the gesture. A release ends the gesture and reports `true` so the
/// host repaints and the active view can pay a mouse-up the child is owed.
///
/// When `egui_winit` dropped the release (no live pointer position) its
/// `any_down` stays latched, so the stale latch must stay set; otherwise the
/// next pass would trust that stale state and paint every move again.
pub(crate) fn host_button_transition(
    stale_down: &mut bool,
    down: &mut bool,
    pressed: bool,
    seen_by_egui: bool,
) -> bool {
    if pressed {
        *stale_down = false;
        *down = true;
        false
    } else {
        *stale_down = !seen_by_egui;
        *down = false;
        true
    }
}

/// Forget the pointer gate's per-pointer memory: a release outside the window
/// (or a focus loss) ends any drag, and entering the grid afresh must paint.
pub(crate) fn reset_pointer_memory(down: &mut bool, prev_inert: &mut bool) {
    *down = false;
    *prev_inert = false;
}

/// Fold a window exit into the gate's drag memory.
///
/// A button the host still sees physically down is a drag that merely crossed
/// the window edge, so the stale latch stays clear and moving on re-entry keeps
/// painting. Only a gesture that really ended latches the stale state, because
/// egui's `any_down` can stay set after `PointerGone`.
pub(crate) fn leave_pointer_window(
    down: &mut bool,
    prev_inert: &mut bool,
    stale_down: &mut bool,
    held: bool,
) {
    reset_pointer_memory(down, prev_inert);
    *stale_down = !held;
}

/// Fold a window re-entry into the gate's drag memory.
///
/// A press that crossed the edge happened inside the window, so returning while
/// the button is still held must clear the latch instead of waiting for a new
/// press that will never come.
pub(crate) fn enter_pointer_window(stale_down: &mut bool, held: bool) {
    if held {
        *stale_down = false;
    }
}

/// Whether a host-observed release is one egui never delivered.
///
/// `egui_winit` drops button events while it has no pointer position, so a
/// release outside the window reaches only the host. `pointer_inside` comes
/// from winit's `CursorEntered`/`CursorLeft`, not from egui's latest position:
/// that is only updated at `begin_pass`, so a release queued right after
/// `CursorLeft` would still look inside. A live position means the frame's own
/// handling already covers the release and the views must not be told twice.
pub(crate) fn swallowed_release(released: bool, pointer_inside: bool) -> bool {
    released && !pointer_inside
}

/// Every open terminal view, for a host-observed release.
///
/// The press may have started in one tab and the release may arrive while
/// another is active, so the active tab alone would leave the first view's
/// button latched until it is painted again. `host_release` is idempotent, so
/// telling every view is safe.
fn terminal_views(tabs: &mut [TabEntry]) -> impl Iterator<Item = &mut TerminalView> {
    tabs.iter_mut().filter_map(|tab| match tab {
        TabEntry::Terminal(tab) => Some(&mut tab.view),
        TabEntry::Settings => None,
    })
}

/// Tell every open terminal view that the window lost focus.
///
/// An unfocused pass is not guaranteed: `Focused(false)` and `Focused(true)`
/// can both arrive before the next paint, so the views would keep egui's stale
/// `any_down` latch and an autoscroll loop alive. `host_focus_lost` is
/// idempotent, so every view is told, not just the active one. Returns how many
/// views were notified.
fn notify_focus_lost(tabs: &mut [TabEntry]) -> usize {
    let mut notified = 0;
    for view in terminal_views(tabs) {
        view.host_focus_lost();
        notified += 1;
    }
    notified
}

/// Width of the right-hand band the pointer gate leaves out of the inert grid
/// so the scrollbar can highlight.
///
/// The bar only exists when the session has scrollback. With an empty history
/// the band is plain padding and stays inert, so a shell with nothing to scroll
/// does not repaint on every move across that strip.
pub(crate) fn scrollbar_hover_band(padding: f32, has_history: bool) -> f32 {
    let padding = padding.max(0.0);
    if has_history {
        padding + SCROLLBAR_HOVER_BAND
    } else {
        padding
    }
}

/// Whether input written during a pass counts as use of the tab.
///
/// Hover motion reports now set only `motion_sent`, so a frame carrying real
/// input (a key, paste, wheel notch, press or release) still counts even when a
/// move report rides along. A motion-only pass leaves `input_sent` false.
fn counts_as_user_action(input_sent: bool, exited: bool) -> bool {
    input_sent && !exited
}

/// Whether this frame belongs to an IME composition for shortcut purposes.
/// A Commit closes the visual preedit, but it must still suppress a matching
/// chord action in that same frame; the chord events are removed separately.
fn ime_shortcuts_blocked(was_composing: bool, events: &[Event]) -> bool {
    was_composing
        || events.iter().any(|event| {
            matches!(
                event,
                Event::Ime(egui::ImeEvent::Preedit { text, .. }) if !text.is_empty()
            ) || matches!(event, Event::Ime(egui::ImeEvent::Commit(_)))
        })
}

/// Fold this pass's IME events into the preedit flag.
///
/// A non-empty preedit opens composition; an empty preedit, a commit, or a
/// disabled IME closes it, and focus loss closes it because no commit arrives
/// for a candidate window abandoned by an alt-tab.
#[allow(deprecated)] // `ImeEvent::Disabled` is deprecated but still delivered.
fn ime_preedit_active(active: bool, events: &[Event], focused: bool) -> bool {
    if !focused {
        return false;
    }
    let mut active = active;
    for event in events {
        match event {
            Event::Ime(egui::ImeEvent::Preedit { text, .. }) => active = !text.is_empty(),
            Event::Ime(egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled) => active = false,
            _ => {}
        }
    }
    active
}

/// Surface painted behind a tab that has no grid yet (starting or failed).
///
/// Solid stays opaque; Mica/Acrylic use the same alpha as chrome and terminal
/// surfaces so the native backdrop shows through instead of an opaque block.
fn placeholder_fill(tokens: &Tokens, material: Material) -> Color32 {
    let alpha = design::material_alpha(material);
    if alpha == 255 {
        tokens.bg
    } else {
        Color32::from_rgba_unmultiplied(tokens.bg.r(), tokens.bg.g(), tokens.bg.b(), alpha)
    }
}

/// One pre-paint semantic input action: encode first, hand the generated bytes
/// to Session, then reconcile the view to live. Preedit, pointer bookkeeping,
/// shortcuts and any other event producing no bytes cannot reach this path.
fn write_encoded_input(
    tab: &mut Tab,
    events: &[Event],
    modifiers: Modifiers,
    shift_enter_newline: bool,
) -> bool {
    let Some(session) = tab.session.as_ref() else {
        return false;
    };
    let Some(bytes) =
        tab.view
            .encode_input(events, modifiers, session.term_modes(), shift_enter_newline)
    else {
        return false;
    };
    write_terminal_bytes(tab, &bytes)
}

/// Hand real, already encoded bytes to the live terminal, then reconcile its
/// view. The formatters remain independent; no synthetic bytes are generated.
fn write_terminal_bytes(tab: &mut Tab, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let Some(session) = tab.session.as_ref() else {
        return false;
    };
    session.write(bytes);
    tab.view.input_written(session);
    tab.user_acted = true;
    tab.last_input_at = Some(Instant::now());
    tab.line_submitted = completes_line(bytes);
    true
}

fn needs_paste_confirmation(text: &str, bracketed: bool, warn_enabled: bool) -> bool {
    warn_enabled
        && !bracketed
        && text
            .chars()
            .any(|ch| matches!(ch, '\n' | '\r' | '\x1b' | '\x03' | '\x04' | '\u{009b}'))
}

fn write_formatted_paste(tab: &mut Tab, text: &str, bracketed: bool) -> bool {
    let bytes = format_paste(text, bracketed);
    write_terminal_bytes(tab, &bytes)
}

/// Input events that belong to a terminal session. Pointer/titlebar/window
/// events are deliberately excluded from pre-attach buffering.
fn session_input_events(events: &[Event]) -> Vec<Event> {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Key { pressed: true, .. }
                    | Event::Text(_)
                    | Event::Ime(egui::ImeEvent::Commit(_))
                    | Event::Paste(_)
            )
        })
        .cloned()
        .collect()
}

/// Buffer keys typed while a shell is starting; the newest events win when the
/// cap is exceeded. They are encoded and written by `apply_spawn_results`.
fn buffer_pending_input(ui: &egui::Ui, pending: &mut Vec<Event>) {
    let events = ui.input(|input| session_input_events(&input.events));
    push_pending_input(pending, events);
}

fn push_pending_input(pending: &mut Vec<Event>, events: Vec<Event>) {
    if events.is_empty() {
        return;
    }
    pending.extend(events);
    if pending.len() > MAX_PENDING_INPUT_EVENTS {
        pending.drain(..pending.len() - MAX_PENDING_INPUT_EVENTS);
    }
}

/// Swapchain clear colour for a material.
///
/// Transparent only when the surface really can present a transparent
/// backbuffer and the material is not Solid. Otherwise DWM paints Mica or the
/// acrylic accent over whatever the ignored clear alpha leaves behind, which
/// is opaque black; keeping the theme background opaque at least matches Solid.
fn clear_color_for(material: Material, native_transparency: bool, bg: Rgb) -> [f32; 4] {
    if native_transparency && material != Material::Solid {
        [0.0, 0.0, 0.0, 0.0]
    } else {
        design::color(bg).to_normalized_gamma_f32()
    }
}

/// The material actually rendered for a request.
///
/// Solid is the surface whenever the user requested it, native transparency is
/// unavailable, or this session already failed a native apply. The request in
/// `config.material` is left untouched so Settings can show it and a later
/// healthy launch can use it.
fn material_for_surface(
    requested: Material,
    native_transparency: bool,
    fallback: bool,
) -> Material {
    if requested == Material::Solid || fallback || !native_transparency {
        Material::Solid
    } else {
        requested
    }
}

/// Surface a warm failure even when no cursor blink or other repaint is due.
fn warm_error_toast(ctx: &egui::Context, overlays: &mut OverlayState, error: String) {
    overlays.set_toast(error);
    ctx.request_repaint();
}

/// Whether the app should keep an in-window backdrop texture for this
/// material/mode pair. Acrylic+Desktop keeps one for a later switch but never
/// paints it (native behind-window blur draws instead); Solid and None keep
/// none.
fn keeps_backdrop(material: Material, mode: BackgroundMode) -> bool {
    material != Material::Solid && mode != BackgroundMode::None
}

/// Whether this material/mode pair paints the in-window texture. This is the
/// paint guard from [`IllnessApp::ui`]: native Acrylic+Desktop would hide the
/// desktop blur behind a painted wallpaper.
fn paints_backdrop(material: Material, mode: BackgroundMode) -> bool {
    keeps_backdrop(material, mode)
        && !(material == Material::Acrylic && mode == BackgroundMode::Desktop)
}

/// What a backdrop rebuild should do for this material/mode pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackdropPlan {
    /// No texture is kept: Solid or `BackgroundMode::None`.
    Drop,
    /// Keep the current texture but decode nothing: Acrylic+Desktop.
    Keep,
    /// Decode (or reuse the path+mtime cache) and paint the texture.
    Build,
}

/// Acrylic+Desktop is the only pair that keeps without painting: it warms the
/// cache in the background but never uploads. All other non-painting pairs
/// (Solid/fallback and None) drop the texture.
fn backdrop_plan(material: Material, mode: BackgroundMode) -> BackdropPlan {
    if paints_backdrop(material, mode) {
        BackdropPlan::Build
    } else if keeps_backdrop(material, mode) {
        BackdropPlan::Keep
    } else {
        BackdropPlan::Drop
    }
}

/// PowerShell's `Set-Location`/`cd` changes its provider location without
/// updating the Win32 current directory, so a PEB read would keep reporting
/// the startup folder. PowerShell 7 exposes `LocationChangedAction`, which
/// syncs the two without touching `prompt` and therefore without changing the
/// `$?` a custom prompt reports. Windows PowerShell 5.1 has no such hook; there
/// only the built-in/default prompt is wrapped, and a custom prompt is left
/// untouched (its cwd is not synced). The original prompt still produces the
/// visible text.
const POWERSHELL_CWD_HOOK: &str = concat!(
    "$global:__illness_sync = { try { [Environment]::CurrentDirectory = ",
    "$ExecutionContext.SessionState.Path.CurrentLocation.ProviderPath } catch {} }; ",
    "$global:__illness_invoke = $ExecutionContext.SessionState.InvokeCommand; ",
    "if ($global:__illness_invoke.PSObject.Properties['LocationChangedAction']) { ",
    "if (-not $global:__illness_loc_installed) { ",
    "$global:__illness_prev_loc = $global:__illness_invoke.LocationChangedAction; ",
    "$global:__illness_loc_installed = $true; ",
    "$global:__illness_invoke.LocationChangedAction = { param($sender, $e) ",
    "& $global:__illness_sync; ",
    "if ($global:__illness_prev_loc -is [scriptblock]) { & $global:__illness_prev_loc $sender $e } ",
    "elseif ($global:__illness_prev_loc) { $global:__illness_prev_loc.Invoke($sender, $e) } } ",
    "} ",
    "} elseif ($function:prompt -and ($function:prompt.ToString() -like ",
    "'*PS $($executionContext.SessionState.Path.CurrentLocation)*$nestedPromptLevel*')) { ",
    "$global:__illness_prompt = $function:prompt; ",
    "function global:prompt { & $global:__illness_sync; & $global:__illness_prompt } ",
    "}"
);

/// Recognize `pwsh`/`powershell` with or without the `.exe` suffix.
fn is_power_shell(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("pwsh")
                || name.eq_ignore_ascii_case("pwsh.exe")
                || name.eq_ignore_ascii_case("powershell")
                || name.eq_ignore_ascii_case("powershell.exe")
        })
}

/// A PowerShell invocation that runs a command and exits does not need the
/// interactive cwd hook, and appending `-Command` there would change its
/// meaning.
fn powershell_runs_a_command(args: &[String]) -> bool {
    args.iter().any(|arg| {
        [
            "-command",
            "-c",
            "-encodedcommand",
            "-e",
            "-ec",
            "-file",
            "-f",
            "-commandwithargs",
        ]
        .iter()
        .any(|flag| arg.eq_ignore_ascii_case(flag))
    })
}

/// Whether profile arguments are known to run a command or cannot be proven
/// to start an interactive prompt.
///
/// Process-tree checks cannot see work evaluated inside the shell process (for
/// example PowerShell `-File` or a positional Nushell script), so those
/// profiles remain conservative even when the shell has no descendants.
fn profile_args_require_close_confirmation(program: &str, args: &[String]) -> bool {
    let executable = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();

    match executable.as_str() {
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => {
            !powershell_args_are_confidently_interactive(args)
        }
        "cmd" | "cmd.exe" => !cmd_args_are_confidently_interactive(args),
        "bash" | "bash.exe" | "zsh" | "zsh.exe" | "sh" | "sh.exe" => {
            !posix_shell_args_are_confidently_interactive(args)
        }
        // Nu and fish accept both command flags and positional script paths.
        // Their option sets grow over time, so only a no-argument profile is
        // confidently interactive until those modes can be parsed precisely.
        "nu" | "nu.exe" | "fish" | "fish.exe" => !args.is_empty(),
        _ => false,
    }
}

fn powershell_args_are_confidently_interactive(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].to_ascii_lowercase();
        match flag.as_str() {
            "-nologo" | "-noprofile" | "-noexit" | "-noprofileloadtime" | "-mta" | "-sta" => {
                index += 1;
            }
            // These switches take a value but do not start a command by
            // themselves. Missing values are treated as unknown conservatively.
            "-executionpolicy" | "-inputformat" | "-outputformat" | "-psconsolefile"
            | "-version" | "-windowstyle" | "-workingdirectory" => {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            }
            // -Command, -File, -EncodedCommand and newer execution modes are
            // never safe to classify as idle from process ancestry alone.
            "-command" | "-c" | "-encodedcommand" | "-e" | "-ec" | "-file" | "-f"
            | "-commandwithargs" | "-noninteractive" | "-encodedarguments" => return false,
            // A positional script path or any option this code does not know
            // about is not proof of an interactive prompt.
            _ => return false,
        }
    }
    true
}

fn cmd_args_are_confidently_interactive(args: &[String]) -> bool {
    args.iter().all(|arg| {
        let arg = arg.to_ascii_lowercase();
        matches!(arg.as_str(), "/d" | "/q" | "/a" | "/u" | "/s")
            || ["/e:on", "/e:off", "/f:on", "/f:off", "/v:on", "/v:off"].contains(&arg.as_str())
            || (arg.starts_with("/t:")
                && arg[3..].len() == 2
                && arg[3..].bytes().all(|byte| byte.is_ascii_hexdigit()))
    })
}

fn posix_shell_args_are_confidently_interactive(args: &[String]) -> bool {
    args.iter().all(|arg| match arg.as_str() {
        "-i" | "-l" | "--login" => true,
        // Combined short flags are accepted only when every option is a
        // known interactive flag. In particular `-c` and `-s` stay unknown.
        _ if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 => {
            arg[1..].chars().all(|flag| matches!(flag, 'i' | 'l' | 'r'))
        }
        _ => false,
    })
}

fn shell_args(profile: &Profile, inherit_cwd: bool) -> Vec<String> {
    let mut args = profile.args.clone();
    if inherit_cwd && is_power_shell(&profile.program) && !powershell_runs_a_command(&args) {
        args.push("-NoExit".to_string());
        args.push("-Command".to_string());
        args.push(POWERSHELL_CWD_HOOK.to_string());
    }
    args
}

fn spawn_spec(profile: &Profile, config: &Config, cwd: Option<&Path>) -> SpawnSpec {
    SpawnSpec {
        program: profile.program.clone(),
        args: shell_args(profile, config.inherit_cwd),
        // The last-ditch attempt (`cwd = None`) keeps the real process
        // directory: it always exists, while a profile folder may be redirected
        // to an unreachable share.
        cwd: cwd
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok()),
        env: vec![
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLORTERM".to_string(), "truecolor".to_string()),
        ],
        scrollback: config.scrollback,
        cursor: config.cursor,
    }
}

/// One cwd candidate and whether an unverifiable (timed-out) value should be
/// kept. Only the explicit command-line launch folder is kept on timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpawnCandidate {
    path: PathBuf,
    startup: bool,
    process: bool,
    /// Came from the live shell, stored tab cwd, or launch folder rather than
    /// being only the process fallback.
    explicit: bool,
}

/// Collect live/stored/startup/process candidates once, in priority order.
/// Duplicates are collapsed and keep every role the path played.
fn spawn_candidates(
    live: Option<PathBuf>,
    stored: Option<PathBuf>,
    startup: Option<PathBuf>,
    process: Option<PathBuf>,
) -> Vec<SpawnCandidate> {
    let mut candidates: Vec<SpawnCandidate> = Vec::new();
    for (path, is_startup, is_process, explicit) in [
        (live, false, false, true),
        (stored, false, false, true),
        (startup, true, false, true),
        (process, false, true, false),
    ] {
        let Some(path) = path else {
            continue;
        };
        if let Some(existing) = candidates
            .iter_mut()
            .find(|candidate| candidate.path == path)
        {
            existing.startup |= is_startup;
            existing.process |= is_process;
            existing.explicit |= explicit;
        } else {
            candidates.push(SpawnCandidate {
                path,
                startup: is_startup,
                process: is_process,
                explicit,
            });
        }
    }
    candidates
}

/// Pick the ordered spawn attempts from probe results.
///
/// Any verified directory wins over the unverified process directory. A
/// timed-out *launch* folder is kept ahead of the process fallback, so a cold
/// SMB/VPN folder still opens where Explorer asked. A timed-out live or stored
/// path is dropped: a dead UNC shell cwd must not stall CreateProcess.
fn plan_from_probes(candidates: &[SpawnCandidate], kinds: &[platform::PathKind]) -> Vec<PathBuf> {
    let mut plan: Vec<PathBuf> = Vec::new();

    // Verified non-process directories, including the launch folder.
    for (candidate, kind) in candidates.iter().zip(kinds) {
        let process_only = candidate.process && !candidate.explicit;
        if !process_only && *kind == platform::PathKind::Dir {
            push_unique_path(&mut plan, &candidate.path);
        }
    }
    // A cold launch folder is more specific than the process fallback.
    if plan.is_empty() {
        for (candidate, kind) in candidates.iter().zip(kinds) {
            if candidate.startup && *kind == platform::PathKind::Timeout {
                push_unique_path(&mut plan, &candidate.path);
            }
        }
    }
    // The process directory is the final verified fallback.
    for (candidate, kind) in candidates.iter().zip(kinds) {
        if candidate.process && *kind == platform::PathKind::Dir {
            push_unique_path(&mut plan, &candidate.path);
        }
    }
    plan
}

fn push_unique_path(plan: &mut Vec<PathBuf>, path: &Path) {
    if !plan.iter().any(|known| known == path) {
        plan.push(path.to_path_buf());
    }
}

/// Probe every candidate once on the spawn worker and return the ordered plan.
///
/// Local candidates are checked inline; only network paths use the probe pool,
/// so this worker never blocks the UI and an unrelated local path never waits
/// behind a dead UNC share. The cancellation token stops a closed tab before
/// any `CreateProcess` attempt.
fn plan_spawn_cwds(candidates: &[SpawnCandidate], cancel: Option<&AtomicBool>) -> Vec<PathBuf> {
    let paths: Vec<PathBuf> = candidates
        .iter()
        .map(|candidate| candidate.path.clone())
        .collect();
    let kinds = match cancel {
        Some(cancel) => platform::probe_paths_cancellable(&paths, SPAWN_PATH_PROBE_TIMEOUT, cancel),
        None => platform::probe_paths(&paths, SPAWN_PATH_PROBE_TIMEOUT),
    };
    plan_from_probes(candidates, &kinds)
}

/// The full attempt list for one tab: the probed plan plus a final
/// process-directory attempt (`cwd = None`), deduplicated.
fn spawn_specs(profile: &Profile, config: &Config, dirs: &[PathBuf]) -> Vec<SpawnSpec> {
    let mut specs = Vec::new();
    let mut seen = Vec::new();
    for cwd in dirs
        .iter()
        .map(|path| Some(path.as_path()))
        .chain(std::iter::once(None))
    {
        let spec = spawn_spec(profile, config, cwd);
        if seen.contains(&spec.cwd) {
            continue;
        }
        seen.push(spec.cwd.clone());
        specs.push(spec);
    }
    specs
}

/// WSL's Windows-side process cwd is not the Linux shell's cwd, so a live
/// query would silently point new tabs at the wrong directory.
fn is_wsl_program(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("wsl.exe"))
}

fn tab_live_cwd(tab: &Tab) -> Option<PathBuf> {
    let session = tab.session.as_ref()?;
    if session.is_exited() || is_wsl_program(&tab.program) {
        return None;
    }
    platform::process_cwd(session.child_pid()?)
}

/// Keep profiles saved in `config.toml` and append detected built-ins whose
/// names are not present yet. Saved values win on case-insensitive name
/// collisions, saved profiles stay first, and names the user removed or
/// renamed away are never re-added.
fn merge_profiles(saved: Vec<Profile>, detected: Vec<Profile>, hidden: &[String]) -> Vec<Profile> {
    let mut merged = saved;
    illness_core::config::dedupe_profiles(&mut merged);
    for profile in detected {
        let hidden = hidden
            .iter()
            .any(|name| name.trim().eq_ignore_ascii_case(profile.name.trim()));
        let present = merged.iter().any(|existing| {
            existing
                .name
                .trim()
                .eq_ignore_ascii_case(profile.name.trim())
        });
        if !hidden && !present {
            merged.push(profile);
        }
    }
    merged
}

/// Point `default_profile` at a profile whose name still exists.
///
/// This runs on load only. Running it during edits would silently switch the
/// default shell when the current profile's Program field is briefly empty.
fn ensure_default_profile(config: &mut Config) {
    let current = config.default_profile.trim();
    let valid = !current.is_empty()
        && config
            .profiles
            .iter()
            .any(|profile| profile.name.eq_ignore_ascii_case(current));
    if valid {
        return;
    }

    config.default_profile = config
        .profiles
        .iter()
        .find(|profile| !profile.program.trim().is_empty())
        .or_else(|| config.profiles.first())
        .map(|profile| profile.name.clone())
        .unwrap_or_default();
}

/// Apply the same detected-profile merge and default-profile repair to each
/// external load, whether its snapshot came from a notification or a retry.
fn normalize_external_config(config: &mut Config) {
    let mut detected = detect_profiles();
    #[cfg(target_os = "windows")]
    detected.extend(platform::wsl_profiles());
    config.profiles = merge_profiles(
        std::mem::take(&mut config.profiles),
        detected,
        &config.hidden_profiles,
    );
    ensure_default_profile(config);
}

/// Load one selected path; `Config::load_from` intentionally supplies defaults
/// and recovery handling only for the file actually selected.
fn load_startup_config(path: &Path) -> Config {
    Config::load_from(path)
}

fn save_config_to_path(config: &Config, path: &Path) -> anyhow::Result<()> {
    config.save_to(path)
}

/// Reload exactly the selected file. Removal, malformed input and read errors
/// return control to `config_changed`, which retains all live Settings values.
fn load_external_config(path: &Path) -> anyhow::Result<Config> {
    Config::try_load_from(path)
}

fn is_own_config_save(file_exists: bool, loaded: &Config, last_saved: Option<&Config>) -> bool {
    file_exists && last_saved.is_some_and(|saved| saved == loaded)
}

/// Persist a valid local edit unless a real external edit is still deferred.
/// The caller updates its last-saved snapshot only after this returns true.
fn persist_current_config(
    config: &Config,
    path: &Path,
    pending_reload: Option<&PendingConfigReload>,
) -> anyhow::Result<bool> {
    if pending_reload.is_some() {
        // The external writer won the race. Do not let a stale in-memory
        // debounce replace its file before the shared reload path sees it.
        log::debug!("deferring to an external config change; skipping local save");
        return Ok(false);
    }
    // An empty name only exists while its text field is being edited. Keep
    // the last valid file rather than persisting an invalid profile.
    if config.has_empty_profile_name() {
        log::debug!("skipping config save while a profile name is empty");
        return Ok(false);
    }
    save_config_to_path(config, path)?;
    Ok(true)
}

/// Read one real watcher notification. A matching own-save snapshot is not an
/// external reload and must not block Settings' next local save. Other valid
/// snapshots are cached once; read or parse failures retry after deferral ends.
fn prepare_config_reload(
    path: PathBuf,
    last_saved: Option<&Config>,
) -> Option<PendingConfigReload> {
    let mut config = match load_external_config(&path) {
        Ok(config) => config,
        Err(_) => return Some(PendingConfigReload { path, config: None }),
    };
    if is_own_config_save(path.exists(), &config, last_saved) {
        return None;
    }
    normalize_external_config(&mut config);
    if is_own_config_save(path.exists(), &config, last_saved) {
        return None;
    }
    Some(PendingConfigReload {
        path,
        config: Some(config),
    })
}

fn config_reload_blocked(settings_active: bool, save_pending: bool) -> bool {
    settings_active || save_pending
}

fn cell_pixel(value: u32) -> u16 {
    u16::try_from(value.clamp(1, u32::from(u16::MAX))).unwrap_or(u16::MAX)
}

fn material_name(material: Material) -> &'static str {
    match material {
        Material::Mica => "Mica",
        Material::Acrylic => "Acrylic",
        Material::Solid => "Solid",
    }
}

fn next_material(material: Material) -> Material {
    match material {
        Material::Mica => Material::Acrylic,
        Material::Acrylic => Material::Solid,
        Material::Solid => Material::Mica,
    }
}

/// Record an explicit material choice. The request is always the chosen
/// material (including Solid); an earlier session fallback is abandoned so a
/// native choice retries immediately.
fn choose_material(requested: &mut Material, fallback: &mut bool, chosen: Material) {
    *requested = chosen;
    *fallback = false;
}

fn trim_copy(text: &str) -> String {
    text.split('\n')
        .map(|line| line.trim_end_matches([' ', '\r']))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_paste(text: &str, bracketed: bool) -> Vec<u8> {
    encode_paste(text, bracketed)
}

/// A pasted clipboard payload. Text wins whenever the clipboard offers it:
/// word processors put both an image and its caption on the clipboard, and the
/// user's text is what they meant to paste.
enum PastePayload {
    Text(String),
    Image(ImagePixels),
    /// An image clipboard that exceeded [`MAX_PASTE_PIXELS`]. Its pixels were
    /// never materialised, so only the dimensions reach the toast.
    TooLarge {
        width: u32,
        height: u32,
    },
}

/// Raw RGBA pixels read from the clipboard, kept independent of `arboard` so
/// the encoding helper stays pure and testable.
struct ImagePixels {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// One path as it should appear in a paste, or `None` when it cannot be quoted
/// safely.
///
/// Every path is double-quoted, which is right for cmd and PowerShell. Inside
/// double quotes, though, bash and zsh still expand `$`, backticks and `!`, cmd
/// still expands `%VAR%`, and with bracketed paste off a newline ends the line
/// so the rest of the name runs as a command. A path containing any of those, a
/// control character, an embedded `"`, or a non-UTF-8 name has no safe
/// single-word form, so it is skipped instead of pasting a wrong path.
fn dropped_path(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    if text
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '$' | '`' | '!' | '%'))
    {
        return None;
    }
    Some(quoted_path(text))
}

/// One path quoted as a single shell word, without the shell-hostile filter.
///
/// Callers must own the name: only [`dropped_path`] may be used for a path that
/// came from outside the process.
fn quoted_path(text: &str) -> String {
    format!("\"{text}\"")
}

/// The paste text for a drop and how many paths were skipped.
fn dropped_paths_text(paths: &[PathBuf]) -> (String, usize) {
    let mut text = String::new();
    let mut skipped = 0;
    for path in paths {
        match dropped_path(path) {
            Some(quoted) => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&quoted);
            }
            None => skipped += 1,
        }
    }
    (text, skipped)
}

/// Format generated paths with the same shell-safe rules as dropped paths.
fn staged_paths_text(paths: &[PathBuf]) -> (String, usize) {
    dropped_paths_text(paths)
}

/// Per-window cap for files handed to a shell. Reject later images instead of
/// deleting a path the consumer may still submit.
const MAX_STAGED_PASTE_BYTES: u64 = 512 * 1024 * 1024;
/// Charge at least one typical filesystem allocation unit per PNG so repeated
/// tiny images cannot bypass the aggregate disk budget through file overhead.
const STAGED_PASTE_FILE_OVERHEAD_BYTES: u64 = 4096;
const PASTE_STAGING_BUDGET_ERROR: &str =
    "Image staging reached its 512 MiB limit. Close this window to release staged images";

/// Keep temp scans and work within one dead owner's directory bounded.
const PASTE_PRUNE_SCAN_LIMIT: usize = 2000;
const PASTE_OWNER_PRUNE_SCAN_LIMIT: usize = 2000;

const PASTE_OWNER_DIR_PREFIX: &str = "illness-paste-owner-";
const PASTE_OWNER_MARKER: &str = ".owner.lock";
const PASTE_OWNER_PENDING_MARKER: &str = ".owner.pending";
const PASTE_OWNER_MARKER_MAGIC: &str = "ILLNESS_PASTE_OWNER_V1";

static NEXT_PASTE_OWNER_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// The locked marker distinguishes a live staging owner from crash leftovers.
#[derive(Debug)]
struct PasteOwner {
    dir: PathBuf,
    lock_path: PathBuf,
    pending_path: PathBuf,
    /// Held until every handed-out PNG has been removed.
    _lock_file: File,
}

#[derive(Debug)]
struct StagedPasteFile {
    path: PathBuf,
    budget_bytes: u64,
}

/// Image paths stay valid for a window's lifetime. A unique owner directory
/// isolates concurrent windows; its exclusive lock lets a later run remove
/// only files left behind after that exact owner exits or crashes.
#[derive(Debug)]
struct PasteStaging {
    dir: PathBuf,
    pid: u32,
    counter: u64,
    owner: Option<PasteOwner>,
    files: Vec<StagedPasteFile>,
    staged_bytes: u64,
}

impl PasteStaging {
    fn new() -> Self {
        Self {
            dir: std::env::temp_dir(),
            pid: std::process::id(),
            counter: 0,
            owner: None,
            files: Vec::new(),
            staged_bytes: 0,
        }
    }

    fn ensure_owner(&mut self) -> Result<(), String> {
        if self.owner.is_none() {
            self.owner = Some(create_paste_owner(&self.dir, self.pid)?);
        }
        Ok(())
    }

    /// The next candidate inside this owner's private directory. A collision
    /// is retried by `write_png` without touching the existing file.
    fn next_path(&mut self) -> Result<PathBuf, String> {
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| "ran out of unique image staging names".to_owned())?;
        let owner_dir = self
            .owner
            .as_ref()
            .map(|owner| owner.dir.clone())
            .ok_or_else(|| "image staging owner is unavailable".to_owned())?;
        Ok(owner_dir.join(format!("illness-paste-{}.png", self.counter)))
    }

    /// Exclusively create a shell-safe name. Once the byte budget is reached,
    /// later pastes fail visibly while all paths already sent remain readable.
    fn write_png(&mut self, bytes: &[u8]) -> Result<PathBuf, String> {
        let image_bytes =
            u64::try_from(bytes.len()).map_err(|_| "image staging size is too large".to_owned())?;
        let budget_bytes = image_bytes
            .checked_add(STAGED_PASTE_FILE_OVERHEAD_BYTES)
            .ok_or_else(|| PASTE_STAGING_BUDGET_ERROR.to_owned())?;
        let staged_bytes = self
            .staged_bytes
            .checked_add(budget_bytes)
            .filter(|total| *total <= MAX_STAGED_PASTE_BYTES)
            .ok_or_else(|| PASTE_STAGING_BUDGET_ERROR.to_owned())?;

        // The owner id contains only safe ASCII. Check the temp root before
        // creating any owner metadata or image files.
        let path_probe = self
            .dir
            .join("illness-paste-owner-1-1-1")
            .join("illness-paste-1.png");
        if dropped_path(&path_probe).is_none() {
            return Err(
                "the temporary path contains characters that cannot be safely quoted for the shell"
                    .to_owned(),
            );
        }

        self.ensure_owner()?;
        loop {
            let path = self.next_path()?;
            if dropped_path(&path).is_none() {
                return Err(
                    "the temporary path contains characters that cannot be safely quoted for the shell"
                        .to_owned(),
                );
            }

            let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.to_string()),
            };
            if let Err(error) = file.write_all(bytes) {
                drop(file);
                if let Err(remove_error) = std::fs::remove_file(&path)
                    && remove_error.kind() != std::io::ErrorKind::NotFound
                {
                    let partial_bytes = std::fs::metadata(&path)
                        .map(|metadata| metadata.len())
                        .unwrap_or(0)
                        .saturating_add(STAGED_PASTE_FILE_OVERHEAD_BYTES);
                    self.files.push(StagedPasteFile {
                        path,
                        budget_bytes: partial_bytes,
                    });
                    self.staged_bytes = self.staged_bytes.saturating_add(partial_bytes);
                }
                return Err(error.to_string());
            }
            drop(file);
            self.files.push(StagedPasteFile {
                path: path.clone(),
                budget_bytes,
            });
            self.staged_bytes = staged_bytes;
            return Ok(path);
        }
    }

    /// Delete this owner's staged files. Keep the lock marker if any file
    /// cannot be removed so a later startup can safely retry after a crash.
    fn discard(&mut self) {
        let mut remaining = Vec::new();
        for staged in self.files.drain(..) {
            match std::fs::remove_file(&staged.path) {
                Ok(()) => self.staged_bytes = self.staged_bytes.saturating_sub(staged.budget_bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.staged_bytes = self.staged_bytes.saturating_sub(staged.budget_bytes)
                }
                Err(_) => remaining.push(staged),
            }
        }
        self.files = remaining;

        if self.files.is_empty()
            && let Some(owner) = self.owner.take()
        {
            let dir = owner.dir.clone();
            let lock_path = owner.lock_path.clone();
            let pending_path = owner.pending_path.clone();
            drop(owner);
            let pending_removed = match std::fs::remove_file(pending_path) {
                Ok(()) => true,
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            };
            if pending_removed {
                let marker_removed = match std::fs::remove_file(lock_path) {
                    Ok(()) => true,
                    Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                };
                if marker_removed {
                    let _ = std::fs::remove_dir(dir);
                }
            }
        }
    }
}

impl Drop for PasteStaging {
    fn drop(&mut self) {
        self.discard();
    }
}

/// Create and lock a private owner directory before publishing its marker.
/// The pending file is invisible to the pruner; a rename publishes the
/// already-locked marker so cleanup cannot win an initialization
/// race and mistake a live owner for a crash leftover. Rename also works on
/// temp filesystems that do not support hard links.
fn create_paste_owner(root: &Path, pid: u32) -> Result<PasteOwner, String> {
    loop {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let sequence = NEXT_PASTE_OWNER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let id = format!("{pid:x}-{since_epoch:x}-{sequence:x}");
        let dir = root.join(format!("{PASTE_OWNER_DIR_PREFIX}{id}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }

        let pending_path = dir.join(PASTE_OWNER_PENDING_MARKER);
        let lock_path = dir.join(PASTE_OWNER_MARKER);
        let mut lock_file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&pending_path)
        {
            Ok(file) => file,
            Err(error) => {
                let _ = std::fs::remove_dir(&dir);
                return Err(error.to_string());
            }
        };

        match lock_file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                // Do not unlink a file another handle may have locked.
                drop(lock_file);
                return Err("could not acquire the image staging owner lock".to_owned());
            }
            Err(error) => {
                drop(lock_file);
                let _ = std::fs::remove_file(&pending_path);
                let _ = std::fs::remove_dir(&dir);
                return Err(error.to_string());
            }
        }

        let marker = format!("{PASTE_OWNER_MARKER_MAGIC}\n{id}\n");
        if let Err(error) = lock_file
            .write_all(marker.as_bytes())
            .and_then(|()| lock_file.sync_all())
        {
            drop(lock_file);
            let _ = std::fs::remove_file(&pending_path);
            let _ = std::fs::remove_dir(&dir);
            return Err(error.to_string());
        }
        if let Err(error) = std::fs::rename(&pending_path, &lock_path) {
            drop(lock_file);
            let _ = std::fs::remove_file(&pending_path);
            let _ = std::fs::remove_dir(&dir);
            return Err(error.to_string());
        }

        return Ok(PasteOwner {
            dir,
            lock_path,
            pending_path,
            _lock_file: lock_file,
        });
    }
}

fn paste_owner_id_from_dir_name(name: &str) -> Option<&str> {
    let id = name.strip_prefix(PASTE_OWNER_DIR_PREFIX)?;
    let mut parts = id.split('-');
    let valid_hex =
        |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_hexdigit());
    (parts.next().is_some_and(valid_hex)
        && parts.next().is_some_and(valid_hex)
        && parts.next().is_some_and(valid_hex)
        && parts.next().is_none())
    .then_some(id)
}

fn paste_owner_marker_matches(file: &mut File, id: &str) -> bool {
    if file
        .metadata()
        .map_or(true, |metadata| metadata.len() > 256)
        || file.seek(SeekFrom::Start(0)).is_err()
    {
        return false;
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents).is_ok()
        && contents == format!("{PASTE_OWNER_MARKER_MAGIC}\n{id}\n")
}

fn staged_paste_image_name(name: &str) -> bool {
    let Some(counter) = name
        .strip_prefix("illness-paste-")
        .and_then(|name| name.strip_suffix(".png"))
    else {
        return false;
    };
    !counter.is_empty() && counter.bytes().all(|byte| byte.is_ascii_digit())
}

/// Remove PNGs only from an owner directory whose marker lock can be acquired
/// and whose contents match its generated owner token. Failed deletions retain
/// the marker for a later retry.
fn prune_stale_paste_images(dir: &Path, max_entries: usize) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let entries: Vec<_> = entries.take(max_entries).flatten().collect();
    let mut pruned = 0;
    let mut owner_entry_budget = PASTE_OWNER_PRUNE_SCAN_LIMIT;

    for entry in entries {
        if owner_entry_budget == 0 {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(id) = paste_owner_id_from_dir_name(&name) else {
            continue;
        };

        let owner_dir = entry.path();
        let lock_path = owner_dir.join(PASTE_OWNER_MARKER);
        let pending_path = owner_dir.join(PASTE_OWNER_PENDING_MARKER);
        let marker_type =
            std::fs::symlink_metadata(&lock_path).map(|metadata| metadata.file_type());
        if !marker_type.is_ok_and(|kind| kind.is_file() && !kind.is_symlink()) {
            continue;
        }
        let Ok(mut lock_file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
            continue;
        };
        if lock_file.try_lock().is_err() || !paste_owner_marker_matches(&mut lock_file, id) {
            continue;
        }

        let Ok(inner_entries) = std::fs::read_dir(&owner_dir) else {
            continue;
        };
        let mut clean_entries = Vec::new();
        let mut complete = true;
        for item in inner_entries.take(owner_entry_budget + 1) {
            match item {
                Ok(inner) if clean_entries.len() < owner_entry_budget => clean_entries.push(inner),
                Ok(_) => complete = false,
                Err(_) => complete = false,
            }
        }
        owner_entry_budget = owner_entry_budget.saturating_sub(clean_entries.len());

        for inner in clean_entries {
            let Some(inner_name) = inner.file_name().to_str().map(str::to_owned) else {
                complete = false;
                continue;
            };
            if inner_name == PASTE_OWNER_MARKER || inner_name == PASTE_OWNER_PENDING_MARKER {
                continue;
            }
            let Ok(inner_type) = inner.file_type() else {
                complete = false;
                continue;
            };
            if !inner_type.is_file()
                || inner_type.is_symlink()
                || !staged_paste_image_name(&inner_name)
            {
                complete = false;
                continue;
            }
            match std::fs::remove_file(inner.path()) {
                Ok(()) => pruned += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => complete = false,
            }
        }

        if !complete {
            continue;
        }
        drop(lock_file);
        let pending_removed = match std::fs::remove_file(&pending_path) {
            Ok(()) => true,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if !pending_removed {
            continue;
        }
        let marker_removed = match std::fs::remove_file(&lock_path) {
            Ok(()) => true,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if marker_removed {
            let _ = std::fs::remove_dir(owner_dir);
        }
    }
    pruned
}

/// Largest clipboard image that is staged for a paste, in pixels. Encoding is
/// synchronous on the UI thread, so an unbounded clipboard image would stall
/// the frame.
const MAX_PASTE_PIXELS: u64 = 16_000_000;

/// Whether an image is small enough to encode without stalling the UI thread.
fn paste_image_fits(width: u32, height: u32) -> bool {
    u64::from(width) * u64::from(height) <= MAX_PASTE_PIXELS
}

/// The toast for an image clipboard over the cap.
fn paste_image_too_large(width: u32, height: u32) -> String {
    format!("Image is {width}x{height}; the paste limit is 16 megapixels")
}

/// Encode an RGBA buffer as a PNG. Split from the file write so a test can
/// check the bytes without touching disk. Rejects oversized images before
/// touching the buffer, and uses fast compression because the file is a
/// short-lived staging artifact.
fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if !paste_image_fits(width, height) {
        return Err(paste_image_too_large(width, height));
    }
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
        writer
            .write_image_data(rgba)
            .map_err(|error| error.to_string())?;
    }
    Ok(png_bytes)
}

type PasteEncodeResult = (u64, Result<Vec<u8>, String>);

fn resolve_encoded_paste(
    tabs: &[TabEntry],
    active: usize,
    staging: &mut PasteStaging,
    (tab_id, result): PasteEncodeResult,
) -> Result<PathBuf, String> {
    let png_bytes = result.map_err(|error| format!("Could not paste image: {error}"))?;
    let active_matches = matches!(
        tabs.get(active),
        Some(TabEntry::Terminal(tab))
            if tab.id == tab_id
                && tab
                    .session
                    .as_ref()
                    .is_some_and(|session| !session.is_exited())
    );
    if !active_matches {
        return Err("Image paste cancelled: active tab changed".to_owned());
    }
    staging
        .write_png(&png_bytes)
        .map_err(|error| format!("Could not paste image: {error}"))
}

/// Pick what a paste should carry. An empty or missing text selection yields to
/// an image; any real text beats an image.
fn choose_paste(text: Option<String>, image: Option<ImagePixels>) -> Option<PastePayload> {
    match text {
        Some(text) if !text.is_empty() => Some(PastePayload::Text(text)),
        _ => image.map(PastePayload::Image),
    }
}

/// Maximum clipboard bytes accepted for a single text paste.
const MAX_PASTE_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum OSC 52 clipboard write payload accepted from the active focused tab.
const MAX_OSC52_BYTES: usize = 1024 * 1024;

/// Read the clipboard once and decide between text and image.
///
/// A text read that fails only becomes an error when no image is available, so
/// an image-only clipboard is not reported as a clipboard failure.
fn read_clipboard_payload() -> Result<Option<PastePayload>, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
    let text_err = match clipboard.get_text() {
        Ok(text) if !text.is_empty() => {
            if text.len() > MAX_PASTE_TEXT_BYTES {
                return Err("Clipboard text exceeds the 8 MiB paste limit".to_owned());
            }
            return Ok(choose_paste(Some(text), None));
        }
        Ok(_) => None,
        Err(error) => Some(error),
    };
    match clipboard.get_image() {
        Ok(image) => {
            // Check the dimensions before `into_owned`: a 100 MP clipboard
            // image would otherwise allocate hundreds of MB just to be
            // rejected.
            let width = u32::try_from(image.width).unwrap_or(u32::MAX);
            let height = u32::try_from(image.height).unwrap_or(u32::MAX);
            if !paste_image_fits(width, height) {
                return Ok(Some(PastePayload::TooLarge { width, height }));
            }
            Ok(choose_paste(
                None,
                Some(ImagePixels {
                    width,
                    height,
                    rgba: image.bytes.into_owned(),
                }),
            ))
        }
        Err(_) => match text_err {
            Some(error) => Err(error.to_string()),
            None => Ok(None),
        },
    }
}

/// A secondary click pastes unless the child is receiving mouse reports; then
/// the click belongs to the child and Shift is the paste override.
fn right_click_pastes(child_reports_mouse: bool, shift: bool) -> bool {
    shift || !child_reports_mouse
}

fn window_title_for(title: Option<&str>) -> String {
    match title.filter(|title| !title.is_empty()) {
        Some(title) => format!("{title} — Illness"),
        None => "Illness".to_string(),
    }
}

/// ConPTY sometimes reports the executable path instead of a window title.
/// Fall back to the profile name when the raw value is empty or looks like a
/// program path rather than a user-facing title.
fn display_title(raw: &str, profile: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let is_program = trimmed.is_empty()
        || lower.ends_with(".exe")
        || lower.contains("\\powershell\\")
        || lower.contains("/powershell/");
    if is_program {
        profile.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Advance the search match counter, wrapping in either direction.
#[cfg(test)]
fn cycle_search(current: usize, total: usize, forward: bool) -> usize {
    if total == 0 {
        return 0;
    }
    if forward {
        current % total + 1
    } else if current <= 1 {
        total
    } else {
        current - 1
    }
}

/// Forward navigation resumes at the previous hit's exclusive end; reverse
/// navigation resumes at its start. Kept generic so the direction contract can
/// be tested without manufacturing private terminal reflow generations.
fn search_origin<T>(hit: Option<(T, T)>, forward: bool) -> Option<T> {
    hit.map(|(start, end)| if forward { end } else { start })
}

fn search_state(
    query: String,
    case_sensitive: bool,
    regex: bool,
    active: Option<SearchHit>,
) -> SearchState {
    SearchState {
        query,
        case_sensitive,
        regex,
        active,
        ..SearchState::default()
    }
}

fn invalid_search_state(
    query: String,
    case_sensitive: bool,
    regex: bool,
    error: String,
) -> SearchState {
    SearchState {
        query,
        case_sensitive,
        regex,
        error: Some(error),
        ..SearchState::default()
    }
}

#[cfg(test)]
fn count_visible_matches(snapshot: &illness_term::Snapshot, search: &SearchSpec) -> usize {
    illness_term::find_visible_matches(snapshot, search).len()
}

fn zoom_size(size: f32, delta: f32) -> f32 {
    if size.is_finite() {
        (size + delta).clamp(8.0, 40.0)
    } else {
        DEFAULT_FONT_SIZE
    }
}

fn wheel_zoom_direction(notches: f32) -> Option<f32> {
    if notches.is_finite() && notches.abs() >= 0.5 {
        Some(notches.signum())
    } else {
        None
    }
}

fn xterm_256_color(index: usize, theme: &Theme) -> Rgb {
    match index {
        0..=15 => theme.ansi[index],
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let offset = index - 16;
            Rgb::new(
                LEVELS[offset / 36],
                LEVELS[(offset / 6) % 6],
                LEVELS[offset % 6],
            )
        }
        232..=255 => {
            let level = (8 + (index - 232) * 10) as u8;
            Rgb::new(level, level, level)
        }
        _ => theme.ansi[index % 16],
    }
}

fn color_response(
    index: usize,
    theme: &Theme,
    dynamic: Option<Rgb>,
    format: Option<&illness_term::ColorFormatter>,
) -> String {
    let color = dynamic.unwrap_or_else(|| match index {
        256 => theme.fg,
        257 => theme.bg,
        258 => theme.cursor,
        palette => xterm_256_color(palette % 256, theme),
    });
    if let Some(format) = format {
        return format(color);
    }
    let prefix = match index {
        256 => "10".to_string(),
        257 => "11".to_string(),
        258 => "12".to_string(),
        palette => format!("4;{}", palette % 256),
    };
    let red = u16::from(color.r) * 257;
    let green = u16::from(color.g) * 257;
    let blue = u16::from(color.b) * 257;
    format!("\x1b]{prefix};rgb:{red:04x}/{green:04x}/{blue:04x}\x07")
}

/// Whether a theme background reads as dark.
///
/// Uses the classic 299/587/114 luminance weights. DEC mode 2031 only has two
/// answers, so the threshold sits at 128 and mid grey counts as dark, matching
/// what most TUIs assume.
fn scheme_is_dark(rgb: Rgb) -> bool {
    (u32::from(rgb.r) * 299 + u32::from(rgb.g) * 587 + u32::from(rgb.b) * 114) / 1000 <= 128
}

/// Whether a light/dark report still has to be written to a child.
///
/// The cache key is `(generation, dark)`: a theme flip changes `dark`, and every
/// enable of DEC mode 2031 changes `generation`. So a new TUI that re-pushes the
/// mode gets its first `CSI ? 997 n` even when the scheme is unchanged.
fn scheme_report_due(reported: Option<(u32, bool)>, generation: u32, dark: bool) -> bool {
    reported != Some((generation, dark))
}

fn removal_closes_window(remaining: usize) -> bool {
    remaining == 0
}

/// Count terminal tabs, ignoring the Settings tab.
///
/// Settings is a real slot in the tab strip but has no session to lose, so it
/// must not decide whether closing the window needs confirmation. Every
/// [`TabEntry::Terminal`] counts, including one whose spawn is pending or has
/// failed: it is still a tab the user sees.
fn terminal_tab_count(tabs: &[TabEntry]) -> usize {
    tabs.iter()
        .filter(|entry| matches!(entry, TabEntry::Terminal(_)))
        .count()
}

fn settings_return_index(tabs: &[TabEntry], last_terminal_id: Option<u64>) -> Option<usize> {
    last_terminal_id
        .and_then(|id| {
            tabs.iter()
                .position(|entry| matches!(entry, TabEntry::Terminal(tab) if tab.id == id))
        })
        .or_else(|| {
            tabs.iter()
                .position(|entry| matches!(entry, TabEntry::Terminal(_)))
        })
}

/// Terminate the child of every terminal tab, in tab order.
///
/// Visits every [`TabEntry::Terminal`] that has an attached session, whether or
/// not its shell has already exited, and returns how many pids were handed to
/// `terminate`. Settings has no child.
fn terminate_session_children(tabs: &[TabEntry], mut terminate: impl FnMut(u32)) -> usize {
    let mut terminated = 0;
    for entry in tabs {
        let TabEntry::Terminal(tab) = entry else {
            continue;
        };
        let Some(pid) = tab.session.as_ref().and_then(Session::child_pid) else {
            continue;
        };
        terminate(pid);
        terminated += 1;
    }
    terminated
}

/// Whether a window close request must be confirmed first.
///
/// One tab closes straight away. A disabled setting keeps today's behaviour,
/// and a close the user already confirmed must never prompt twice.
fn should_confirm_close(tab_count: usize, setting_enabled: bool, already_confirmed: bool) -> bool {
    setting_enabled && !already_confirmed && tab_count > 1
}

/// Whether a live shell should show the per-tab close confirmation.
///
/// `Some(false)` means a recognized interactive shell was verified to have no
/// descendants. Active descendants and unknown state stay conservative.
fn tab_close_requires_confirmation(active_descendants: Option<bool>) -> bool {
    active_descendants != Some(false)
}

/// Opaque, themed frame shared by the recovery card and tests.
fn recovery_frame(tokens: &Tokens) -> egui::Frame {
    egui::Frame::new()
        .fill(tokens.bg_elev)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(tokens.radius_md)
        .inner_margin(egui::Margin::symmetric(18, 14))
}

/// Lightweight card shown while a shell is unusually slow to attach.
///
/// It only offers Cancel, which closes the tab and cancels the worker. At the
/// hard deadline the tab switches to the normal recovery card, so there is
/// never an unexplained blank terminal with no action.
fn show_starting_card(
    ctx: &egui::Context,
    tokens: &Tokens,
    tab_id: u64,
    profile: &str,
    elapsed: Duration,
) -> Option<RecoveryAction> {
    let mut action = None;
    egui::Window::new("Starting shell")
        .id(Id::unique(("illness-starting", tab_id)))
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .frame(recovery_frame(tokens))
        .show(ctx, |ui| {
            ui.set_max_width(360.0);
            ui.label(
                egui::RichText::new(format!("Starting {profile}…"))
                    .size(tokens.font_body)
                    .color(tokens.text),
            );
            ui.add_space(tokens.gap_sm);
            ui.label(
                egui::RichText::new(format!(
                    "Waiting {:.1}s. A launch folder on an offline network share can delay this.",
                    elapsed.as_secs_f32()
                ))
                .size(tokens.font_small)
                .color(tokens.text_dim),
            );
            ui.add_space(tokens.gap_md);
            if ui.button("Cancel").clicked() {
                action = Some(RecoveryAction::Close);
            }
        });
    action
}

/// Centered recovery card for a shell that failed to start or exited during
/// startup. Returns the clicked action; the tab stays open until Close.
fn show_recovery_card(
    ctx: &egui::Context,
    tokens: &Tokens,
    tab_id: u64,
    profile: &str,
    title: &str,
    error: Option<&str>,
    exit_status: Option<i32>,
) -> Option<RecoveryAction> {
    let mut action = None;
    let failed_to_start = error.is_some();
    let window_title = if failed_to_start {
        "Shell failed to start"
    } else {
        "Shell ended"
    };
    egui::Window::new(window_title)
        .id(Id::unique(("illness-recovery", tab_id)))
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .frame(recovery_frame(tokens))
        .show(ctx, |ui| {
            ui.set_max_width(380.0);
            let heading = if failed_to_start {
                format!("{profile} could not start.")
            } else {
                format!("{profile} exited during startup.")
            };
            ui.label(
                egui::RichText::new(heading)
                    .size(tokens.font_body)
                    .color(tokens.text),
            );
            if !title.trim().is_empty() && !title.eq_ignore_ascii_case(profile) {
                ui.label(
                    egui::RichText::new(title)
                        .size(tokens.font_small)
                        .color(tokens.text_dim),
                );
            }
            ui.add_space(tokens.gap_sm);
            if let Some(error) = error {
                ui.label(
                    egui::RichText::new(error)
                        .size(tokens.font_small)
                        .color(tokens.text_dim),
                );
            } else {
                let reason = match exit_status {
                    Some(code) if code != 0 => format!("Exit code {code}."),
                    _ => "The shell closed before it could be used.".to_string(),
                };
                ui.label(
                    egui::RichText::new(reason)
                        .size(tokens.font_small)
                        .color(tokens.text_dim),
                );
            }
            ui.add_space(tokens.gap_sm);
            ui.label(
                egui::RichText::new(
                    "The saved profile may point at a missing or uninstalled program.",
                )
                .size(tokens.font_small)
                .color(tokens.text_dim),
            );
            ui.add_space(tokens.gap_md);
            ui.horizontal(|ui| {
                if ui.button("Restart").clicked() {
                    action = Some(RecoveryAction::Restart);
                }
                if ui.button("Settings").clicked() {
                    action = Some(RecoveryAction::Settings);
                }
                if ui.button("Close").clicked() {
                    action = Some(RecoveryAction::Close);
                }
            });
        });
    action
}

/// How long before [`Instant::now`] a tab's last PTY input arrived.
///
/// Used once, when the child exit event is handled: the result is stored on the
/// tab so a later frame cannot age it.
fn input_age(last_input_at: Option<Instant>, now: Instant) -> Option<Duration> {
    last_input_at.map(|at| now.saturating_duration_since(at))
}

/// Record a child exit on the tab the first time it is observed.
///
/// The exit status is stored when the event carries one, and the last input's
/// age is frozen at `now`. Later exit events keep the first measurement: the
/// input cannot get younger, and re-measuring on a later frame would read a
/// clock that has nothing to do with the exit.
fn note_child_exit(tab: &mut Tab, status: Option<i32>, now: Instant) {
    if let Some(status) = status {
        tab.exit_status = Some(status);
    }
    if tab.input_before_exit.is_none() {
        tab.input_before_exit = input_age(tab.last_input_at, now);
    }
}

/// The recovery decision for one exited tab, using the input age frozen when
/// the exit was handled.
fn should_keep_exited_tab(tab: &Tab, now: Instant) -> bool {
    needs_recovery(
        now.saturating_duration_since(tab.spawned_at),
        tab.user_acted,
        tab.exit_status,
        tab.input_before_exit,
        tab.line_submitted,
    )
}

/// Whether the last bytes written to the PTY completed a command line.
///
/// Trailing zero padding is ignored. A trailing `\r`/`\n` is a submitted line;
/// a buffer that is exactly EOT (`\x04`, Ctrl+D on an empty prompt) counts as
/// one too. Anything else is a keystroke or a control sequence, not a line.
fn completes_line(bytes: &[u8]) -> bool {
    if bytes == b"\x04" {
        return true;
    }
    matches!(
        bytes.iter().rev().find(|byte| **byte != 0),
        Some(b'\r' | b'\n')
    )
}

/// Whether an exited shell should be kept with a recovery card instead of
/// being removed.
///
/// An abnormal exit always keeps the tab for recovery, however old it is: a missing
/// status (`None`) is a race because the child-exit event may not have reached the UI
/// yet, and a non-zero status is a crash. Treating either as a normal exit silently
/// removed a long-lived tab.
///
/// Only a confirmed clean exit (`Some(0)`) uses the age/input heuristic: inside the
/// startup window it is recovery unless the user actually typed, and after the window
/// an unattended shell that exits is normal, not a broken profile.
///
/// `input_before_exit` is how long before the exit the last bytes reached the PTY,
/// measured when the exit event was handled. Recent input that did **not** complete a
/// line (`line_submitted == false`) is recovery: a TUI that quits on a bare keypress
/// used to be mistaken for a deliberate `exit` and lost its tab. A submitted command
/// line (`exit` + Enter) or EOT (Ctrl+D) is a deliberate exit and closes normally.
/// `None` input age means no input was seen and only the startup window applies.
fn needs_recovery(
    elapsed: Duration,
    user_acted: bool,
    exit_status: Option<i32>,
    input_before_exit: Option<Duration>,
    line_submitted: bool,
) -> bool {
    match exit_status {
        Some(0) => {
            (elapsed <= STARTUP_RECOVERY_WINDOW && !user_acted)
                || (input_before_exit.is_some_and(|age| age < RECENT_INPUT_WINDOW)
                    && !line_submitted)
        }
        Some(_) | None => true,
    }
}

/// New active strip index after removing `closing` from `remaining` entries.
fn next_active_after_close(active: usize, closing: usize, remaining: usize) -> usize {
    if remaining == 0 {
        0
    } else if closing < active {
        active - 1
    } else if closing == active {
        closing.min(remaining - 1)
    } else {
        active
    }
}

fn active_after_move(active: usize, from: usize, to: usize) -> usize {
    if active == from {
        to
    } else if from < active && to >= active {
        active - 1
    } else if from > active && to <= active {
        active + 1
    } else {
        active
    }
}

/// Gate for global shortcuts only. **Never** gate terminal bytes on this.
///
/// `text_edit_focused` is `Context::text_edit_focused()`, which egui
/// implements as "the focused widget is an actual `TextEdit`". Shortcuts must
/// yield to real typing (the search field, the palette query, Settings inputs)
/// so that is the right question here.
///
/// Do **not** substitute `Context::egui_wants_keyboard_input()`: it is true for
/// any focused widget. `TerminalView::show` calls `request_focus()` on the grid
/// as soon as the user clicks it, and egui keeps that focus across frames, so
/// that signal would leave this gate closed for the rest of the session and
/// kill every shortcut (Ctrl+Shift+T/W/P, Ctrl+, and Ctrl+Shift+F).
///
/// Terminal bytes use [`terminal_input_allowed`], which blocks only real text
/// entry. The two gates are intentionally separate; do not merge them.
fn shortcuts_allowed(overlay_open: bool, settings_active: bool, text_edit_focused: bool) -> bool {
    !overlay_open && !settings_active && !text_edit_focused
}

/// Search is non-modal once its query field loses focus. Other overlays keep
/// owning terminal input until they close.
fn terminal_overlay_blocks_input(kind: OverlayKind) -> bool {
    !matches!(kind, OverlayKind::None | OverlayKind::Search)
}

fn overlay_blocks_shortcuts(
    kind: OverlayKind,
    text_edit_focused: bool,
    search_keyboard_focused: bool,
) -> bool {
    match kind {
        OverlayKind::Search => text_edit_focused || search_keyboard_focused,
        OverlayKind::None => false,
        _ => true,
    }
}

/// Toast copy for a paste that an open overlay owns.
const PASTE_OVERLAY_TOAST: &str = "Close the overlay to paste";

/// Toast copy for a paste a real text field still owns after the terminal
/// could not take the keyboard.
const PASTE_TEXT_FIELD_TOAST: &str = "A text field has the keyboard; click the terminal to paste";

/// Toast copy for a paste while the active tab has no running shell (for
/// example the Settings tab). The text field keeps the keyboard.
const PASTE_NO_SESSION_TOAST: &str = "Open a terminal tab to paste";

/// What a paste must do about the keyboard this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteGate {
    Allowed,
    OverlayOpen,
    TextFieldOwnsKeyboard,
    /// A text field owns the keyboard and the active tab has no live shell.
    NoLiveSession,
}

/// A lingering `TextEdit` focus is not an overlay: Settings, a profile name
/// field, or the palette that closed in this same pass can leave the terminal's
/// widget focus behind. Only a real overlay refuses a paste; a text field is
/// handed to the terminal by the caller and pasted into, but only when the
/// active tab has a live shell to hand it to.
fn paste_gate(overlay_open: bool, text_edit_focused: bool, live_session: bool) -> PasteGate {
    if overlay_open {
        PasteGate::OverlayOpen
    } else if text_edit_focused {
        if live_session {
            PasteGate::TextFieldOwnsKeyboard
        } else {
            PasteGate::NoLiveSession
        }
    } else {
        PasteGate::Allowed
    }
}

/// Toast copy after a Reset Terminal request. `None` is the no-session case,
/// which cannot return without one, so it reports instead of panicking.
fn reset_terminal_toast(reset: Option<bool>) -> &'static str {
    match reset {
        Some(true) => "Cleared keyboard and mouse reports; restart a running app",
        Some(false) => "Nothing to reset",
        None => "No running terminal to reset",
    }
}

/// The toast for a file-hover edge: only 0→N toasts, so a drag that stays over
/// the window does not reset the toast deadline every frame.
fn hover_toast(seen: &mut usize, hovered: usize) -> Option<String> {
    let first = hovered > 0 && *seen == 0;
    *seen = hovered;
    if !first {
        return None;
    }
    Some(match hovered {
        1 => "Drop to paste this file's path".to_owned(),
        count => format!("Drop to paste these {count} paths"),
    })
}

/// UI tokens snapped for the current scale. Painters read `tokens.font_*`, so a
/// fractional size would land off the physical-pixel grid that
/// [`design::install`] uses for its own copy.
fn tokens_for(theme: &Theme, ppp: f32) -> Tokens {
    Tokens::from_theme(theme).snapped(ppp)
}

/// Runtime form of [`shortcuts_allowed`], shared by `ui()` and the focus tests.
///
/// Reading `Context::text_edit_focused()` here is deliberate: it keeps every
/// caller on the narrow "an actual `TextEdit` owns the keyboard" signal. A
/// call-site substitution with `egui_wants_keyboard_input()` would make the
/// focus tests fail instead of silently disabling shortcuts after the first
/// grid click.
fn shortcuts_gate(ctx: &egui::Context, overlay_open: bool, settings_active: bool) -> bool {
    shortcuts_allowed(overlay_open, settings_active, ctx.text_edit_focused())
}

/// Gate for writing encoded bytes to the active shell's PTY.
///
/// Blocks only an open overlay/menu, a shortcut that already consumed this
/// frame's key, a dead PTY, or a genuinely focused `TextEdit`. Widget focus
/// alone must not block: `TerminalView::show` focuses the grid when clicked and
/// the grid *is* the terminal. That is why this takes `text_edit_focused`
/// rather than `egui_wants_keyboard_input()`; the latter is true for any focused
/// widget and would silence the shell after the first click.
///
/// `settings_active` is not a parameter because a Settings tab and a terminal
/// tab cannot occupy the active tab at the same time; Settings never reaches
/// this gate.
fn terminal_input_allowed(
    overlay_open: bool,
    shortcut_used: bool,
    exited: bool,
    text_edit_focused: bool,
) -> bool {
    !overlay_open && !shortcut_used && !exited && !text_edit_focused
}

/// Whether an event carries bytes for the active shell.
///
/// Must match what [`TerminalView::encode_input`] consumes; anything else on an
/// idle frame must not allocate or take the terminal lock.
fn is_terminal_input_event(event: &Event) -> bool {
    matches!(
        event,
        Event::Key { pressed: true, .. }
            | Event::Text(_)
            | Event::Ime(egui::ImeEvent::Commit(_))
            | Event::Paste(_)
    )
}

/// Translate Ctrl+C/X/V into the clipboard events `TextEdit` listens for.
///
/// The app runs with `clipboard_shortcuts: false` so the terminal can keep
/// Ctrl+C as input; that also disables egui-winit's translation. When a text
/// field has focus, consume the key and synthesize the event instead.
fn route_clipboard_to_text_fields(ctx: &egui::Context) {
    if !ctx.text_edit_focused() {
        return;
    }

    let (mut copy, mut cut, mut paste) = (false, false, false);
    ctx.input_mut(|input| {
        input.events.retain(|event| {
            let Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
            else {
                return true;
            };
            if !(modifiers.ctrl || modifiers.command) || modifiers.alt {
                return true;
            }
            match key {
                Key::C => {
                    copy = true;
                    false
                }
                Key::X => {
                    cut = true;
                    false
                }
                Key::V => {
                    paste = true;
                    false
                }
                _ => true,
            }
        });
    });

    if cut || copy {
        ctx.input_mut(|input| {
            input
                .events
                .push(if cut { Event::Cut } else { Event::Copy });
        });
    }
    if paste {
        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
            Ok(text) if !text.is_empty() && text.len() <= MAX_PASTE_TEXT_BYTES => {
                ctx.input_mut(|input| input.events.push(Event::Paste(text)));
            }
            Ok(text) if text.len() > MAX_PASTE_TEXT_BYTES => {
                log::warn!("clipboard text exceeds 8 MiB paste limit");
            }
            Ok(_) => {}
            Err(error) => log::debug!("clipboard paste unavailable: {error}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    NewTab,
    CloseTab,
    NextTab,
    PrevTab,
    SelectTab(usize),
    Palette,
    Search,
    Settings,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Copy,
    Paste,
}

/// Remove matching key presses and return the initial, non-repeat actions.
/// Repeats and composition-time chords are consumed without executing, so they
/// cannot reach the terminal as control letters. `None` means no chord matched.
fn take_shortcuts(
    events: &mut Vec<Event>,
    bindings: &std::collections::BTreeMap<String, String>,
    composing: bool,
) -> Option<Vec<Shortcut>> {
    let mut consumed = false;
    let mut actions = Vec::new();
    events.retain(|event| {
        let Event::Key {
            key,
            pressed: true,
            repeat,
            modifiers,
            ..
        } = event
        else {
            return true;
        };
        let Some(shortcut) = shortcut_for(*key, *modifiers, bindings) else {
            return true;
        };
        consumed = true;
        if !repeat && !composing {
            actions.push(shortcut);
        }
        false
    });
    consumed.then_some(actions)
}

/// Consume only the Settings chord so it can always return from Settings,
/// including while a settings text field holds focus. `Some(false)` means a
/// repeat or IME-time chord was consumed without triggering the action.
fn take_settings_shortcut(
    events: &mut Vec<Event>,
    bindings: &std::collections::BTreeMap<String, String>,
    composing: bool,
) -> Option<bool> {
    let mut consumed = false;
    let mut fire = false;
    events.retain(|event| {
        let Event::Key {
            key,
            pressed: true,
            repeat,
            modifiers,
            ..
        } = event
        else {
            return true;
        };
        if shortcut_for(*key, *modifiers, bindings) != Some(Shortcut::Settings) {
            return true;
        }
        consumed = true;
        fire |= !repeat && !composing;
        false
    });
    consumed.then_some(fire)
}

fn shortcut_action(action_id: &str) -> Option<Shortcut> {
    match action_id {
        "new-tab" => Some(Shortcut::NewTab),
        "close-tab" => Some(Shortcut::CloseTab),
        "next-tab" => Some(Shortcut::NextTab),
        "prev-tab" => Some(Shortcut::PrevTab),
        "select-tab-1" => Some(Shortcut::SelectTab(0)),
        "select-tab-2" => Some(Shortcut::SelectTab(1)),
        "select-tab-3" => Some(Shortcut::SelectTab(2)),
        "select-tab-4" => Some(Shortcut::SelectTab(3)),
        "select-tab-5" => Some(Shortcut::SelectTab(4)),
        "select-tab-6" => Some(Shortcut::SelectTab(5)),
        "select-tab-7" => Some(Shortcut::SelectTab(6)),
        "select-tab-8" => Some(Shortcut::SelectTab(7)),
        "select-tab-9" => Some(Shortcut::SelectTab(8)),
        "palette" => Some(Shortcut::Palette),
        "search" => Some(Shortcut::Search),
        "settings" => Some(Shortcut::Settings),
        "zoom-in" => Some(Shortcut::ZoomIn),
        "zoom-out" => Some(Shortcut::ZoomOut),
        "zoom-reset" => Some(Shortcut::ZoomReset),
        "copy" => Some(Shortcut::Copy),
        "paste" => Some(Shortcut::Paste),
        _ => None,
    }
}

/// Canonical name shared with `illness_core::parse_chord`.
fn shortcut_key_name(key: Key) -> Option<&'static str> {
    match key {
        Key::ArrowUp => Some("up"),
        Key::ArrowDown => Some("down"),
        Key::ArrowLeft => Some("left"),
        Key::ArrowRight => Some("right"),
        Key::Enter => Some("enter"),
        Key::Escape => Some("escape"),
        Key::Tab => Some("tab"),
        Key::Space => Some("space"),
        Key::Backspace => Some("backspace"),
        Key::Insert => Some("insert"),
        Key::Delete => Some("delete"),
        Key::Home => Some("home"),
        Key::End => Some("end"),
        Key::PageUp => Some("page-up"),
        Key::PageDown => Some("page-down"),
        Key::Comma => Some(","),
        Key::Minus => Some("-"),
        Key::Equals => Some("="),
        Key::Plus => Some("plus"),
        Key::Period => Some("."),
        Key::Semicolon => Some(";"),
        Key::Slash => Some("/"),
        Key::Backslash => Some("\\"),
        Key::Quote => Some("'"),
        Key::Backtick => Some("`"),
        Key::OpenBracket => Some("["),
        Key::CloseBracket => Some("]"),
        Key::Num0 => Some("0"),
        Key::Num1 => Some("1"),
        Key::Num2 => Some("2"),
        Key::Num3 => Some("3"),
        Key::Num4 => Some("4"),
        Key::Num5 => Some("5"),
        Key::Num6 => Some("6"),
        Key::Num7 => Some("7"),
        Key::Num8 => Some("8"),
        Key::Num9 => Some("9"),
        Key::A => Some("a"),
        Key::B => Some("b"),
        Key::C => Some("c"),
        Key::D => Some("d"),
        Key::E => Some("e"),
        Key::F => Some("f"),
        Key::G => Some("g"),
        Key::H => Some("h"),
        Key::I => Some("i"),
        Key::J => Some("j"),
        Key::K => Some("k"),
        Key::L => Some("l"),
        Key::M => Some("m"),
        Key::N => Some("n"),
        Key::O => Some("o"),
        Key::P => Some("p"),
        Key::Q => Some("q"),
        Key::R => Some("r"),
        Key::S => Some("s"),
        Key::T => Some("t"),
        Key::U => Some("u"),
        Key::V => Some("v"),
        Key::W => Some("w"),
        Key::X => Some("x"),
        Key::Y => Some("y"),
        Key::Z => Some("z"),
        Key::F1 => Some("f1"),
        Key::F2 => Some("f2"),
        Key::F3 => Some("f3"),
        Key::F4 => Some("f4"),
        Key::F5 => Some("f5"),
        Key::F6 => Some("f6"),
        Key::F7 => Some("f7"),
        Key::F8 => Some("f8"),
        Key::F9 => Some("f9"),
        Key::F10 => Some("f10"),
        Key::F11 => Some("f11"),
        Key::F12 => Some("f12"),
        Key::F13 => Some("f13"),
        Key::F14 => Some("f14"),
        Key::F15 => Some("f15"),
        Key::F16 => Some("f16"),
        Key::F17 => Some("f17"),
        Key::F18 => Some("f18"),
        Key::F19 => Some("f19"),
        Key::F20 => Some("f20"),
        Key::F21 => Some("f21"),
        Key::F22 => Some("f22"),
        Key::F23 => Some("f23"),
        Key::F24 => Some("f24"),
        _ => None,
    }
}

fn format_display_chord(chord: &str) -> String {
    chord
        .split('+')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Resolve a chord through Config's stable action ids. Modifier sets are exact.
/// Legacy console aliases and Ctrl+Shift+Plus remain separate from custom maps.
fn shortcut_for(
    key: Key,
    modifiers: Modifiers,
    bindings: &std::collections::BTreeMap<String, String>,
) -> Option<Shortcut> {
    let ctrl = modifiers.ctrl || modifiers.command;
    if key == Key::Insert && modifiers.shift_only() {
        return Some(Shortcut::Paste);
    }
    if key == Key::Insert && ctrl && !modifiers.alt && !modifiers.shift {
        return Some(Shortcut::Copy);
    }
    if key == Key::Plus && ctrl && !modifiers.alt {
        return Some(Shortcut::ZoomIn);
    }

    let mut chord = String::new();
    if ctrl {
        chord.push_str("ctrl+");
    }
    if modifiers.alt {
        chord.push_str("alt+");
    }
    if modifiers.shift {
        chord.push_str("shift+");
    }
    chord.push_str(shortcut_key_name(key)?);

    // Catalog order makes conflicting user chords deterministic and avoids
    // executing two actions for one key press.
    illness_core::binding_actions()
        .iter()
        .find(|action| {
            bindings
                .get(action.id())
                .is_some_and(|bound| *bound == chord)
        })
        .and_then(|action| shortcut_action(action.id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl() -> Modifiers {
        Modifiers {
            alt: false,
            ctrl: true,
            shift: false,
            mac_cmd: false,
            command: true,
        }
    }

    fn ctrl_shift() -> Modifiers {
        Modifiers {
            shift: true,
            ..ctrl()
        }
    }

    fn shift() -> Modifiers {
        Modifiers {
            shift: true,
            ..Modifiers::default()
        }
    }

    fn profile(name: &str) -> Profile {
        Profile {
            name: name.to_string(),
            program: "pwsh.exe".to_string(),
            args: Vec::new(),
            accent: Rgb::new(0x7e, 0xe7, 0x87),
        }
    }

    fn cache_key(name: &str, digest: u64) -> backdrop::CacheKey {
        backdrop::CacheKey::Image {
            path: std::path::PathBuf::from(name),
            modified: None,
            len: Some(16),
            digest: Some(digest),
        }
    }

    #[test]
    fn settings_tab_does_not_count_toward_close_confirmation() {
        let terminal = || TabEntry::Terminal(Box::new(Tab::pending(1, &Profile::default(), None)));
        let tabs = vec![
            terminal(),
            TabEntry::Settings,
            TabEntry::Terminal(Box::new(Tab::pending(2, &Profile::default(), None))),
        ];
        assert_eq!(terminal_tab_count(&tabs), 2);
        assert!(
            should_confirm_close(terminal_tab_count(&tabs), true, false),
            "two shells plus Settings is two sessions, so it prompts"
        );

        // One shell plus Settings must take the single-tab fast path.
        let one_terminal = vec![terminal(), TabEntry::Settings];
        assert_eq!(terminal_tab_count(&one_terminal), 1);
        assert!(
            !should_confirm_close(terminal_tab_count(&one_terminal), true, false),
            "Settings alone must not turn one shell into a close prompt"
        );
        // Settings alone is not a terminal tab at all.
        assert_eq!(terminal_tab_count(&[TabEntry::Settings]), 0);
        assert!(!should_confirm_close(0, true, false));
    }

    #[test]
    fn settings_return_prefers_the_last_terminal_then_falls_back_to_any_terminal() {
        let tabs = vec![live_tab(11), TabEntry::Settings, live_tab(22)];
        assert_eq!(settings_return_index(&tabs, Some(22)), Some(2));
        assert_eq!(
            settings_return_index(&tabs, Some(99)),
            Some(0),
            "a closed remembered terminal falls back to the first remaining shell"
        );
        assert_eq!(settings_return_index(&[TabEntry::Settings], None), None);
    }

    #[test]
    fn hard_exit_terminates_every_terminal_session_including_exited_ones() {
        let mut live = Tab::pending(1, &Profile::default(), None);
        live.session = Some(Session::without_pty(20, 5, Some(4242)));
        let mut exited = Tab::pending(2, &Profile::default(), None);
        let exited_session = Session::without_pty(20, 5, Some(5151));
        exited_session.mark_exited();
        exited.session = Some(exited_session);
        // A tab still waiting for its shell, and a session without a pid, are
        // skipped rather than treated as failures.
        let pending = Tab::pending(3, &Profile::default(), None);
        let tabs = vec![
            TabEntry::Terminal(Box::new(live)),
            TabEntry::Settings,
            TabEntry::Terminal(Box::new(exited)),
            TabEntry::Terminal(Box::new(pending)),
        ];

        let mut visited = Vec::new();
        let terminated = terminate_session_children(&tabs, |pid| visited.push(pid));
        assert_eq!(terminated, 2);
        assert_eq!(
            visited,
            vec![4242, 5151],
            "an exited shell is still terminated; a skipped one would orphan"
        );
    }

    fn live_tab(id: u64) -> TabEntry {
        let mut tab = Tab::pending(id, &Profile::default(), None);
        tab.session = Some(Session::without_pty(20, 5, Some(4242)));
        TabEntry::Terminal(Box::new(tab))
    }

    #[test]
    fn live_tab_close_requests_confirmation_without_removing_the_session() {
        let mut tabs = vec![live_tab(41)];
        let mut active = 0;
        let mut overlays = OverlayState::default();

        let outcome = IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0);

        assert_eq!(tabs.len(), 1, "the first close request removed a live tab");
        let TabEntry::Terminal(tab) = &tabs[0] else {
            panic!("the live terminal tab was replaced");
        };
        assert_eq!(tab.id, 41);
        assert!(
            tab.session
                .as_ref()
                .is_some_and(|session| !session.is_exited()),
            "the pending confirmation lost its live session"
        );
        assert_eq!(active, 0);
        assert_eq!(overlays.kind, OverlayKind::ConfirmCloseTab(41));
        assert_eq!(
            outcome,
            TabCloseOutcome::Unchanged,
            "the last live terminal must not emit a window-close transition"
        );
    }

    #[test]
    fn idle_shell_close_is_immediate_but_active_or_unknown_stays_confirmed() {
        assert!(
            !tab_close_requires_confirmation(Some(false)),
            "a recognized idle interactive shell has no user work to protect"
        );
        assert!(
            tab_close_requires_confirmation(Some(true)),
            "a shell with a running descendant must remain protected"
        );
        assert!(
            tab_close_requires_confirmation(None),
            "custom shells and unavailable process snapshots stay conservative"
        );
    }

    #[test]
    fn command_profile_close_stays_confirmed_without_child_processes() {
        let profile = Profile {
            name: "PowerShell script".to_string(),
            program: "pwsh.exe".to_string(),
            args: vec!["-File".to_string(), "long-running.ps1".to_string()],
            ..Profile::default()
        };
        let mut tab = Tab::pending(42, &profile, None);
        tab.session = Some(Session::without_pty(20, 5, Some(u32::MAX)));
        let mut tabs = vec![TabEntry::Terminal(Box::new(tab))];
        let mut active = 0;
        let mut overlays = OverlayState::default();

        IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0);

        assert_eq!(
            overlays.kind,
            OverlayKind::ConfirmCloseTab(42),
            "script profiles are not treated as idle interactive shells"
        );
        assert_eq!(tabs.len(), 1);
    }

    fn exited_tab(id: u64) -> TabEntry {
        let mut tab = Tab::pending(id, &Profile::default(), None);
        let session = Session::without_pty(20, 5, Some(4242));
        session.mark_exited();
        tab.session = Some(session);
        TabEntry::Terminal(Box::new(tab))
    }

    fn terminal_ids(tabs: &[TabEntry]) -> Vec<u64> {
        tabs.iter()
            .filter_map(|entry| match entry {
                TabEntry::Terminal(tab) => Some(tab.id),
                TabEntry::Settings => None,
            })
            .collect()
    }

    #[test]
    fn exited_tab_close_remains_immediate() {
        let mut tabs = vec![exited_tab(9)];
        let mut active = 0;
        let mut overlays = OverlayState::default();

        let outcome = IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0);

        assert_eq!(outcome, TabCloseOutcome::Removed { close_window: true });
        assert!(tabs.is_empty());
        assert_eq!(overlays.kind, OverlayKind::None);
    }

    #[test]
    fn unattached_tab_close_remains_immediate() {
        let mut tabs = vec![TabEntry::Terminal(Box::new(Tab::pending(
            10,
            &Profile::default(),
            None,
        )))];
        let mut active = 0;
        let mut overlays = OverlayState::default();

        let outcome = IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0);

        assert_eq!(outcome, TabCloseOutcome::Removed { close_window: true });
        assert!(tabs.is_empty());
        assert_eq!(overlays.kind, OverlayKind::None);
    }

    #[test]
    fn confirmed_tab_close_targets_stable_id_after_reorder() {
        let mut tabs = vec![live_tab(11), live_tab(22), TabEntry::Settings];
        let mut active = 1;
        let mut overlays = OverlayState::default();
        assert_eq!(
            IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 1),
            TabCloseOutcome::Unchanged
        );
        assert_eq!(overlays.kind, OverlayKind::ConfirmCloseTab(22));

        tabs.swap(0, 1);
        active = 1;
        let outcome = IllnessApp::confirm_close_tab(&mut tabs, &mut active, &mut overlays, 22);

        assert_eq!(
            outcome,
            TabCloseOutcome::Removed {
                close_window: false
            }
        );
        assert_eq!(terminal_ids(&tabs), vec![11]);
        assert!(matches!(tabs.last(), Some(TabEntry::Settings)));
        assert_eq!(active, 0, "closing before the active tab shifts it left");
        assert_eq!(overlays.kind, OverlayKind::None);
    }

    #[test]
    fn last_live_tab_closes_window_only_after_confirmation() {
        let mut tabs = vec![live_tab(41)];
        let mut active = 0;
        let mut overlays = OverlayState::default();
        assert_eq!(
            IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0),
            TabCloseOutcome::Unchanged
        );
        assert_eq!(tabs.len(), 1);

        let outcome = IllnessApp::confirm_close_tab(&mut tabs, &mut active, &mut overlays, 41);

        assert_eq!(outcome, TabCloseOutcome::Removed { close_window: true });
        assert!(tabs.is_empty());
        assert_eq!(active, 0);
        assert_eq!(overlays.kind, OverlayKind::None);
    }

    #[test]
    fn cancelled_tab_close_preserves_the_same_live_session() {
        let mut tabs = vec![live_tab(11), live_tab(22)];
        let mut active = 0;
        let mut overlays = OverlayState::default();
        IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0);
        let session = match &tabs[0] {
            TabEntry::Terminal(tab) => tab.session.as_ref().expect("live fixture session"),
            TabEntry::Settings => unreachable!(),
        };
        let session_identity: *const Session = session;

        assert!(IllnessApp::cancel_close_tab(&mut overlays, 11));

        assert_eq!(terminal_ids(&tabs), vec![11, 22]);
        let TabEntry::Terminal(tab) = &tabs[0] else {
            unreachable!()
        };
        let preserved = tab.session.as_ref().expect("cancelled session");
        assert!(std::ptr::eq(preserved, session_identity));
        assert!(!preserved.is_exited());
        assert_eq!(active, 0);
        assert_eq!(overlays.kind, OverlayKind::None);
    }

    #[test]
    fn accesskit_tab_confirmation_commits_after_card_closes() {
        use egui::accesskit::{Action as NativeAction, ActionRequest, Role, TreeId};

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        fonts::install(&ctx);
        let tokens = Tokens::default();
        let mut config = Config::default();
        let mut overlays = OverlayState {
            kind: OverlayKind::ConfirmCloseTab(11),
            ..Default::default()
        };
        let mut draw = |events: Vec<egui::Event>| {
            let mut actions = Vec::new();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(960.0, 540.0))),
                    events,
                    ..Default::default()
                },
                |_| {
                    actions =
                        overlays::show(&ctx, &mut overlays, &tokens, &mut config, &[], &[], 2);
                },
            );
            let native_update = output.platform_output.accesskit_update.take();
            output.drop_without_applying_deltas();
            (actions, native_update)
        };

        let _ = draw(Vec::new());
        let (_, initial_update) = draw(Vec::new());
        let target_node = initial_update
            .and_then(|update| {
                update.nodes.into_iter().find_map(|(id, node)| {
                    (node.role() == Role::Button && node.label() == Some("Close Tab")).then_some(id)
                })
            })
            .expect("real native Close Tab node");
        let (actions, _) = draw(vec![egui::Event::AccessKitActionRequest(ActionRequest {
            action: NativeAction::Click,
            target_tree: TreeId::ROOT,
            target_node,
            data: None,
        })]);
        drop(draw);

        let tab_id = match actions.as_slice() {
            [Action::ConfirmCloseTab(id)] => *id,
            other => panic!("unexpected native close actions: {other:?}"),
        };
        assert_eq!(overlays.kind, OverlayKind::ConfirmCloseTab(tab_id));
        let mut tabs = vec![live_tab(11), live_tab(22)];
        let mut active = 0;
        let other_session = match &tabs[1] {
            TabEntry::Terminal(tab) => {
                tab.session.as_ref().expect("other live session") as *const Session
            }
            TabEntry::Settings => unreachable!(),
        };

        let outcome = IllnessApp::confirm_close_tab(&mut tabs, &mut active, &mut overlays, tab_id);

        assert_eq!(
            outcome,
            TabCloseOutcome::Removed {
                close_window: false
            }
        );
        assert_eq!(terminal_ids(&tabs), vec![22]);
        assert_eq!(active, 0);
        let TabEntry::Terminal(other) = &tabs[0] else {
            unreachable!()
        };
        let preserved = other.session.as_ref().expect("preserved live session");
        assert!(std::ptr::eq(preserved, other_session));
        assert!(!preserved.is_exited());
    }

    #[test]
    fn duplicate_tab_close_actions_cannot_affect_a_newer_pending_tab() {
        let mut tabs = vec![live_tab(11), live_tab(22)];
        let mut active = 0;
        let mut overlays = OverlayState::default();
        IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0);
        assert_eq!(
            IllnessApp::confirm_close_tab(&mut tabs, &mut active, &mut overlays, 11),
            TabCloseOutcome::Removed {
                close_window: false
            }
        );
        IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0);
        assert_eq!(overlays.kind, OverlayKind::ConfirmCloseTab(22));

        assert_eq!(
            IllnessApp::confirm_close_tab(&mut tabs, &mut active, &mut overlays, 11),
            TabCloseOutcome::Unchanged
        );
        assert!(!IllnessApp::cancel_close_tab(&mut overlays, 11));

        assert_eq!(terminal_ids(&tabs), vec![22]);
        assert_eq!(overlays.kind, OverlayKind::ConfirmCloseTab(22));
        let TabEntry::Terminal(tab) = &tabs[0] else {
            unreachable!()
        };
        assert!(!tab.session.as_ref().expect("newer session").is_exited());
    }

    #[test]
    fn tab_close_requests_and_actions_preserve_window_confirmation() {
        let mut tabs = vec![live_tab(11), live_tab(22)];
        let mut active = 0;
        let mut overlays = OverlayState {
            kind: OverlayKind::ConfirmClose,
            ..Default::default()
        };

        assert_eq!(
            IllnessApp::request_close_tab(&mut tabs, &mut active, &mut overlays, 0),
            TabCloseOutcome::Unchanged
        );
        assert_eq!(
            IllnessApp::confirm_close_tab(&mut tabs, &mut active, &mut overlays, 11),
            TabCloseOutcome::Unchanged
        );
        assert!(!IllnessApp::cancel_close_tab(&mut overlays, 11));

        assert_eq!(terminal_ids(&tabs), vec![11, 22]);
        assert_eq!(overlays.kind, OverlayKind::ConfirmClose);
    }

    #[test]
    fn close_confirmation_needs_tabs_setting_and_no_confirmation() {
        assert!(
            !should_confirm_close(1, true, false),
            "a single tab closes immediately"
        );
        assert!(
            should_confirm_close(2, true, false),
            "two tabs ask before closing"
        );
        assert!(
            !should_confirm_close(2, false, false),
            "the disabled setting keeps the old close path"
        );
        assert!(
            !should_confirm_close(2, true, true),
            "an already confirmed close must not prompt again"
        );
    }

    #[test]
    fn merge_keeps_saved_profiles_first() {
        let saved = vec![profile("Mine")];
        let detected = vec![profile("Command Prompt")];
        let merged = merge_profiles(saved, detected, &[]);
        assert_eq!(
            merged
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>(),
            ["Mine", "Command Prompt"]
        );
    }

    #[test]
    fn merge_saved_wins_on_same_name() {
        let mut saved = profile("PowerShell");
        saved.program = "custom-pwsh.exe".to_string();
        let mut detected = profile("powershell");
        detected.program = "detected-pwsh.exe".to_string();

        let merged = merge_profiles(vec![saved], vec![detected], &[]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "PowerShell");
        assert_eq!(merged[0].program, "custom-pwsh.exe");
    }

    #[test]
    fn merge_appends_missing_detected_profiles() {
        let saved = vec![profile("PowerShell")];
        let detected = vec![
            profile("PowerShell"),
            profile("Command Prompt"),
            profile("Ubuntu"),
        ];

        let merged = merge_profiles(saved, detected, &[]);
        assert_eq!(
            merged
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>(),
            ["PowerShell", "Command Prompt", "Ubuntu"]
        );
    }

    #[test]
    fn merge_uses_detected_without_saved_profiles() {
        let merged = merge_profiles(Vec::new(), vec![profile("PowerShell")], &[]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "PowerShell");
    }

    #[test]
    fn merge_does_not_readd_hidden_detected_profiles() {
        let detected = vec![
            profile("PowerShell"),
            profile("Windows PowerShell"),
            profile("Command Prompt"),
        ];
        let hidden = vec!["powershell".to_string(), "COMMAND PROMPT".to_string()];

        let merged = merge_profiles(Vec::new(), detected, &hidden);
        assert_eq!(
            merged
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>(),
            ["Windows PowerShell"]
        );
    }

    #[test]
    fn merge_deduplicates_saved_profiles() {
        let saved = vec![profile("Mine"), profile("mine")];
        let merged = merge_profiles(saved, Vec::new(), &[]);
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn ensure_default_repairs_missing_names_but_not_empty_programs() {
        let mut config = Config {
            profiles: vec![
                Profile {
                    program: String::new(),
                    ..profile("Broken")
                },
                profile("PowerShell"),
            ],
            default_profile: "Broken".to_string(),
            ..Config::default()
        };

        // The name exists, so an empty Program field must not repoint the shell.
        ensure_default_profile(&mut config);
        assert_eq!(config.default_profile, "Broken");

        let mut missing = Config {
            profiles: vec![profile("PowerShell")],
            default_profile: "missing".to_string(),
            ..Config::default()
        };
        ensure_default_profile(&mut missing);
        assert_eq!(missing.default_profile, "PowerShell");

        let mut empty = Config {
            default_profile: "missing".to_string(),
            ..Config::default()
        };
        ensure_default_profile(&mut empty);
        assert!(empty.default_profile.is_empty());
    }

    #[test]
    fn reload_success_and_error() {
        static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "illness-app-reload-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create isolated config directory");
        let path = dir.join("config.toml");
        std::fs::write(&path, "font_size = 21.0\n").expect("write valid config");
        let config = load_external_config(&path).expect("reload valid external config");
        assert_eq!(config.font_size, 21.0);

        std::fs::write(&path, "font_size = [\n").expect("write malformed config");
        assert!(load_external_config(&path).is_err());
        assert_eq!(
            config.font_size, 21.0,
            "the live value remains owned by the caller"
        );

        std::fs::remove_file(&path).expect("remove external config");
        assert!(
            load_external_config(&path).is_err(),
            "removal is an unavailable external file, not permission to reset live Settings"
        );
        assert_eq!(
            config.font_size, 21.0,
            "removal leaves live values untouched"
        );
        let defaults = Config::default();
        assert!(config_reload_blocked(true, false));
        assert!(config_reload_blocked(false, true));
        assert!(!config_reload_blocked(false, false));

        let edited = Config {
            font_size: 23.0,
            ..config.clone()
        };
        assert!(
            is_own_config_save(true, &config, Some(&config)),
            "a delayed notification for our bytes must not erase newer live edits"
        );
        assert!(!is_own_config_save(true, &edited, Some(&config)));
        assert!(
            !is_own_config_save(false, &defaults, Some(&defaults)),
            "removal is external even when defaults equal the last saved values"
        );
        assert_ne!(edited, config);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn own_save_notification_allows_next_edit_without_weakening_external_guard() {
        static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "illness-repeat-settings-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("nested").join("settings-repeat.toml");
        let mut first = Config {
            theme: "Light".to_owned(),
            ..Config::default()
        };
        normalize_external_config(&mut first);
        save_config_to_path(&first, &path).expect("save the first real Settings edit");
        let mut second = first.clone();
        second.theme = "Nord".to_owned();

        let notification = prepare_config_reload(path.clone(), Some(&first));
        assert!(
            persist_current_config(&second, &path, notification.as_ref())
                .expect("the repeat-edit save should not return a write error"),
            "an own-save notification must not block the next Settings edit"
        );
        assert_eq!(
            load_external_config(&path)
                .expect("read the persisted second edit")
                .theme,
            "Nord"
        );

        let external = Config {
            font_size: 21.0,
            ..second.clone()
        };
        save_config_to_path(&external, &path).expect("write a real external edit");
        let external_notification = prepare_config_reload(path.clone(), Some(&second));
        let mut newer_local = second;
        newer_local.font_size = 26.0;
        assert!(
            !persist_current_config(&newer_local, &path, external_notification.as_ref())
                .expect("a deferred external edit is not a write error"),
            "a genuinely external update must still prevent a stale local overwrite"
        );
        assert_eq!(
            load_external_config(&path)
                .expect("the deferred external contents remain on disk")
                .font_size,
            21.0
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn selected_config_path_is_used_for_real_loading_and_saving() {
        static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "illness-selected-config-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("nested").join("custom.toml");
        let mut config = Config {
            font_size: 22.0,
            ..Config::default()
        };
        save_config_to_path(&config, &path).expect("save the selected real path");
        assert_eq!(load_startup_config(&path).font_size, 22.0);

        config.font_size = 26.0;
        save_config_to_path(&config, &path).expect("shutdown-style save to selected path");
        assert_eq!(
            Config::try_load_from(&path)
                .expect("written readback")
                .font_size,
            26.0
        );
        assert!(
            save_config_to_path(&config, &dir).is_err(),
            "a real destination error must keep the shutdown save result false"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_debounce_waits_or_flushes_on_pointer_release() {
        let mut debounce = SaveDebounce::default();
        assert!(!debounce.take_due(1.0, false));

        debounce.mark(10.0);
        assert!(!debounce.take_due(10.1, false));
        assert!(debounce.take_due(10.31, false));
        assert!(!debounce.take_due(10.32, false));

        debounce.mark(20.0);
        assert!(debounce.take_due(20.05, true), "release flushes early");
    }

    #[test]
    fn shortcuts_are_off_in_settings_and_text_fields() {
        assert!(shortcuts_allowed(false, false, false));
        assert!(!shortcuts_allowed(true, false, false));
        assert!(!shortcuts_allowed(false, true, false));
        assert!(!shortcuts_allowed(false, false, true));
    }

    #[test]
    fn shortcut_table_matches_the_spec() {
        let bindings = &Config::default().keybindings;
        assert_eq!(
            shortcut_for(Key::T, ctrl_shift(), bindings),
            Some(Shortcut::NewTab)
        );
        assert_eq!(
            shortcut_for(Key::W, ctrl_shift(), bindings),
            Some(Shortcut::CloseTab)
        );
        assert_eq!(
            shortcut_for(Key::Tab, ctrl(), bindings),
            Some(Shortcut::NextTab)
        );
        assert_eq!(
            shortcut_for(Key::Tab, ctrl_shift(), bindings),
            Some(Shortcut::PrevTab)
        );
        assert_eq!(
            shortcut_for(Key::Num1, ctrl(), bindings),
            Some(Shortcut::SelectTab(0))
        );
        assert_eq!(
            shortcut_for(Key::Num9, ctrl(), bindings),
            Some(Shortcut::SelectTab(8))
        );
        assert_eq!(
            shortcut_for(Key::P, ctrl_shift(), bindings),
            Some(Shortcut::Palette)
        );
        assert_eq!(
            shortcut_for(Key::F, ctrl_shift(), bindings),
            Some(Shortcut::Search)
        );
        assert_eq!(
            shortcut_for(Key::Comma, ctrl(), bindings),
            Some(Shortcut::Settings)
        );
        assert_eq!(
            shortcut_for(Key::Equals, ctrl(), bindings),
            Some(Shortcut::ZoomIn)
        );
        assert_eq!(
            shortcut_for(Key::Plus, ctrl_shift(), bindings),
            Some(Shortcut::ZoomIn)
        );
        assert_eq!(
            shortcut_for(Key::Minus, ctrl(), bindings),
            Some(Shortcut::ZoomOut)
        );
        assert_eq!(
            shortcut_for(Key::Num0, ctrl(), bindings),
            Some(Shortcut::ZoomReset)
        );
        assert_eq!(
            shortcut_for(Key::C, ctrl_shift(), bindings),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            shortcut_for(Key::V, ctrl_shift(), bindings),
            Some(Shortcut::Paste)
        );
        // Legacy Windows console aliases remain independent of custom chords.
        assert_eq!(
            shortcut_for(Key::Insert, ctrl(), bindings),
            Some(Shortcut::Copy)
        );
        assert_eq!(
            shortcut_for(Key::Insert, shift(), bindings),
            Some(Shortcut::Paste)
        );
        assert_eq!(
            shortcut_for(Key::Insert, Modifiers::default(), bindings),
            None
        );
        assert_eq!(shortcut_for(Key::Insert, ctrl_shift(), bindings), None);
    }

    #[test]
    fn ctrl_c_always_reaches_the_shell() {
        let bindings = &Config::default().keybindings;
        // Even with a lingering mouse selection, Ctrl+C is the terminal's
        // interrupt, not a copy. Ctrl+Shift+C remains the copy chord.
        assert_eq!(shortcut_for(Key::C, ctrl(), bindings), None);
        assert_eq!(
            shortcut_for(Key::C, ctrl_shift(), bindings),
            Some(Shortcut::Copy)
        );
        assert_eq!(shortcut_for(Key::T, ctrl(), bindings), None);
        assert_eq!(
            shortcut_for(
                Key::T,
                Modifiers {
                    alt: true,
                    ..ctrl_shift()
                },
                bindings
            ),
            None
        );
    }

    #[test]
    fn held_shortcut_consumed() {
        let bindings = &Config::default().keybindings;
        let copy = |repeat| Event::Key {
            key: Key::C,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: ctrl_shift(),
        };
        let mut events = vec![copy(false), copy(true), copy(true)];
        assert_eq!(
            take_shortcuts(&mut events, bindings, false),
            Some(vec![Shortcut::Copy]),
            "only the initial press copies"
        );
        assert!(events.is_empty(), "repeats cannot encode 0x03");

        let mut repeats = vec![copy(true)];
        assert_eq!(
            take_shortcuts(&mut repeats, bindings, false),
            Some(Vec::new())
        );
        assert!(
            repeats.is_empty(),
            "a held chord is consumed without an action"
        );

        let mut ordinary = vec![Event::Text("abc".to_string())];
        assert_eq!(take_shortcuts(&mut ordinary, bindings, false), None);
        assert_eq!(ordinary, vec![Event::Text("abc".to_string())]);
    }

    #[test]
    fn settings_shortcut_can_escape_the_settings_text_field() {
        let bindings = &Config::default().keybindings;
        let settings_key = |repeat| Event::Key {
            key: Key::Comma,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: ctrl(),
        };
        let mut events = vec![Event::Text("edited value".to_owned()), settings_key(false)];
        assert_eq!(
            take_settings_shortcut(&mut events, bindings, false),
            Some(true)
        );
        assert_eq!(events, vec![Event::Text("edited value".to_owned())]);

        let mut repeat = vec![settings_key(true)];
        assert_eq!(
            take_settings_shortcut(&mut repeat, bindings, false),
            Some(false)
        );
        assert!(repeat.is_empty());

        let mut composing = vec![settings_key(false)];
        assert_eq!(
            take_settings_shortcut(&mut composing, bindings, true),
            Some(false)
        );
        assert!(composing.is_empty());
    }

    #[test]
    fn event_drain_obeys_the_budget_and_reports_remaining_work() {
        let (sender, events) = crossbeam_channel::unbounded();
        for event in 0..3 {
            sender.send(event).expect("queue event");
        }

        let mut drained = Vec::new();
        assert!(drain_event_batch(&events, 2, |event| drained.push(event)));
        assert_eq!(drained, [0, 1]);

        assert!(!drain_event_batch(&events, 2, |event| drained.push(event)));
        assert_eq!(drained, [0, 1, 2]);
    }

    #[test]
    fn exit_status_waits_behind_the_event_drain_budget() {
        let (sender, events) = crossbeam_channel::unbounded();
        for _ in 0..(SESSION_EVENT_DRAIN_BUDGET + 1) {
            sender.send(SessionEvent::Bell).expect("queue bell");
        }
        sender
            .send(SessionEvent::ChildExit(0))
            .expect("queue child exit");

        let mut status = None;
        assert!(drain_event_batch(
            &events,
            SESSION_EVENT_DRAIN_BUDGET,
            |event| if let SessionEvent::ChildExit(value) = event {
                status = Some(value);
            }
        ));
        assert!(exit_status_may_be_pending(true, !events.is_empty()));
        assert_eq!(status, None, "exit still sits behind a remaining event");

        assert!(!drain_event_batch(
            &events,
            SESSION_EVENT_DRAIN_BUDGET,
            |event| if let SessionEvent::ChildExit(value) = event {
                status = Some(value);
            }
        ));
        assert_eq!(status, Some(0));
        assert!(!exit_status_may_be_pending(true, !events.is_empty()));
    }

    #[test]
    fn custom_binding() {
        let mut config = Config::default();
        config
            .keybindings
            .insert("new-tab".to_string(), "ctrl+alt+t".to_string());
        config
            .keybindings
            .insert("palette".to_string(), "ctrl+wat".to_string());
        // Exact stable ids, not map iteration order, resolve a conflict.
        config
            .keybindings
            .insert("copy".to_string(), "ctrl+alt+x".to_string());
        config
            .keybindings
            .insert("close-tab".to_string(), "ctrl+alt+x".to_string());
        let bindings = &config.keybindings;
        let ctrl_alt = Modifiers {
            alt: true,
            ..ctrl()
        };
        assert_eq!(
            shortcut_for(Key::T, ctrl_alt, bindings),
            Some(Shortcut::NewTab)
        );
        assert_eq!(shortcut_for(Key::T, ctrl_shift(), bindings), None);
        assert_eq!(
            shortcut_for(
                Key::T,
                Modifiers {
                    shift: true,
                    ..ctrl_alt
                },
                bindings
            ),
            None
        );
        assert_eq!(
            shortcut_for(Key::X, ctrl_alt, bindings),
            Some(Shortcut::CloseTab)
        );
        assert_eq!(
            shortcut_for(Key::V, ctrl_shift(), bindings),
            Some(Shortcut::Paste),
            "one invalid chord leaves every other action usable"
        );

        let key = |repeat| Event::Key {
            key: Key::T,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: ctrl_alt,
        };
        let mut events = vec![key(true), key(true)];
        assert_eq!(
            take_shortcuts(&mut events, bindings, false),
            Some(Vec::new())
        );
        assert!(
            events.is_empty(),
            "custom Ctrl+T repeats cannot encode 0x14"
        );
    }

    #[test]
    fn shell_exit_selects_a_neighbor_or_closes_the_window() {
        // Removing a non-active tab keeps the same active terminal; its
        // index shifts left.
        assert_eq!(next_active_after_close(1, 0, 2), 0);
        // Removing the active tab picks the next tab when one exists.
        assert_eq!(next_active_after_close(1, 1, 2), 1);
        // Removing the active last tab picks the previous one.
        assert_eq!(next_active_after_close(2, 2, 2), 1);
        // No tab remains: the host closes the window instead of showing an
        // empty app.
        assert!(removal_closes_window(0));
        assert!(!removal_closes_window(1));
    }

    #[test]
    fn last_terminal_exit_leaves_the_settings_tab_active() {
        // [Settings, Terminal]: the active terminal was last.
        assert_eq!(next_active_after_close(1, 1, 1), 0);
        // [Terminal, Settings]: the terminal was first.
        assert_eq!(next_active_after_close(0, 0, 1), 0);
        assert!(!removal_closes_window(1));
    }

    #[test]
    fn test_title_update() {
        assert_eq!(window_title_for(Some("PowerShell")), "PowerShell — Illness");
        assert_eq!(window_title_for(None), "Illness");
        assert_eq!(window_title_for(Some("")), "Illness");
    }

    #[test]
    fn test_display_title_falls_back_to_profile() {
        assert_eq!(
            display_title("C:\\Program Files\\PowerShell\\7\\pwsh.exe", "PowerShell"),
            "PowerShell"
        );
        assert_eq!(
            display_title("C:\\Users\\me", "PowerShell"),
            "C:\\Users\\me"
        );
        assert_eq!(display_title("", "PowerShell"), "PowerShell");
        assert_eq!(display_title("   ", "PowerShell"), "PowerShell");
        assert_eq!(display_title("  ~ illness  ", "PowerShell"), "~ illness");
    }

    #[test]
    fn count_visible_matches_reads_rows() {
        let mut snapshot = illness_term::Snapshot::empty(4, 2);
        for (index, ch) in ['a', 'b', 'a', 'b', 'a', 'a', 'a', 'b']
            .into_iter()
            .enumerate()
        {
            snapshot.cells[index].ch = ch;
        }
        let ab = SearchSpec::new("ab", false, false).expect("literal search");
        let aa = SearchSpec::new("aa", false, false).expect("literal search");
        assert_eq!(count_visible_matches(&snapshot, &ab), 3);
        assert_eq!(count_visible_matches(&snapshot, &aa), 1);
    }

    #[test]
    fn link_opener_accepts_only_valid_http_and_https_urls() {
        assert_eq!(
            IllnessApp::supported_web_link("https://example.com/path?q=1")
                .map(|url| url.as_str().to_owned()),
            Some("https://example.com/path?q=1".to_owned())
        );
        assert_eq!(
            IllnessApp::supported_web_link("http://example.com").map(|url| url.as_str().to_owned()),
            Some("http://example.com/".to_owned())
        );

        for unsupported in [
            r"C:\Users\me\document.txt",
            r"\\server\share\document.txt",
            "file:///C:/Users/me/document.txt",
            "mailto:user@example.com",
            "custom:launch-something",
            "https://exa mple.com",
        ] {
            assert!(
                IllnessApp::supported_web_link(unsupported).is_none(),
                "unexpectedly accepted {unsupported:?}"
            );
        }
    }

    #[test]
    fn test_material_switch() {
        assert_eq!(next_material(Material::Mica), Material::Acrylic);
        assert_eq!(next_material(Material::Acrylic), Material::Solid);
        assert_eq!(next_material(Material::Solid), Material::Mica);
    }

    #[test]
    fn backdrop_is_kept_only_for_non_solid_materials_with_a_background() {
        assert!(!keeps_backdrop(Material::Solid, BackgroundMode::Desktop));
        assert!(!keeps_backdrop(Material::Solid, BackgroundMode::Image));
        assert!(!keeps_backdrop(Material::Solid, BackgroundMode::None));
        for material in [Material::Mica, Material::Acrylic] {
            assert!(!keeps_backdrop(material, BackgroundMode::None));
            assert!(keeps_backdrop(material, BackgroundMode::Desktop));
            assert!(keeps_backdrop(material, BackgroundMode::Image));
        }
    }

    #[test]
    fn acrylic_desktop_keeps_a_backdrop_but_never_paints_it() {
        assert!(keeps_backdrop(Material::Acrylic, BackgroundMode::Desktop));
        assert!(!paints_backdrop(Material::Acrylic, BackgroundMode::Desktop));
        assert!(paints_backdrop(Material::Acrylic, BackgroundMode::Image));
        assert!(!paints_backdrop(Material::Acrylic, BackgroundMode::None));
        assert!(paints_backdrop(Material::Mica, BackgroundMode::Desktop));
        assert!(paints_backdrop(Material::Mica, BackgroundMode::Image));
        assert!(!paints_backdrop(Material::Solid, BackgroundMode::Image));
    }

    #[test]
    fn entering_acrylic_desktop_at_runtime_never_decodes() {
        // Solid/None drop the texture and start no warm; Acrylic+Desktop keeps
        // and cache-warms for a later switch. They never build a texture on
        // the UI thread.
        assert_eq!(
            backdrop_plan(Material::Acrylic, BackgroundMode::Desktop),
            BackdropPlan::Keep
        );
        // Leaving Acrylic for a painted pair rebuilds from the warmed cache.
        assert_eq!(
            backdrop_plan(Material::Mica, BackgroundMode::Desktop),
            BackdropPlan::Build
        );
        assert_eq!(
            backdrop_plan(Material::Mica, BackgroundMode::Image),
            BackdropPlan::Build
        );
        // Solid and None drop without decoding.
        assert_eq!(
            backdrop_plan(Material::Solid, BackgroundMode::Desktop),
            BackdropPlan::Drop
        );
        assert_eq!(
            backdrop_plan(Material::Solid, BackgroundMode::Image),
            BackdropPlan::Drop
        );
        assert_eq!(
            backdrop_plan(Material::Acrylic, BackgroundMode::None),
            BackdropPlan::Drop
        );
    }

    #[test]
    fn effective_solid_never_plans_a_backdrop_build() {
        // A requested Mica image with native transparency off must not decode:
        // the effective material is Solid, whose plan is Drop even at startup.
        let effective = material_for_surface(Material::Mica, false, false);
        assert_eq!(effective, Material::Solid);
        assert_eq!(
            backdrop_plan(effective, BackgroundMode::Image),
            BackdropPlan::Drop
        );
        // Acrylic+Desktop is native blur only; it keeps/warms but never builds.
        let effective = material_for_surface(Material::Acrylic, true, false);
        assert_eq!(
            backdrop_plan(effective, BackgroundMode::Desktop),
            BackdropPlan::Keep
        );
        // The same request with a healthy surface paints Mica.
        let effective = material_for_surface(Material::Mica, true, false);
        assert_eq!(
            backdrop_plan(effective, BackgroundMode::Desktop),
            BackdropPlan::Build
        );
    }

    #[test]
    fn explicit_solid_after_fallback_persists_solid() {
        let mut requested = Material::Mica;
        let mut fallback = true;
        choose_material(&mut requested, &mut fallback, Material::Solid);

        // config.material is the only persisted material, so an explicit Solid
        // is saved rather than the stale Mica request.
        let config = Config {
            material: requested,
            ..Config::default()
        };
        assert_eq!(config.material, Material::Solid);
        assert!(!fallback);
        assert_eq!(
            material_for_surface(config.material, true, fallback),
            Material::Solid
        );
    }

    #[test]
    fn fallback_retries_the_requested_material_without_rewriting_it() {
        let mut requested = Material::Mica;
        let mut fallback = true;
        choose_material(&mut requested, &mut fallback, Material::Mica);

        assert_eq!(requested, Material::Mica);
        assert!(!fallback, "an explicit retry abandons the old fallback");
        // Still Solid while transparency effects are off...
        assert_eq!(
            material_for_surface(requested, false, fallback),
            Material::Solid
        );
        // ...and Mica when the live retry succeeds.
        assert_eq!(
            material_for_surface(requested, true, fallback),
            Material::Mica
        );
    }

    #[test]
    fn live_transparency_toggle_changes_the_effective_material() {
        // Turning effects off falls back immediately.
        assert_eq!(
            material_for_surface(Material::Acrylic, false, false),
            Material::Solid
        );
        // Turning them on retries the same request without a restart.
        assert_eq!(
            material_for_surface(Material::Acrylic, true, false),
            Material::Acrylic
        );
        // A recorded apply failure still forces Solid until an explicit retry.
        assert_eq!(
            material_for_surface(Material::Mica, true, true),
            Material::Solid
        );
    }

    #[test]
    fn mica_with_no_background_keeps_the_native_transparent_path() {
        // With DWM/transparency available, Mica+None must stay Mica: no Solid
        // panel fill, no opaque clear color, and no painted backdrop.
        let requested = Material::Mica;
        let effective = material_for_surface(requested, true, false);
        assert_eq!(effective, Material::Mica);
        assert_eq!(
            backdrop_plan(effective, BackgroundMode::None),
            BackdropPlan::Drop
        );
        assert!(!paints_backdrop(effective, BackgroundMode::None));
        assert_eq!(
            clear_color_for(effective, true, Rgb::new(0x12, 0x34, 0x56)),
            [0.0; 4]
        );
        // Only a genuinely unavailable surface falls back to Solid.
        assert_eq!(
            material_for_surface(requested, false, false),
            Material::Solid
        );
    }

    #[test]
    fn clear_color_is_transparent_only_for_verified_native_transparency() {
        let bg = Rgb::new(0x12, 0x34, 0x56);
        let opaque = design::color(bg).to_normalized_gamma_f32();
        for material in [Material::Solid, Material::Mica, Material::Acrylic] {
            assert_eq!(
                clear_color_for(material, false, bg),
                opaque,
                "{material:?} must stay opaque without surface alpha support"
            );
        }
        assert_eq!(
            clear_color_for(Material::Solid, true, bg),
            opaque,
            "Solid never needs a transparent backbuffer"
        );
        assert_eq!(clear_color_for(Material::Mica, true, bg), [0.0; 4]);
        assert_eq!(clear_color_for(Material::Acrylic, true, bg), [0.0; 4]);
    }

    #[test]
    fn native_materials_require_verified_surface_transparency() {
        for material in [Material::Mica, Material::Acrylic] {
            assert_eq!(
                material_for_surface(material, false, false),
                Material::Solid,
                "{material:?} is unavailable without surface alpha/effects"
            );
            assert_eq!(material_for_surface(material, true, false), material);
            assert_eq!(
                material_for_surface(material, true, true),
                Material::Solid,
                "{material:?} stays Solid after an apply failure"
            );
        }
        assert_eq!(
            material_for_surface(Material::Solid, false, false),
            Material::Solid
        );
        assert_eq!(
            material_for_surface(Material::Solid, true, false),
            Material::Solid
        );
        assert_eq!(
            material_for_surface(Material::Solid, true, true),
            Material::Solid
        );
    }

    #[test]
    fn fallback_material_retry_waits_for_backoff_and_availability() {
        let now = Instant::now();
        let mut retry = MaterialRetryState::default();
        retry.note_failure(now, true, Material::Mica);
        assert_eq!(retry.failures, 1);
        assert!(retry.first_failure(), "only the first failure toasts");
        assert_eq!(retry.retry_at, now.checked_add(Duration::from_secs(2)));
        assert!(
            !retry.retry_due(true, true, Material::Mica, now + Duration::from_secs(1)),
            "a fresh failure must not be retried on every focus event"
        );
        assert!(retry.retry_due(true, true, Material::Mica, now + Duration::from_secs(2)));
        retry.clear_deadline();
        assert!(
            retry.retry_due(true, true, Material::Mica, now),
            "a fallback without an armed deadline retries immediately"
        );
        assert!(!retry.retry_due(false, true, Material::Mica, now));
        assert!(
            !retry.retry_due(true, false, Material::Mica, now),
            "transparency effects off is not an apply-failure retry"
        );
        assert!(
            !retry.retry_due(true, true, Material::Solid, now),
            "an explicit Solid request never retries"
        );
    }

    #[test]
    fn material_retry_backoff_caps_after_consecutive_failures() {
        let now = Instant::now();
        let mut retry = MaterialRetryState::default();

        retry.note_failure(now, true, Material::Mica);
        assert_eq!(retry.retry_at, now.checked_add(Duration::from_secs(2)));
        retry.note_failure(now, true, Material::Mica);
        assert_eq!(retry.retry_at, now.checked_add(Duration::from_secs(4)));
        retry.note_failure(now, true, Material::Mica);

        assert!(
            retry.exhausted(),
            "the third consecutive failure must reach the cap"
        );
        assert_eq!(retry.retry_at, None, "the cap arms no further deadline");
        assert!(
            !retry.retry_due(true, true, Material::Mica, now + Duration::from_secs(3600)),
            "a permanent apply failure must stop retrying forever"
        );
        assert!(!retry.first_failure(), "retries never re-toast");
    }

    #[test]
    fn explicit_solid_resets_the_material_retry_streak() {
        let now = Instant::now();
        let mut retry = MaterialRetryState::default();
        for _ in 0..MATERIAL_RETRY_CAP {
            retry.note_failure(now, true, Material::Mica);
        }
        assert!(retry.exhausted());

        // The user explicitly chooses Solid: reset and never arm another retry.
        retry.reset();
        assert!(!retry.exhausted());
        assert_eq!(retry.retry_at, None);
        retry.note_failure(now, true, Material::Solid);
        assert_eq!(retry.retry_at, None);
        assert!(
            !retry.retry_due(true, true, Material::Solid, now),
            "explicit Solid never schedules a native retry"
        );

        // An explicit native selection clears the old failed streak too.
        retry.reset();
        retry.note_failure(now, true, Material::Mica);
        assert!(
            retry.first_failure(),
            "a new streak toasts its first failure"
        );
        assert_eq!(retry.failures, 1);
    }

    #[test]
    fn retry_deadlines_use_host_time_not_last_frame_input() {
        let armed_at = Instant::now();
        let mut retry = MaterialRetryState::default();
        retry.note_failure(armed_at, true, Material::Acrylic);

        // Simulate an idle pause before a focus/theme event: the deadline is an
        // absolute Instant, so the retry still waits the full backoff.
        assert!(!retry.retry_due(
            true,
            true,
            Material::Acrylic,
            armed_at + Duration::from_millis(1)
        ));
        assert!(retry.retry_due(
            true,
            true,
            Material::Acrylic,
            armed_at + Duration::from_secs(2)
        ));
    }

    #[test]
    fn stuck_warm_can_be_superseded_after_the_timeout() {
        let now = Instant::now();
        let fresh = BackdropWarm {
            request: 1,
            mode: BackgroundMode::Image,
            path: "slow.png".to_string(),
            started: now - Duration::from_secs(1),
        };
        assert!(!fresh.is_stuck(now));

        let stuck = BackdropWarm {
            request: 2,
            mode: BackgroundMode::Image,
            path: "unc-slow.png".to_string(),
            started: now - WARM_STUCK_AFTER - Duration::from_secs(1),
        };
        assert!(
            stuck.is_stuck(now),
            "a dead UNC warm must not block its pair forever"
        );
    }

    #[test]
    fn timed_out_warms_count_toward_the_retry_cap() {
        let now = Instant::now();
        let mut failures = 0;
        for attempt in 1..=WARM_RETRY_CAP {
            let (next, retry_at) = next_warm_retry(failures, now);
            assert_eq!(next, attempt);
            if attempt < WARM_RETRY_CAP {
                assert_eq!(
                    retry_at,
                    now.checked_add(WARM_RETRY_BASE * 2u32.pow(attempt - 1)),
                    "each supersede arms the same exponential backoff as a failure"
                );
            } else {
                assert_eq!(
                    retry_at,
                    now.checked_add(WARM_RECOVERY_INTERVAL),
                    "the cap must fall back to a slow recovery probe, not stop forever"
                );
            }
            failures = next;
        }
        assert_eq!(failures, WARM_RETRY_CAP);
    }

    #[test]
    fn superseded_warm_backoff_blocks_an_immediate_respawn() {
        let now = Instant::now();
        let (failures, retry_at) = next_warm_retry(0, now);
        assert!(
            warm_start_blocked(failures, retry_at, false, now),
            "a timed-out warm must wait for its backoff"
        );
        assert!(!warm_start_blocked(
            failures,
            retry_at,
            false,
            now + WARM_RETRY_BASE
        ));
        assert!(
            !warm_start_blocked(failures, retry_at, true, now),
            "revalidation ignores the short backoff but not the cap"
        );

        let (capped, recovery_at) = next_warm_retry(WARM_RETRY_CAP - 1, now);
        assert_eq!(capped, WARM_RETRY_CAP);
        assert!(
            warm_start_blocked(capped, recovery_at, false, now + WARM_RECOVERY_INTERVAL),
            "a capped source must not respawn on the 30 s timeout path"
        );
        assert!(
            warm_start_blocked(capped, recovery_at, true, now),
            "a recovery probe must wait for its slow deadline"
        );
        assert!(
            !warm_start_blocked(capped, recovery_at, true, now + WARM_RECOVERY_INTERVAL),
            "the slow probe must run once its deadline is due"
        );
    }

    #[test]
    fn cap_recovers_after_an_outage_and_stops_after_repeated_slow_failures() {
        let now = Instant::now();
        let (mut failures, mut retry_at) = next_warm_retry(0, now);
        while failures < WARM_RETRY_CAP {
            (failures, retry_at) = next_warm_retry(failures, now);
        }
        assert_eq!(retry_at, now.checked_add(WARM_RECOVERY_INTERVAL));

        // The outage clears: the first recovery probe succeeds and resets the
        // streak, so the next visible revalidation runs normally.
        assert!(!warm_start_blocked(
            failures,
            retry_at,
            true,
            now + WARM_RECOVERY_INTERVAL
        ));
        assert!(!warm_start_blocked(0, None, true, now));

        // Repeated slow failures eventually stop automatic probing.
        let mut last_retry = retry_at;
        while failures < WARM_RETRY_CAP + WARM_RECOVERY_CAP {
            (failures, last_retry) = next_warm_retry(failures, now);
        }
        assert_eq!(failures, WARM_RETRY_CAP + WARM_RECOVERY_CAP);
        assert_eq!(last_retry, None);
        assert!(
            warm_start_blocked(failures, last_retry, true, now + Duration::from_secs(3600)),
            "only an explicit rebuild may probe after the recovery cap"
        );
    }

    #[test]
    fn late_cache_after_supersede_uploads_over_the_painted_texture() {
        let painted = cache_key("wallpaper.png", 111);
        let late = cache_key("wallpaper.png", 222);
        assert!(
            backdrop_upload_needed(Some(&painted), Some(&late), false),
            "a cache key that changed after the timeout rebuild must upload"
        );
        assert!(
            !backdrop_upload_needed(Some(&painted), Some(&painted), false),
            "the same painted key must stay unchanged"
        );
        assert!(
            backdrop_upload_needed(None, Some(&painted), false),
            "a missing texture uploads a cached result"
        );
        assert!(
            !backdrop_upload_needed(None, None, false),
            "a cold miss must warm instead of rebuilding nothing"
        );
        assert!(
            backdrop_upload_needed(Some(&painted), Some(&painted), true),
            "a fresh decode still uploads"
        );
    }

    #[test]
    fn warm_failures_count_before_the_paint_gate() {
        let now = Instant::now();
        let acrylic_desktop = paints_backdrop(Material::Acrylic, BackgroundMode::Desktop);
        assert!(
            !acrylic_desktop,
            "Acrylic+Desktop prewarms without painting a texture"
        );
        let (failures, retry_at) = next_warm_retry(0, now);
        assert_eq!(
            failures, 1,
            "an unpainted prewarm failure still consumes the shared cap"
        );
        assert_eq!(retry_at, now.checked_add(WARM_RETRY_BASE));
        assert!(
            !warm_failure_toasts(acrylic_desktop, true, failures),
            "an unpainted failure must not toast"
        );
        assert!(warm_failure_toasts(true, true, 1));
    }

    #[test]
    fn focus_regain_revalidation_is_debounced() {
        let now = Instant::now();
        assert!(focus_revalidation_due(None, now), "first focus revalidates");
        assert!(!focus_revalidation_due(
            Some(now - Duration::from_secs(1)),
            now
        ));
        assert!(focus_revalidation_due(
            Some(now - FOCUS_REVALIDATE_FLOOR),
            now
        ));
    }

    #[test]
    fn focus_and_timer_revalidate_only_visible_backgrounds() {
        let now = Instant::now();
        assert!(revalidation_due(None, now, true, true), "first focus");
        assert!(revalidation_due(
            Some(now - Duration::from_secs(1)),
            now,
            true,
            true
        ));
        assert!(!revalidation_due(
            Some(now + Duration::from_secs(1)),
            now,
            true,
            true
        ));
        assert!(
            !revalidation_due(None, now, false, true),
            "minimized/occluded windows do not wake"
        );
        assert!(
            !revalidation_due(None, now, true, false),
            "Solid/None never revalidate"
        );
    }

    #[test]
    fn leaving_acrylic_rebuilds_after_the_apply_updates_applied_material() {
        // The previous material must be captured before the apply; comparing
        // with the already-updated field made this transition unreachable.
        assert!(material_change_needs_rebuild(
            Material::Acrylic,
            Material::Mica,
            true
        ));
        assert!(!material_change_needs_rebuild(
            Material::Acrylic,
            Material::Acrylic,
            true
        ));
        assert!(!material_change_needs_rebuild(
            Material::Mica,
            Material::Mica,
            true
        ));
        assert!(
            material_change_needs_rebuild(Material::Mica, Material::Mica, false),
            "a missing texture still rebuilds"
        );
    }

    #[test]
    fn warm_error_toast_requests_a_repaint_and_restarts_its_deadline() {
        let ctx = egui::Context::default();
        let mut overlays = OverlayState {
            toast_deadline: Some(0.0),
            ..OverlayState::default()
        };

        warm_error_toast(&ctx, &mut overlays, "Could not decode image".to_string());

        assert_eq!(
            overlays.toast.as_deref(),
            Some("Could not decode image"),
            "the warm failure must remain visible"
        );
        assert_eq!(
            overlays.toast_deadline, None,
            "a replaced toast must get a fresh deadline so it survives the frame"
        );
        assert!(
            ctx.has_requested_repaint(),
            "setting the toast must schedule the frame that draws it"
        );
    }

    #[test]
    fn test_trim_copy() {
        assert_eq!(trim_copy("abc   \r\ndef \r\n\r\n"), "abc\ndef\n\n");
        assert_eq!(trim_copy("a\tb  \n"), "a\tb\n");
        assert_eq!(trim_copy("nothing"), "nothing");
    }

    #[test]
    fn clipboard_paste_is_bracketed_when_requested() {
        assert_eq!(format_paste("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
        assert_eq!(format_paste("a\nb", false), b"a\rb");
        assert_eq!(format_paste("a\r\nb", false), b"a\rb");
        assert_eq!(
            format_paste("a\x1b[201~\x03b", true),
            b"\x1b[200~a[201~b\x1b[201~"
        );
    }

    #[test]
    fn right_click_pastes_only_when_the_child_does_not_report_mouse() {
        assert!(right_click_pastes(false, false));
        assert!(!right_click_pastes(true, false));
        assert!(right_click_pastes(true, true));
    }

    /// A staging area isolated from the real temp dir.
    fn test_staging(dir: &Path, pid: u32) -> PasteStaging {
        PasteStaging {
            dir: dir.to_path_buf(),
            pid,
            counter: 0,
            owner: None,
            files: Vec::new(),
            staged_bytes: 0,
        }
    }

    #[test]
    fn image_pastes_keep_every_path_until_owner_shutdown() {
        let dir = std::env::temp_dir().join(format!("illness-paste-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp test dir");
        let mut staging = test_staging(&dir, 4242);
        let staged: Vec<_> = (0..10)
            .map(|index| staging.write_png(format!("image-{index}").as_bytes()))
            .collect::<Result<_, _>>()
            .expect("all image paths stay staged");
        assert_eq!(staged.len(), 10);
        assert!(staged.iter().all(|path| path.exists()));
        for (index, path) in staged.iter().enumerate() {
            assert_eq!(
                std::fs::read(path).expect("staged file"),
                format!("image-{index}").as_bytes(),
                "a path already typed into a TUI remains readable after later pastes"
            );
        }
        staging.discard();
        assert!(
            staged.iter().all(|path| !path.exists()),
            "shutdown cleans up"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_retries_collisions_without_overwriting_or_deleting_them() {
        let dir =
            std::env::temp_dir().join(format!("illness-paste-collision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp test dir");
        let mut staging = test_staging(&dir, 4242);
        let first = staging.write_png(b"first").expect("first write");
        let owner_dir = staging.owner.as_ref().expect("owner created").dir.clone();
        let collision = owner_dir.join("illness-paste-2.png");
        std::fs::write(&collision, b"another file").expect("pre-existing collision");
        let second = staging
            .write_png(b"second")
            .expect("retry past the colliding path");
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).expect("first file"), b"first");
        assert_eq!(std::fs::read(&second).expect("second file"), b"second");
        assert_eq!(
            std::fs::read(&collision).expect("collision stays intact"),
            b"another file"
        );

        staging.discard();
        assert!(!first.exists(), "owner removes its own file");
        assert_eq!(
            std::fs::read(&collision).expect("collision is not owned by this staging window"),
            b"another file"
        );
        assert!(!second.exists());
        std::fs::remove_file(&collision).expect("remove test collision");
        std::fs::remove_dir(&owner_dir).expect("remove test owner directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_cleanup_keeps_live_owner_and_removes_only_dead_same_pid_owner() {
        let dir = std::env::temp_dir().join(format!("illness-paste-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp test dir");

        let live_owner = create_paste_owner(&dir, 4242).expect("live owner");
        let live_image = live_owner.dir.join("illness-paste-1.png");
        std::fs::write(&live_image, b"live image").expect("live image");

        // Reusing the same PID cannot make the new owner look live or stale:
        // the separate token and its OS lock identify the owner instance.
        let dead_owner = create_paste_owner(&dir, 4242).expect("dead owner");
        assert_ne!(dead_owner.dir, live_owner.dir);
        let dead_dir = dead_owner.dir.clone();
        let dead_image = dead_dir.join("illness-paste-1.png");
        std::fs::write(&dead_image, b"crash leftover").expect("dead image");
        drop(dead_owner); // Simulate the OS releasing a crashed process's lock.

        assert_eq!(prune_stale_paste_images(&dir, PASTE_PRUNE_SCAN_LIMIT), 1);
        assert!(live_image.exists(), "a held owner lock protects live files");
        assert!(
            !dead_image.exists(),
            "a released owner lock proves this file is stale"
        );
        assert!(
            !dead_dir.exists(),
            "the empty dead owner directory is removed"
        );

        drop(live_owner);
        assert_eq!(prune_stale_paste_images(&dir, PASTE_PRUNE_SCAN_LIMIT), 1);
        assert!(!live_image.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_cleanup_keeps_the_marker_when_owner_directory_has_unknown_files() {
        let dir =
            std::env::temp_dir().join(format!("illness-paste-unknown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp test dir");

        let owner = create_paste_owner(&dir, 4242).expect("owner");
        let owner_dir = owner.dir.clone();
        let image = owner_dir.join("illness-paste-1.png");
        let unknown = owner_dir.join("keep-me.txt");
        std::fs::write(&image, b"crash leftover").expect("staged image");
        std::fs::write(&unknown, b"unrecognized entry").expect("unknown file");
        drop(owner);

        assert_eq!(prune_stale_paste_images(&dir, PASTE_PRUNE_SCAN_LIMIT), 1);
        assert!(!image.exists(), "recognized staged PNG is removed");
        assert!(unknown.exists(), "unrecognized files are preserved");
        assert!(
            owner_dir.join(PASTE_OWNER_MARKER).exists(),
            "owner marker stays so cleanup can be retried"
        );

        std::fs::remove_file(&unknown).expect("remove unknown file");
        assert_eq!(prune_stale_paste_images(&dir, PASTE_PRUNE_SCAN_LIMIT), 0);
        assert!(!owner_dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_hostile_temp_paths_are_rejected_before_staging() {
        let dir = std::env::temp_dir().join(format!("illness-paste-$temp!-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp test dir");
        let mut staging = test_staging(&dir, 4242);
        let error = staging
            .write_png(b"image")
            .expect_err("unsafe path refused");
        assert!(error.contains("cannot be safely quoted for the shell"));
        assert!(staging.files.is_empty(), "nothing was staged");
        assert!(
            staging.owner.is_none(),
            "unsafe root creates no owner marker"
        );
        assert_eq!(
            std::fs::read_dir(&dir).expect("temp dir").count(),
            0,
            "unsafe name was rejected before creating a file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_paste_write_keeps_every_staged_path() {
        let dir = std::env::temp_dir().join(format!("illness-paste-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp test dir");
        let mut staging = test_staging(&dir, 4243);
        let kept = staging.write_png(b"one").expect("first write");
        // Exhausting the monotonic name source fails without touching earlier
        // paths (the limit is unreachable in normal use).
        staging.counter = u64::MAX;
        assert!(staging.write_png(b"two").is_err());
        assert!(kept.exists(), "a failed write deletes nothing");
        assert_eq!(std::fs::read(&kept).expect("kept image"), b"one");
        staging.discard();
        assert!(!kept.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_byte_budget_rejects_new_images_without_removing_existing_paths() {
        let dir = std::env::temp_dir().join(format!("illness-paste-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp test dir");
        let mut staging = test_staging(&dir, 4244);
        let kept = staging.write_png(b"kept image").expect("first image");
        staging.staged_bytes = MAX_STAGED_PASTE_BYTES;

        let error = staging
            .write_png(b"new image")
            .expect_err("the per-window budget refuses another image");
        assert_eq!(error, PASTE_STAGING_BUDGET_ERROR);
        assert_eq!(staging.counter, 1, "refusal happens before path creation");
        assert_eq!(
            std::fs::read(&kept).expect("previous path stays readable"),
            b"kept image"
        );
        assert_eq!(
            staging.files.len(),
            1,
            "the handed-out path remains tracked"
        );

        staging.discard();
        assert!(!kept.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_file_pastes_a_quoted_path() {
        assert_eq!(
            dropped_paths_text(&[PathBuf::from("notes.txt")]),
            ("\"notes.txt\"".to_owned(), 0)
        );
        // Shell metacharacters that stay literal inside double quotes are
        // legal in Windows names, so quoting is not limited to spaces.
        assert_eq!(
            dropped_paths_text(&[PathBuf::from("a&b;c^d(e)'g,h.txt")]),
            ("\"a&b;c^d(e)'g,h.txt\"".to_owned(), 0)
        );
    }

    #[test]
    fn dropped_multiple_files_join_with_spaces() {
        assert_eq!(
            dropped_paths_text(&[PathBuf::from("one.txt"), PathBuf::from("two.txt")]),
            ("\"one.txt\" \"two.txt\"".to_owned(), 0)
        );
    }

    #[test]
    fn dropped_paths_quote_spaces() {
        assert_eq!(
            dropped_paths_text(&[PathBuf::from("my file.txt"), PathBuf::from("plain.txt")]),
            ("\"my file.txt\" \"plain.txt\"".to_owned(), 0)
        );
    }

    #[test]
    fn dropped_paths_with_shell_expansion_characters_are_skipped() {
        let (text, skipped) = dropped_paths_text(&[
            PathBuf::from("bad\"name.txt"),
            PathBuf::from("cost$5.txt"),
            PathBuf::from("tick`name.txt"),
            PathBuf::from("bang!name.txt"),
            PathBuf::from("ok.txt"),
        ]);
        assert_eq!(text, "\"ok.txt\"");
        assert_eq!(skipped, 4);
        assert_eq!(dropped_path(Path::new("bad\"name.txt")), None);
        assert_eq!(dropped_path(Path::new("cost$5.txt")), None);
        assert_eq!(dropped_path(Path::new("tick`name.txt")), None);
        assert_eq!(dropped_path(Path::new("bang!name.txt")), None);
    }

    #[test]
    fn dropped_paths_with_control_characters_or_percent_are_skipped() {
        // A newline ends the line when bracketed paste is off, and cmd still
        // expands `%VAR%` inside double quotes.
        for name in [
            "line\nbreak.txt",
            "carriage\rreturn.txt",
            "tab\tname.txt",
            "cost%PATH%.txt",
        ] {
            assert_eq!(dropped_path(Path::new(name)), None, "{name:?}");
        }
        let (text, skipped) = dropped_paths_text(&[
            PathBuf::from("line\nbreak.txt"),
            PathBuf::from("cost%PATH%.txt"),
            PathBuf::from("ok.txt"),
        ]);
        assert_eq!(text, "\"ok.txt\"");
        assert_eq!(skipped, 2, "skips share the cannot-be-quoted toast");
        assert_eq!(
            dropped_path(Path::new("clear.txt")),
            Some("\"clear.txt\"".to_owned())
        );
    }

    #[test]
    fn generated_staging_paths_use_the_shell_safe_filter() {
        let unsafe_path = PathBuf::from("temp$dir!with`odd/illness-paste-1-1.png");
        assert_eq!(staged_paths_text(&[unsafe_path]), (String::new(), 1));

        let safe_path = PathBuf::from("some temp/illness-paste-1-1.png");
        assert_eq!(
            staged_paths_text(std::slice::from_ref(&safe_path)),
            (format!("\"{}\"", safe_path.display()), 0)
        );
    }

    #[test]
    fn hover_toast_fires_only_on_the_zero_to_n_edge() {
        let mut seen = 0;
        assert!(hover_toast(&mut seen, 1).is_some());
        assert!(
            hover_toast(&mut seen, 1).is_none(),
            "same hover does not re-toast"
        );
        assert!(hover_toast(&mut seen, 2).is_none());
        assert!(hover_toast(&mut seen, 0).is_none());
        assert!(
            hover_toast(&mut seen, 2).is_some(),
            "a new drag toasts again"
        );
        assert_eq!(seen, 2);
    }

    #[test]
    fn paste_is_refused_only_by_an_open_overlay() {
        assert_eq!(paste_gate(false, false, true), PasteGate::Allowed);
        assert_eq!(paste_gate(true, false, true), PasteGate::OverlayOpen);
        assert_eq!(
            paste_gate(false, true, true),
            PasteGate::TextFieldOwnsKeyboard,
            "a lingering text field is handed to the terminal, not refused"
        );
        assert_eq!(
            paste_gate(true, true, true),
            PasteGate::OverlayOpen,
            "an open overlay wins over a text field"
        );
        assert_ne!(PASTE_OVERLAY_TOAST, PASTE_TEXT_FIELD_TOAST);
    }

    #[test]
    fn a_text_field_keeps_focus_when_the_active_tab_has_no_session() {
        assert_eq!(paste_gate(false, true, false), PasteGate::NoLiveSession);
        assert_eq!(
            paste_gate(false, true, true),
            PasteGate::TextFieldOwnsKeyboard,
            "a live tab may take the keyboard from the field"
        );
        assert_eq!(
            paste_gate(true, true, false),
            PasteGate::OverlayOpen,
            "the overlay toast still wins"
        );
        assert_eq!(paste_gate(false, false, false), PasteGate::Allowed);
        assert_ne!(PASTE_NO_SESSION_TOAST, PASTE_TEXT_FIELD_TOAST);
    }

    #[test]
    fn reset_terminal_toast_distinguishes_no_session_from_nothing_to_reset() {
        assert_eq!(
            reset_terminal_toast(Some(true)),
            "Cleared keyboard and mouse reports; restart a running app"
        );
        assert_eq!(reset_terminal_toast(Some(false)), "Nothing to reset");
        assert_eq!(reset_terminal_toast(None), "No running terminal to reset");
        // The success copy names the modes; the no-op copy never claims a reset.
        assert_ne!(
            reset_terminal_toast(Some(true)),
            reset_terminal_toast(Some(false))
        );
        assert!(reset_terminal_toast(Some(true)).contains("keyboard"));
        assert!(reset_terminal_toast(Some(true)).contains("restart"));
    }

    #[test]
    fn palette_paste_is_allowed_once_the_overlay_closes() {
        // The palette closes itself in the same pass that it returns
        // `Action::Paste`, so the gate must see no open overlay.
        let open = paste_gate(true, false, true);
        assert_eq!(open, PasteGate::OverlayOpen);
        assert_eq!(paste_gate(false, false, true), PasteGate::Allowed);
        // A lingering palette text field is not an overlay and must not
        // produce the overlay toast.
        let lingering = paste_gate(false, true, true);
        assert_ne!(lingering, PasteGate::OverlayOpen);
    }

    #[test]
    fn tokens_are_snapped_after_a_ppp_change() {
        let theme = Theme::by_name("Illness Dark");
        let raw = Tokens::from_theme(theme);
        let tokens = tokens_for(theme, 1.25);
        // 14 × 1.25 = 17.5 physical px would leave fractional advances.
        assert_eq!(tokens.font_body, design::snap_ui_size(raw.font_body, 1.25));
        assert_eq!(tokens.font_body, 14.4);
        assert_ne!(tokens.font_body, raw.font_body);
        // Idempotent: re-snapping an already snapped token changes nothing.
        assert_eq!(tokens.snapped(1.25).font_body, tokens.font_body);
        assert_eq!(tokens.font_small, 12.0, "already whole at 1.25");
    }

    #[test]
    fn image_clipboard_writes_a_png_signature() {
        let bytes = encode_rgba_png(1, 1, &[10, 20, 30, 255]).expect("1x1 PNG encodes");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn image_pixel_cap_allows_a_4k_screenshot() {
        assert_eq!(MAX_PASTE_PIXELS, 16_000_000);
        assert!(
            paste_image_fits(3840, 2160),
            "a 4K screenshot (8.3 MP) is allowed"
        );
        assert!(
            paste_image_fits(4000, 4000),
            "the 16 MP boundary is allowed"
        );
        assert!(!paste_image_fits(4001, 4000), "just over the boundary");
        assert!(paste_image_fits(2828, 2828));
        // Rejected before the buffer is touched, so an empty buffer is enough.
        let error = encode_rgba_png(4001, 4000, &[]).expect_err("over the cap must be refused");
        assert!(error.contains("16 megapixels"), "{error}");
    }

    #[test]
    fn text_clipboard_still_wins_over_an_image() {
        let chosen = choose_paste(
            Some("hello".to_owned()),
            Some(ImagePixels {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
            }),
        );
        assert!(matches!(&chosen, Some(PastePayload::Text(text)) if text == "hello"));
        let image_only = choose_paste(
            None,
            Some(ImagePixels {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
            }),
        );
        assert!(matches!(image_only, Some(PastePayload::Image(_))));
    }

    #[test]
    fn typing_dismisses_the_dropdown_and_the_key_still_reaches_the_shell() {
        let events = [Event::Text("a".to_owned())];
        let typed = events.iter().any(is_terminal_input_event);
        assert!(typed);
        assert!(
            chrome::dropdown_should_close(true, typed, false, false),
            "the menu closes before the keyboard gate"
        );
        // The dropdown is not part of `overlay_open`, so the same frame's key
        // is forwarded to the shell.
        assert!(terminal_input_allowed(false, false, false, false));
        // A key release, pointer move or click is not typing.
        assert!(!is_terminal_input_event(&Event::Key {
            key: Key::A,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::default(),
        }));
    }

    #[test]
    fn opening_click_cannot_dismiss_the_new_dropdown() {
        // The chevron click frame has no typed event, no grid click and the
        // window is focused, so the menu survives the frame that opened it.
        assert!(!chrome::dropdown_should_close(true, false, false, false));
        assert!(chrome::dropdown_should_close(true, false, false, true));
        assert!(chrome::dropdown_should_close(true, false, true, false));
    }

    #[test]
    fn zoom_clamps_and_resets() {
        assert_eq!(zoom_size(14.0, 1.0), 15.0);
        assert_eq!(zoom_size(40.0, 1.0), 40.0);
        assert_eq!(zoom_size(8.0, -1.0), 8.0);
        assert_eq!(zoom_size(f32::NAN, 0.0), DEFAULT_FONT_SIZE);
        assert_eq!(wheel_zoom_direction(1.0), Some(1.0));
        assert_eq!(wheel_zoom_direction(-2.0), Some(-1.0));
        assert_eq!(wheel_zoom_direction(0.2), None);
        assert_eq!(wheel_zoom_direction(f32::NAN), None);
    }

    #[test]
    fn active_tab_follows_reorder() {
        assert_eq!(active_after_move(2, 2, 0), 0);
        assert_eq!(active_after_move(1, 0, 2), 0);
        assert_eq!(active_after_move(1, 2, 0), 2);
        assert_eq!(active_after_move(1, 0, 1), 0);
    }

    #[test]
    fn color_response_uses_sixteen_bit_channels() {
        let theme = Theme::by_name("Illness Dark");
        assert_eq!(
            color_response(256, theme, None, None),
            "\x1b]10;rgb:d6d6/d6d6/dddd\x07"
        );
        assert_eq!(
            color_response(1, theme, None, None),
            "\x1b]4;1;rgb:f7f7/7676/8e8e\x07"
        );
        assert_eq!(
            color_response(257, theme, None, None),
            "\x1b]11;rgb:0c0c/0c0c/0f0f\x07"
        );
        // xterm-256 cube index 196 = (5, 0, 0) -> (255, 0, 0).
        assert_eq!(
            color_response(196, theme, None, None),
            "\x1b]4;196;rgb:ffff/0000/0000\x07"
        );
        // Grayscale ramp index 232 -> 8/8/8.
        assert_eq!(
            color_response(232, theme, None, None),
            "\x1b]4;232;rgb:0808/0808/0808\x07"
        );
        // Dynamic override and ST formatter are preserved.
        let formatter: illness_term::ColorFormatter = std::sync::Arc::new(|rgb| {
            format!(
                "\x1b]11;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
                rgb.r, rgb.g, rgb.b
            )
        });
        assert_eq!(
            color_response(
                257,
                theme,
                Some(Rgb::new(0x11, 0x22, 0x33)),
                Some(&formatter)
            ),
            "\x1b]11;rgb:11/22/33\x1b\\"
        );
    }

    #[test]
    fn search_navigation() {
        let previous = LastSearch {
            query: "Alpha".to_string(),
            case_sensitive: false,
            regex: true,
            active: None,
            invalid: false,
        };
        assert!(previous.matches("Alpha", false, true));
        assert!(!previous.matches("Alpha", true, true));
        assert!(!previous.matches("Alpha", false, false));
        assert!(!previous.matches("Beta", false, true));
        assert_eq!(search_origin(Some((3, 9)), true), Some(9));
        assert_eq!(search_origin(Some((3, 9)), false), Some(3));
        assert_eq!(search_origin::<usize>(None, true), None);
    }

    #[test]
    fn search_state_preserves_regex_and_clears_invalid_matches() {
        let request = SearchRequest {
            query: "a.c".to_string(),
            forward: true,
            case_sensitive: true,
            regex: true,
        };
        let state = search_state(
            request.query.clone(),
            request.case_sensitive,
            request.regex,
            None,
        );
        assert_eq!(state.query, request.query);
        assert!(state.case_sensitive);
        assert!(
            state.regex,
            "regex must reach terminal paint, not only navigation"
        );
        assert_eq!(state.active, None);
        assert!(state.matches.is_empty());
        assert_eq!(state.error, None);

        let error = SearchSpec::new("[", request.case_sensitive, request.regex)
            .expect_err("invalid regular expression");
        let invalid = invalid_search_state(
            "[".to_string(),
            request.case_sensitive,
            request.regex,
            error.clone(),
        );
        assert!(invalid.regex);
        assert_eq!(invalid.error, Some(error));
        assert!(
            invalid.matches.is_empty(),
            "invalid regex cannot retain old highlights"
        );
        assert_eq!(
            invalid.active, None,
            "invalid regex cannot retain a navigation origin"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn search_navigation_uses_real_anchors_and_public_reveal() {
        let session = Session::spawn(
            SpawnSpec {
                program: "powershell.exe".to_string(),
                args: vec![
                    "-NoLogo".to_string(),
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    "'alpha','beta alpha','third','fourth','fifth','sixth' | ForEach-Object { [Console]::WriteLine($_) }".to_string(),
                ],
                ..SpawnSpec::default()
            },
            GridSize::new(20, 3),
            (8, 16),
            Arc::new(|| {}),
        ).expect("spawn real search terminal");
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut drained = false;
        while Instant::now() < deadline {
            match session.events().recv_timeout(Duration::from_millis(100)) {
                Ok(SessionEvent::Exit) => {
                    drained = true;
                    break;
                }
                Ok(_) => {}
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !drained {
            session.shutdown();
            panic!("real terminal did not drain its output before the deadline");
        }

        let spec = SearchSpec::new("alpha", true, false).expect("literal search");
        let first = session.search(&spec, true, None).expect("first real hit");
        let second = session
            .search(&spec, true, Some(first.end))
            .expect("exclusive-end origin");
        assert!(second.start.line > first.start.line);
        assert_eq!(
            session.search(&spec, false, Some(second.start)),
            Some(first)
        );
        let before = session.snapshot();
        assert!(
            before.history_size > 0,
            "fixture must have history to reveal"
        );

        let mut view = TerminalView::default();
        let after = view
            .reveal_search_hit(&session, &before, first)
            .expect("the first hit was offscreen before reveal");
        let visible_top = i32::try_from(after.history_size).expect("history fits i32")
            - i32::try_from(after.display_offset).expect("display offset fits i32");
        assert!(first.start.line >= visible_top);
        assert!(first.start.line < visible_top + i32::try_from(after.rows).expect("rows fit i32"));
        assert_eq!(
            view.scroll_target,
            i32::try_from(after.display_offset).unwrap_or(i32::MAX)
        );

        session.resize(GridSize::new(12, 3), (8, 16));
        assert_eq!(
            session.search(&spec, true, Some(first.end)),
            session.search(&spec, true, None),
            "reflow invalidates app-owned origins through the real Session contract"
        );
        session.shutdown();
    }

    #[test]
    fn invalid_regex_keeps_the_live_query() {
        let query = "[".to_string();
        let error = SearchSpec::new(&query, false, true)
            .expect_err("an invalid regex must not be compiled literally");
        let mut overlays = OverlayState::default();
        overlays.search.clone_from(&query);
        overlays.regex = true;
        overlays.set_toast(format!("Invalid regex: {error}"));
        assert_eq!(overlays.search, query);
        assert!(
            overlays
                .toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Invalid regex"))
        );
    }

    #[test]
    fn search_counter_wraps_in_both_directions() {
        assert_eq!(cycle_search(1, 3, true), 2);
        assert_eq!(cycle_search(3, 3, true), 1);
        assert_eq!(cycle_search(1, 3, false), 3);
        assert_eq!(cycle_search(2, 3, false), 1);
        assert_eq!(cycle_search(1, 0, true), 0);
    }

    #[test]
    fn new_tabs_use_configured_scrollback_and_cursor() {
        let profile = profile("PowerShell");
        let config = Config {
            scrollback: 25_000,
            cursor: illness_core::CursorKind::Beam,
            ..Config::default()
        };
        let spec = spawn_spec(&profile, &config, None);
        assert_eq!(spec.scrollback, 25_000);
        assert_eq!(spec.cursor, illness_core::CursorKind::Beam);
    }

    #[test]
    fn new_tabs_start_in_the_command_line_folder() {
        let profile = profile("PowerShell");
        let config = Config::default();
        let startup = std::env::temp_dir();

        let spec = spawn_spec(&profile, &config, Some(&startup));

        assert_eq!(spec.cwd.as_deref(), Some(startup.as_path()));
    }

    #[test]
    fn no_command_line_folder_keeps_the_process_directory() {
        let profile = profile("PowerShell");
        let config = Config::default();

        let spec = spawn_spec(&profile, &config, None);

        assert_eq!(spec.cwd, std::env::current_dir().ok());
    }

    #[test]
    fn spawn_attempts_try_each_cwd_then_the_process_directory_once() {
        let profile = profile("PowerShell");
        let config = Config::default();
        let first = PathBuf::from(r"C:\first");
        let second = PathBuf::from(r"C:\second");

        let specs = spawn_specs(&profile, &config, &[first.clone(), second.clone()]);
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].cwd.as_ref(), Some(&first));
        assert_eq!(specs[1].cwd.as_ref(), Some(&second));
        assert_eq!(specs[2].cwd, std::env::current_dir().ok());

        let process = std::env::current_dir().expect("test process cwd");
        let specs = spawn_specs(&profile, &config, std::slice::from_ref(&process));
        assert_eq!(
            specs.len(),
            1,
            "the final process fallback must not repeat a candidate"
        );
        assert_eq!(specs[0].cwd.as_ref(), Some(&process));
    }

    #[test]
    fn live_shell_cwd_wins_for_a_new_tab() {
        let live = PathBuf::from(r"C:\live");
        let stored = PathBuf::from(r"C:\stored");
        let startup = PathBuf::from(r"C:\startup");
        let process = PathBuf::from(r"C:\process");
        let candidates = spawn_candidates(
            Some(live.clone()),
            Some(stored.clone()),
            Some(startup.clone()),
            Some(process.clone()),
        );
        let kinds = [
            platform::PathKind::Dir,
            platform::PathKind::Dir,
            platform::PathKind::Dir,
            platform::PathKind::Dir,
        ];

        assert_eq!(
            plan_from_probes(&candidates, &kinds),
            vec![live, stored, startup, process],
            "verified cwds keep priority order; process is the final fallback"
        );
    }

    #[test]
    fn deleted_live_cwd_falls_back_instead_of_failing_create_process() {
        let live = PathBuf::from(r"C:\deleted");
        let stored = PathBuf::from(r"C:\stored");
        let startup = PathBuf::from(r"C:\startup");
        let process = PathBuf::from(r"C:\process");
        let candidates = spawn_candidates(
            Some(live),
            Some(stored.clone()),
            Some(startup.clone()),
            Some(process.clone()),
        );
        let kinds = [
            platform::PathKind::NotDir,
            platform::PathKind::Dir,
            platform::PathKind::Dir,
            platform::PathKind::Dir,
        ];

        assert_eq!(
            plan_from_probes(&candidates, &kinds),
            vec![stored, startup, process]
        );
    }

    #[test]
    fn dead_unc_live_cwd_is_not_handed_to_conpty() {
        let live = PathBuf::from(r"\\offline\share\folder");
        let startup = PathBuf::from(r"C:\startup");
        let process = PathBuf::from(r"C:\process");
        let candidates = spawn_candidates(
            Some(live.clone()),
            Some(live.clone()),
            Some(startup.clone()),
            Some(process.clone()),
        );
        let kinds = [
            platform::PathKind::Timeout,
            platform::PathKind::Dir,
            platform::PathKind::Dir,
        ];

        assert_eq!(
            plan_from_probes(&candidates, &kinds),
            vec![startup, process.clone()],
            "a timed-out shell cwd must not stall or fail the new tab"
        );

        // Even a cold launch folder is preferred over the process fallback.
        let candidates = spawn_candidates(None, None, Some(live.clone()), Some(process.clone()));
        let kinds = [platform::PathKind::Timeout, platform::PathKind::Dir];
        assert_eq!(
            plan_from_probes(&candidates, &kinds),
            vec![live, process],
            "a launch folder timeout is kept, not replaced by C:\\Windows"
        );
    }

    #[test]
    fn spawn_candidates_dedupe_and_keep_launch_priority() {
        let shared = PathBuf::from(r"C:\shared");
        let process = PathBuf::from(r"C:\process");
        let candidates = spawn_candidates(
            Some(shared.clone()),
            Some(shared.clone()),
            Some(shared.clone()),
            Some(process.clone()),
        );

        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].path, shared);
        assert!(candidates[0].startup);
        assert!(candidates[0].explicit);
        assert!(!candidates[0].process);
        assert_eq!(candidates[1].path, process);
        assert!(candidates[1].process);
    }

    #[test]
    fn inherit_cwd_setting_chooses_active_folder_or_launch_folder() {
        let live = PathBuf::from(r"C:\live");
        let startup = PathBuf::from(r"C:\startup");
        let process = PathBuf::from(r"C:\process");
        let inherited = spawn_candidates(
            Some(live.clone()),
            Some(live.clone()),
            Some(startup.clone()),
            Some(process.clone()),
        );
        assert_eq!(inherited[0].path, live);
        assert!(inherited[0].explicit, "inheritance keeps the shell cwd");

        let ignored = spawn_candidates(None, None, Some(startup.clone()), Some(process.clone()));
        assert_eq!(ignored[0].path, startup);
        assert!(
            ignored[0].startup,
            "disabled inheritance uses the launch folder"
        );
    }

    #[test]
    fn wsl_live_cwd_is_not_used() {
        assert!(is_wsl_program(r"C:\Windows\System32\wsl.exe"));
        assert!(is_wsl_program("WSL.EXE"));
        assert!(!is_wsl_program(r"C:\Program Files\PowerShell\7\pwsh.exe"));
    }

    #[test]
    fn interactive_powershell_gets_the_cwd_prompt_hook() {
        let mut profile = profile("PowerShell");
        profile.program = r"C:\Program Files\PowerShell\7\pwsh.exe".to_string();

        let args = shell_args(&profile, true);

        assert_eq!(&args[..2], ["-NoExit", "-Command"]);
        assert_eq!(args[2], POWERSHELL_CWD_HOOK);
        assert_eq!(
            shell_args(&profile, false),
            profile.args,
            "disabled inheritance needs no prompt hook"
        );
    }

    #[test]
    fn powershell_command_invocations_keep_their_arguments() {
        let mut profile = profile("PowerShell");
        profile.program = "pwsh.exe".to_string();
        profile.args = vec!["-NoProfile".into(), "-Command".into(), "Get-Date".into()];

        assert_eq!(shell_args(&profile, true), profile.args);
    }

    #[test]
    fn noninteractive_profile_arguments_keep_close_confirmation_conservative() {
        let command = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();

        assert!(profile_args_require_close_confirmation(
            "pwsh.exe",
            &command(&["-File", "build.ps1"])
        ));
        assert!(profile_args_require_close_confirmation(
            "powershell.exe",
            &command(&["-NoProfile", "-Command", "Start-Sleep 30"])
        ));
        assert!(profile_args_require_close_confirmation(
            "cmd.exe",
            &command(&["/c", "ping localhost"])
        ));
        assert!(profile_args_require_close_confirmation(
            "bash.exe",
            &command(&["-lc", "sleep 30"])
        ));
        assert!(profile_args_require_close_confirmation(
            "bash.exe",
            &command(&["build.sh"])
        ));
        assert!(profile_args_require_close_confirmation(
            "nu.exe",
            &command(&["-c", "sleep 30"])
        ));
        assert!(profile_args_require_close_confirmation(
            "nu.exe",
            &command(&["-e", "sleep 30"])
        ));
        assert!(profile_args_require_close_confirmation(
            "nu.exe",
            &command(&["build.nu"])
        ));
        assert!(profile_args_require_close_confirmation(
            "pwsh.exe",
            &command(&["build.ps1"])
        ));
        assert!(profile_args_require_close_confirmation(
            "pwsh.exe",
            &command(&["-UnknownStartupMode"])
        ));

        assert!(!profile_args_require_close_confirmation("pwsh.exe", &[]));
        assert!(!profile_args_require_close_confirmation(
            "pwsh.exe",
            &command(&["-NoLogo", "-NoProfile"])
        ));
        assert!(!profile_args_require_close_confirmation(
            "cmd.exe",
            &command(&["/q"])
        ));
        assert!(!profile_args_require_close_confirmation(
            "bash.exe",
            &command(&["-li"])
        ));
        assert!(!profile_args_require_close_confirmation(
            "cmd.exe",
            &command(&["/t:0A"])
        ));
        assert!(profile_args_require_close_confirmation(
            "cmd.exe",
            &command(&["/t:unknown"])
        ));
        assert!(profile_args_require_close_confirmation(
            "nu.exe",
            &command(&["--no-config-file"])
        ));
    }

    #[test]
    fn other_shells_keep_their_arguments() {
        let mut profile = profile("Command Prompt");
        profile.program = "cmd.exe".to_string();
        profile.args = vec!["/k".into(), "echo hello".into()];

        assert_eq!(shell_args(&profile, true), profile.args);
    }

    #[test]
    fn terminal_input_needs_no_overlay_no_shortcut_and_a_live_shell() {
        assert!(terminal_input_allowed(false, false, false, false));
        assert!(
            !terminal_input_allowed(true, false, false, false),
            "overlay owns the keys"
        );
        assert!(
            !terminal_input_allowed(false, true, false, false),
            "shortcut consumed the key"
        );
        assert!(
            !terminal_input_allowed(false, false, true, false),
            "exited shell has no PTY"
        );
        assert!(
            !terminal_input_allowed(false, false, false, true),
            "a real text edit owns the keyboard"
        );
        assert!(!terminal_input_allowed(true, true, true, true));
    }

    #[test]
    fn blurred_search_releases_keyboard_to_the_terminal() {
        assert!(
            !overlay_blocks_shortcuts(OverlayKind::Search, false, false),
            "a search bar left visible after a grid click must not trap shortcuts"
        );
        assert!(
            overlay_blocks_shortcuts(OverlayKind::Search, true, false),
            "the query field still owns keys while focused"
        );
        assert!(!terminal_overlay_blocks_input(OverlayKind::Search));
        assert!(terminal_overlay_blocks_input(OverlayKind::Palette));
        assert!(overlay_blocks_shortcuts(OverlayKind::Search, false, true));

        assert!(terminal_input_allowed(
            terminal_overlay_blocks_input(OverlayKind::Search),
            false,
            false,
            false,
        ));
        assert!(!terminal_input_allowed(
            terminal_overlay_blocks_input(OverlayKind::Search),
            false,
            false,
            overlay_blocks_shortcuts(OverlayKind::Search, false, true),
        ));
        assert!(!terminal_input_allowed(
            terminal_overlay_blocks_input(OverlayKind::Search),
            false,
            false,
            true,
        ));
    }

    /// Regression: the grid takes egui focus when clicked, and both gates once
    /// keyed off `egui_wants_keyboard_input()`, so one click in the terminal
    /// killed all later keystrokes *and* every shortcut. This runs a real
    /// `egui::Context` so `request_focus()` produces the same memory state the
    /// app sees.
    #[test]
    fn clicking_the_grid_does_not_block_terminal_input() {
        let ctx = egui::Context::default();
        // Two frames, because focus is only observable through the memory the
        // following frame reads; the widget stays alive so focus is not
        // surrendered as "uninterested".
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let response = ui.allocate_response(ui.available_size(), Sense::click());
                response.request_focus();
            });
            // No renderer in a headless test; the font texture delta must be
            // acknowledged or `epaint` panics when it is dropped.
            output.textures_delta.clear();
        }

        assert!(
            ctx.egui_wants_keyboard_input(),
            "the grid-like widget really holds egui focus"
        );
        assert!(
            !ctx.text_edit_focused(),
            "a non-text widget is not a focused text edit"
        );
        assert!(
            terminal_input_allowed(false, false, false, ctx.text_edit_focused()),
            "a focused grid must never suppress terminal bytes"
        );
        assert!(
            shortcuts_gate(&ctx, false, false),
            "a focused grid must not disable global shortcuts"
        );
    }

    /// Companion to the test above: a real `TextEdit` still owns the keyboard,
    /// so shortcuts must stay out of the way while the user is typing.
    #[test]
    fn a_focused_text_edit_blocks_shortcuts() {
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let mut text = String::new();
                let response = ui.text_edit_singleline(&mut text);
                response.request_focus();
            });
            output.textures_delta.clear();
        }

        assert!(ctx.text_edit_focused(), "the text edit holds the keyboard");
        assert!(
            !shortcuts_gate(&ctx, false, false),
            "shortcuts must yield to a focused text field"
        );
        assert!(
            !terminal_input_allowed(false, false, false, ctx.text_edit_focused()),
            "terminal bytes must also yield to a real text field"
        );
    }

    #[test]
    fn pending_input_keeps_newest_events_and_encodes_an_exit() {
        let mut pending = Vec::new();
        let mut events = Vec::new();
        for index in 0..(MAX_PENDING_INPUT_EVENTS + 10) {
            events.push(Event::Text(format!("{index}")));
        }
        push_pending_input(&mut pending, events);
        assert_eq!(pending.len(), MAX_PENDING_INPUT_EVENTS);
        assert!(
            matches!(pending.first(), Some(Event::Text(text)) if text == "10"),
            "the oldest pre-attach keys are discarded, not the newest"
        );

        let exit = session_input_events(&[
            Event::Text("exit".to_string()),
            Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::default(),
            },
        ]);
        let view = TerminalView::default();
        assert_eq!(
            view.encode_input(
                &exit,
                Modifiers::default(),
                illness_term::TermModes::default(),
                true,
            ),
            Some(b"exit\r".to_vec()),
            "buffered pre-attach typing is written once the session attaches"
        );

        let shift_enter = session_input_events(&[Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: shift(),
        }]);
        assert_eq!(
            view.encode_input(
                &shift_enter,
                shift(),
                illness_term::TermModes::default(),
                false,
            ),
            Some(b"\r".to_vec()),
            "with the mapping disabled, Shift+Enter replays as a plain CR"
        );
    }

    #[test]
    fn recovery_is_bounded_and_respects_a_deliberate_exit() {
        // A profile that fails during startup must not become "no tabs".
        assert!(needs_recovery(Duration::ZERO, false, None, None, false));
        assert!(needs_recovery(
            Duration::from_millis(100),
            false,
            Some(0),
            None,
            false
        ));
        assert!(needs_recovery(
            STARTUP_RECOVERY_WINDOW - Duration::from_millis(1),
            false,
            Some(0),
            None,
            false
        ));
        // A deliberate `exit` after typing closes only with a confirmed 0 and
        // no input close to the exit.
        assert!(!needs_recovery(
            Duration::from_millis(200),
            true,
            Some(0),
            None,
            false
        ));
        // A missing status is a race, never a normal exit.
        assert!(needs_recovery(
            Duration::from_millis(200),
            true,
            None,
            None,
            false
        ));
        // A non-zero status inside the window is still a failure.
        assert!(needs_recovery(
            Duration::from_millis(200),
            true,
            Some(1),
            None,
            false
        ));
        // After the startup window an unattended clean exit is expected.
        assert!(!needs_recovery(
            Duration::from_secs(600),
            false,
            Some(0),
            None,
            false
        ));
        assert!(!needs_recovery(
            STARTUP_RECOVERY_WINDOW + Duration::from_millis(1),
            false,
            Some(0),
            None,
            false
        ));
        // An abnormal exit is never a normal exit, however old the tab is.
        assert!(needs_recovery(
            Duration::from_secs(600),
            true,
            Some(1),
            None,
            false
        ));
        assert!(needs_recovery(
            Duration::from_secs(600),
            false,
            Some(1),
            None,
            false
        ));
        assert!(needs_recovery(
            Duration::from_secs(600),
            true,
            None,
            None,
            false
        ));
        assert!(needs_recovery(
            Duration::from_secs(600),
            false,
            None,
            None,
            false
        ));
        assert!(needs_recovery(
            STARTUP_RECOVERY_WINDOW + Duration::from_millis(1),
            false,
            None,
            None,
            false
        ));
    }

    #[test]
    fn clean_exit_soon_after_input_keeps_the_tab() {
        // A TUI that exits 0 on the same keystroke is not a deliberate `exit`:
        // the input lands milliseconds before the child goes away.
        assert!(needs_recovery(
            Duration::from_secs(30),
            true,
            Some(0),
            Some(Duration::from_millis(50)),
            false
        ));
        // Two seconds of quiet means the user asked for the exit.
        assert!(!needs_recovery(
            Duration::from_secs(30),
            true,
            Some(0),
            Some(Duration::from_secs(2)),
            false
        ));
        // The boundary is exclusive: exactly the window is not "recent".
        assert!(!needs_recovery(
            Duration::from_secs(30),
            true,
            Some(0),
            Some(RECENT_INPUT_WINDOW),
            false
        ));
        // No input inside the startup window still recovers.
        assert!(needs_recovery(
            Duration::from_millis(100),
            false,
            Some(0),
            None,
            false
        ));
        // Recent input never turns a crash into a normal exit.
        assert!(needs_recovery(
            Duration::from_secs(30),
            true,
            Some(1),
            Some(Duration::from_millis(50)),
            false
        ));
    }

    #[test]
    fn submitted_line_closes_but_a_bare_keypress_keeps_the_tab() {
        // `exit` + Enter 10 ms before the exit: the input completed a line, so
        // this is a deliberate exit and the tab closes.
        assert!(!needs_recovery(
            Duration::from_secs(30),
            true,
            Some(0),
            Some(Duration::from_millis(10)),
            true
        ));
        // The same input with no line completed is a TUI keystroke: keep it.
        assert!(needs_recovery(
            Duration::from_secs(30),
            true,
            Some(0),
            Some(Duration::from_millis(10)),
            false
        ));
        // Ctrl+D (`\x04`) completes a line and closes.
        assert!(!needs_recovery(
            Duration::from_secs(30),
            true,
            Some(0),
            Some(Duration::from_millis(10)),
            true
        ));
        // Two seconds of quiet closes whether or not a line was submitted.
        assert!(!needs_recovery(
            Duration::from_secs(30),
            true,
            Some(0),
            Some(Duration::from_secs(2)),
            false
        ));
        // A crash keeps the tab even after a submitted line.
        assert!(needs_recovery(
            Duration::from_secs(30),
            true,
            Some(1),
            Some(Duration::from_millis(10)),
            true
        ));
    }

    #[test]
    fn only_a_completed_line_counts_as_submitted_input() {
        assert!(completes_line(b"\r"));
        assert!(completes_line(b"\n"));
        assert!(completes_line(b"exit\r"));
        assert!(completes_line(b"\x04"));
        // Trailing zero padding does not hide the real last byte.
        assert!(completes_line(b"exit\r\x00\x00"));
        assert!(!completes_line(b""));
        assert!(!completes_line(b"\x00"));
        assert!(!completes_line(b"e"));
        assert!(!completes_line(b"\x1b[A"));
        // EOT only counts when the write is exactly that one byte.
        assert!(!completes_line(b"\x00\x04\x00"));
        assert!(!completes_line(b"\x04x"));
    }

    #[test]
    fn exit_age_is_frozen_when_the_exit_is_handled() {
        let profile = profile("Shell");
        let mut tab = Tab::pending(1, &profile, None);
        let input_at = Instant::now();
        tab.user_acted = true;
        tab.last_input_at = Some(input_at);
        tab.line_submitted = false;
        // The child exits 10 ms after the keystroke. A slow teardown means the
        // decision is only painted two seconds later.
        let exit_at = input_at + Duration::from_millis(10);
        note_child_exit(&mut tab, Some(0), exit_at);
        assert_eq!(tab.input_before_exit, Some(Duration::from_millis(10)));
        // The later frame's clock must not age the stored value into "quiet".
        assert!(should_keep_exited_tab(
            &tab,
            exit_at + Duration::from_secs(2)
        ));
        assert!(should_keep_exited_tab(
            &tab,
            exit_at + Duration::from_secs(30)
        ));

        // A second exit event does not overwrite the first measurement.
        note_child_exit(&mut tab, None, exit_at + Duration::from_secs(5));
        assert_eq!(tab.input_before_exit, Some(Duration::from_millis(10)));
    }

    #[test]
    fn submitted_line_closes_on_a_delayed_frame() {
        let profile = profile("Shell");
        let mut tab = Tab::pending(2, &profile, None);
        let input_at = Instant::now();
        tab.user_acted = true;
        tab.last_input_at = Some(input_at);
        tab.line_submitted = true;
        let exit_at = input_at + Duration::from_millis(10);
        note_child_exit(&mut tab, Some(0), exit_at);
        assert!(!should_keep_exited_tab(&tab, exit_at));
        // Even a very late frame keeps closing: the stored age is 10 ms and
        // the submitted line rules out recovery.
        assert!(!should_keep_exited_tab(
            &tab,
            exit_at + Duration::from_secs(30)
        ));
    }

    #[test]
    fn chrome_clicks_are_not_shell_activity() {
        let key = Event::Key {
            key: Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
        };
        let text = Event::Text("a".to_string());
        let pointer = Event::PointerButton {
            pos: pos2(10.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::default(),
        };
        let wheel = Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, 20.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: Modifiers::default(),
        };
        let moved = Event::PointerMoved(pos2(5.0, 5.0));

        let session = session_input_events(&[key.clone(), text.clone(), pointer, wheel, moved]);
        assert_eq!(session, vec![key, text]);
        assert!(
            session_input_events(&[
                Event::PointerButton {
                    pos: pos2(1.0, 1.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::default(),
                },
                Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: vec2(0.0, 1.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: Modifiers::default(),
                },
            ])
            .is_empty(),
            "titlebar/plus/settings clicks must not mark the shell used"
        );
    }

    #[test]
    fn spawn_wait_times_out_and_cancels() {
        let (sender, receiver) = mpsc::channel::<u8>();
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        assert_eq!(
            wait_for_spawn(&receiver, &cancel, Duration::from_millis(30)),
            SpawnWait::Timeout
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(sender);

        let (_sender, receiver) = mpsc::channel::<u8>();
        let cancel = AtomicBool::new(true);
        let started = Instant::now();
        assert_eq!(
            wait_for_spawn(&receiver, &cancel, Duration::from_secs(5)),
            SpawnWait::Cancelled
        );
        assert!(started.elapsed() < Duration::from_millis(500));

        let (sender, receiver) = mpsc::channel::<u8>();
        sender.send(7).expect("send");
        let cancel = AtomicBool::new(false);
        assert_eq!(
            wait_for_spawn(&receiver, &cancel, Duration::from_secs(1)),
            SpawnWait::Ready(7)
        );
    }

    #[test]
    fn cold_unc_cancel_and_closed_tab_results_are_discarded() {
        // A stuck CreateProcess on a cold share is abandoned as soon as the tab
        // is closed; the wait does not run out the full attempt deadline.
        let (sender, receiver) = mpsc::channel::<u8>();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let _ = sender.send(1);
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            setter.store(true, Ordering::Release);
        });
        let started = Instant::now();
        assert_eq!(
            wait_for_spawn(&receiver, &cancel, Duration::from_secs(5)),
            SpawnWait::Cancelled
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "closing the tab must interrupt the spawn wait quickly"
        );

        // A tab that was closed has no target: the late session is dropped
        // rather than attached to another tab.
        let profile = profile("PowerShell");
        let mut tabs = vec![TabEntry::Terminal(Box::new(Tab::pending(
            4,
            &profile,
            Some(PathBuf::from(r"\\cold\share")),
        )))];
        assert!(terminal_tab_mut(&mut tabs, 4).is_some());
        assert!(terminal_tab_mut(&mut tabs, 5).is_none());
    }

    #[test]
    fn stale_native_text_selection_cannot_mutate_another_tab() {
        use egui::accesskit::{
            Action, ActionData, ActionRequest, Role, TextPosition, TextSelection, TreeId,
        };

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        fonts::install(&ctx);
        let config = Config::default();
        let theme = Theme::by_name(&config.theme);
        let tokens = tokens_for(theme, ctx.pixels_per_point());
        let mut atlas = GlyphAtlas::new(
            &ctx,
            fonts::CASCADIA_MONO,
            config.font_size,
            ctx.pixels_per_point(),
        );
        atlas.set_line_height(config.line_height);
        let make_tab = |id, text: &str| {
            let mut tab = Tab::pending(id, &Profile::default(), None);
            let session = Session::without_pty(40, 8, None);
            session.feed_for_test(text.as_bytes());
            tab.session = Some(session);
            Box::new(tab)
        };
        let mut tabs = [make_tab(41, "A界 alpha"), make_tab(42, "B-local terminal")];

        // Select the real tab entering the unchanged production draw. No ID is
        // guessed: both the terminal target and UTF-8 TextRun come from egui's
        // published native tree, and the same A request is replayed after a
        // selected-tab switch.
        let mut draw = |active: usize, events| {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(960.0, 540.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::no_frame().show(ctx, |ui| {
                        let _ = draw_active_terminal_grid(
                            ui,
                            &mut tabs[active],
                            TerminalGridStyle {
                                theme,
                                config: &config,
                                tokens: &tokens,
                                material: config.material,
                            },
                            &mut atlas,
                            None,
                        );
                    });
                },
            );
            let selected = tabs[active]
                .session
                .as_ref()
                .and_then(Session::selection_to_string);
            (output, selected)
        };

        let (mut first, _) = draw(0, Vec::new());
        let update = first
            .platform_output
            .accesskit_update
            .take()
            .expect("the real terminal publishes an enabled native tree");
        first.textures_delta.clear();
        let terminal_id = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Terminal)
            .map(|(id, _)| *id)
            .expect("real Terminal node");
        let text_run_id = update
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == Role::TextRun
                    && node
                        .value()
                        .is_some_and(|text| text.starts_with("A界 alpha"))
            })
            .map(|(id, _)| *id)
            .expect("real nonempty UTF-8 terminal TextRun");
        let request = ActionRequest {
            action: Action::SetTextSelection,
            target_tree: TreeId::ROOT,
            target_node: terminal_id,
            data: Some(ActionData::SetTextSelection(TextSelection {
                anchor: TextPosition {
                    node: text_run_id,
                    character_index: 0,
                },
                focus: TextPosition {
                    node: text_run_id,
                    character_index: 4,
                },
            })),
        };

        let (mut accepted, a_selection) =
            draw(0, vec![Event::AccessKitActionRequest(request.clone())]);
        accepted.platform_output.accesskit_update.take();
        accepted.textures_delta.clear();
        assert_eq!(
            a_selection.as_deref(),
            Some("A界 a"),
            "tab A accepts its own genuine native scalar-indexed selection",
        );

        let (mut replayed, b_selection) = draw(1, vec![Event::AccessKitActionRequest(request)]);
        replayed.platform_output.accesskit_update.take();
        replayed.textures_delta.clear();
        assert_eq!(
            b_selection, None,
            "tab A's stale native request must not select text in newly active tab B",
        );
    }

    #[test]
    fn encoded_input_returns_to_live_but_preedit_and_mouse_do_not() {
        for events in [
            vec![Event::Text("x".to_string())],
            vec![Event::Ime(egui::ImeEvent::Commit("你".to_string()))],
            vec![Event::Paste("exit\r".to_string())],
        ] {
            let session = Session::without_pty(20, 5, None);
            session.selection_set_viewport(
                illness_term::SelectionType::Simple,
                (0, 0),
                illness_term::Side::Left,
                (3, 0),
                illness_term::Side::Left,
                0,
            );
            assert!(
                !session.snapshot().selection.is_empty(),
                "selection fixture must be real"
            );
            let mut tab = Tab::pending(7, &Profile::default(), None);
            tab.session = Some(session);
            tab.view.scroll_target = 7;

            assert!(write_encoded_input(
                &mut tab,
                &events,
                Modifiers::default(),
                true,
            ));
            assert!(
                tab.session
                    .as_ref()
                    .expect("live session")
                    .snapshot()
                    .selection
                    .is_empty(),
                "input clears a real selection"
            );
            assert_eq!(tab.view.scroll_target, 0, "actual bytes snap to live once");
            assert!(tab.user_acted);
        }

        let preedit = Event::Ime(egui::ImeEvent::Preedit {
            text: "ni".to_string(),
            active_range_chars: None,
        });
        let mouse = Event::PointerButton {
            pos: Pos2::ZERO,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::default(),
        };
        for event in [preedit, mouse] {
            let session = Session::without_pty(20, 5, None);
            session.selection_set_viewport(
                illness_term::SelectionType::Simple,
                (0, 0),
                illness_term::Side::Left,
                (3, 0),
                illness_term::Side::Left,
                0,
            );
            let mut tab = Tab::pending(7, &Profile::default(), None);
            tab.session = Some(session);
            tab.view.scroll_target = 7;
            assert!(!write_encoded_input(
                &mut tab,
                &[event],
                Modifiers::default(),
                true,
            ));
            assert_eq!(tab.view.scroll_target, 7);
            assert!(!tab.user_acted);
            assert!(
                !tab.session
                    .as_ref()
                    .expect("live session")
                    .snapshot()
                    .selection
                    .is_empty(),
                "bookkeeping preserves selection"
            );
        }
    }

    #[test]
    fn terminal_pastes_return_live_and_shortcut_repeat_stays_consumed() {
        let mut ordinary = Tab::pending(11, &Profile::default(), None);
        ordinary.session = Some(Session::without_pty(20, 5, None));
        ordinary.view.scroll_target = 9;
        assert!(write_formatted_paste(&mut ordinary, "ordinary", false));
        assert_eq!(ordinary.view.scroll_target, 0);
        assert!(ordinary.user_acted);

        let bindings = &Config::default().keybindings;
        let key = |repeat| Event::Key {
            key: Key::V,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: ctrl_shift(),
        };
        let mut events = vec![key(false), key(true)];
        let shortcuts = take_shortcuts(&mut events, bindings, false)
            .expect("terminal Ctrl+Shift+V is an application shortcut");
        assert_eq!(shortcuts, vec![Shortcut::Paste]);
        assert!(events.is_empty(), "repeat must never become another paste");

        let mut shortcut = Tab::pending(12, &Profile::default(), None);
        shortcut.session = Some(Session::without_pty(20, 5, None));
        shortcut.view.scroll_target = 8;
        for action in shortcuts {
            match action {
                Shortcut::Paste => {
                    assert!(write_formatted_paste(
                        &mut shortcut,
                        "shortcut paste",
                        false,
                    ));
                }
                other => panic!("unexpected shortcut: {other:?}"),
            }
        }
        assert_eq!(
            shortcut.view.scroll_target, 0,
            "shortcut paste snaps exactly once"
        );
        assert!(shortcut.user_acted);

        shortcut.view.scroll_target = 8;
        assert!(!write_formatted_paste(&mut shortcut, "", false));
        assert_eq!(
            shortcut.view.scroll_target, 8,
            "empty writes do not snap the viewport"
        );
    }

    #[test]
    fn needs_paste_confirmation_checks_warning_mode_and_control_chars() {
        assert!(!needs_paste_confirmation("hello", false, true));
        assert!(needs_paste_confirmation("a\nb", false, true));
        assert!(needs_paste_confirmation("a\rb", false, true));
        assert!(needs_paste_confirmation("\x1b[31mhi", false, true));
        assert!(needs_paste_confirmation("stop\x03", false, true));
        assert!(needs_paste_confirmation("eof\x04", false, true));
        assert!(needs_paste_confirmation("csi\u{009b}A", false, true));
        assert!(!needs_paste_confirmation("a\nb", true, true));
        assert!(!needs_paste_confirmation("a\nb", false, false));
    }

    #[test]
    fn confirm_pending_paste_guards_active_tab_identity() {
        let mut first = Tab::pending(10, &Profile::default(), None);
        first.session = Some(Session::without_pty(20, 5, None));
        let mut second = Tab::pending(20, &Profile::default(), None);
        second.session = Some(Session::without_pty(20, 5, None));
        let mut tabs = vec![
            TabEntry::Terminal(Box::new(first)),
            TabEntry::Terminal(Box::new(second)),
        ];

        let mut overlays = OverlayState::default();
        overlays.open_paste_confirmation(10, "echo hi\n".to_string());
        assert!(!IllnessApp::confirm_pending_paste_state(
            &mut tabs,
            1,
            &mut overlays
        ));
        assert_eq!(overlays.kind, OverlayKind::None);
        assert!(overlays.pending_paste.is_none());

        overlays.open_paste_confirmation(20, "echo ok\n".to_string());
        assert!(IllnessApp::confirm_pending_paste_state(
            &mut tabs,
            1,
            &mut overlays
        ));
        assert_eq!(overlays.kind, OverlayKind::None);
        assert!(overlays.pending_paste.is_none());
    }

    #[test]
    fn encoded_paste_result_rejects_switched_tab_and_surfaces_errors() {
        let mut first = Tab::pending(1, &Profile::default(), None);
        first.session = Some(Session::without_pty(20, 5, None));
        let mut second = Tab::pending(2, &Profile::default(), None);
        second.session = Some(Session::without_pty(20, 5, None));
        let tabs = vec![
            TabEntry::Terminal(Box::new(first)),
            TabEntry::Terminal(Box::new(second)),
        ];

        let dir = std::env::temp_dir().join(format!(
            "illness-paste-async-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let mut staging = PasteStaging::new();
        staging.dir = dir.clone();

        let err = resolve_encoded_paste(&tabs, 1, &mut staging, (2, Err("boom".to_owned())));
        assert_eq!(err, Err("Could not paste image: boom".to_owned()));
        assert!(staging.files.is_empty());

        let switched = resolve_encoded_paste(&tabs, 1, &mut staging, (1, Ok(vec![1, 2, 3, 4])));
        assert_eq!(
            switched,
            Err("Image paste cancelled: active tab changed".to_owned())
        );
        assert!(
            staging.files.is_empty(),
            "switched-tab paste must not stage a file"
        );

        let staged = resolve_encoded_paste(&tabs, 1, &mut staging, (2, Ok(vec![137, 80, 78, 71])))
            .expect("matching active tab should stage PNG");
        assert!(staged.is_file());
        assert_eq!(staging.files.len(), 1);
        drop(staging);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_input_is_cleared_when_a_spawn_fails() {
        let profile = profile("Missing");
        let mut tab = Tab::pending(9, &profile, Some(PathBuf::from(r"C:\gone")));
        tab.pending_input.push(Event::Text("exit\r".to_string()));
        apply_spawn_outcome(&mut tab, Err("program not found".to_string()));
        assert!(
            tab.pending_input.is_empty(),
            "keys typed while starting must not survive a failed spawn"
        );
    }

    #[test]
    fn sessionless_placeholder_keeps_the_material_alpha() {
        for theme in Theme::all() {
            let tokens = Tokens::from_theme(theme);
            assert_eq!(placeholder_fill(&tokens, Material::Solid), tokens.bg);
            for (material, alpha) in [
                (Material::Mica, design::material_alpha(Material::Mica)),
                (Material::Acrylic, design::material_alpha(Material::Acrylic)),
            ] {
                let fill = placeholder_fill(&tokens, material);
                assert_eq!(fill.a(), alpha, "{} {material:?}", theme.name);
                let [red, green, blue, _] = fill.to_srgba_unmultiplied();
                assert!(
                    red.abs_diff(tokens.bg.r()) <= 2
                        && green.abs_diff(tokens.bg.g()) <= 2
                        && blue.abs_diff(tokens.bg.b()) <= 2,
                    "{} {material:?} must keep the theme background color",
                    theme.name
                );
                assert_ne!(fill.a(), 255, "the native backdrop must show through");
            }
        }
    }

    #[test]
    fn spawn_result_is_kept_for_recovery_without_a_status() {
        // `remove_exited_tabs` uses this predicate before the ChildExit event
        // can be drained; a missing status must never close the tab.
        assert!(needs_recovery(Duration::ZERO, true, None, None, false));
        assert!(needs_recovery(
            STARTUP_RECOVERY_WINDOW,
            true,
            None,
            None,
            false
        ));
    }

    #[test]
    fn spawn_failure_is_a_recovery_tab_without_a_session() {
        let profile = profile("Missing");
        let mut tab = Tab::pending(9, &profile, Some(PathBuf::from(r"C:\gone")));
        assert!(tab.session.is_none());
        assert!(!tab.recovery);

        apply_spawn_outcome(
            &mut tab,
            Err("Could not start Missing: program not found".to_string()),
        );

        assert!(tab.recovery);
        assert!(tab.session.is_none());
        assert_eq!(
            tab.error.as_deref(),
            Some("Could not start Missing: program not found")
        );
        assert_eq!(tab.profile_name, "Missing");
    }

    #[test]
    fn recovery_card_is_opaque_in_every_theme() {
        for theme in Theme::all() {
            let tokens = Tokens::from_theme(theme);
            let frame = recovery_frame(&tokens);
            assert_eq!(frame.fill, tokens.bg_elev);
            assert_eq!(
                frame.fill.a(),
                255,
                "card must cover the terminal in {}",
                theme.name
            );
            assert_eq!(frame.stroke.color, tokens.border);
        }
    }

    #[test]
    fn powershell_is_recognized_without_the_exe_suffix() {
        assert!(is_power_shell("pwsh"));
        assert!(is_power_shell("pwsh.exe"));
        assert!(is_power_shell("powershell"));
        assert!(is_power_shell(r"C:\Program Files\PowerShell\7\pwsh.exe"));
        assert!(!is_power_shell("cmd.exe"));
        assert!(!is_power_shell("my-pwsh-wrapper.exe"));
    }

    #[test]
    fn pwsh_without_exe_gets_the_cwd_hook() {
        let mut profile = profile("PowerShell");
        profile.program = "pwsh".to_string();

        let args = shell_args(&profile, true);

        assert_eq!(&args[..2], ["-NoExit", "-Command"]);
        assert_eq!(args[2], POWERSHELL_CWD_HOOK);
    }

    #[test]
    fn ctrl_plus_zooms_in_with_or_without_shift_and_formats_display_chords() {
        let bindings = &Config::default().keybindings;
        assert_eq!(
            shortcut_for(Key::Plus, ctrl(), bindings),
            Some(Shortcut::ZoomIn)
        );
        assert_eq!(
            shortcut_for(Key::Plus, ctrl_shift(), bindings),
            Some(Shortcut::ZoomIn)
        );
        assert_eq!(format_display_chord("ctrl+shift+p"), "Ctrl+Shift+P");
        assert_eq!(format_display_chord("ctrl+,"), "Ctrl+,");
    }

    #[test]
    fn prompt_hook_targets_location_changes_and_default_prompts_only() {
        assert!(POWERSHELL_CWD_HOOK.contains("LocationChangedAction"));
        assert!(POWERSHELL_CWD_HOOK.contains("$nestedPromptLevel"));
        // The custom prompt assignment is inside the 5.1-only `elseif` guard.
        let guard = POWERSHELL_CWD_HOOK
            .find("elseif")
            .expect("the prompt fallback is guarded");
        let wrap = POWERSHELL_CWD_HOOK
            .find("$global:__illness_prompt = $function:prompt")
            .expect("the default prompt fallback exists");
        assert!(guard < wrap);
    }

    #[cfg(target_os = "windows")]
    fn test_powershells() -> Vec<std::path::PathBuf> {
        use std::process::Command;

        let mut shells = Vec::new();
        if Command::new("pwsh")
            .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
            .status()
            .is_ok_and(|status| status.success())
        {
            shells.push(std::path::PathBuf::from("pwsh"));
        }
        if let Some(powershell) = std::env::var_os("SystemRoot").map(|root| {
            std::path::PathBuf::from(root)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        }) && powershell.is_file()
        {
            shells.push(powershell);
        }
        shells
    }

    #[cfg(target_os = "windows")]
    fn run_powershell(shell: &std::path::Path, script: &str) -> String {
        use std::process::Command;

        let output = Command::new(shell)
            .args(["-NoLogo", "-NoProfile", "-Command", script])
            .output()
            .expect("run PowerShell");
        assert!(
            output.status.success(),
            "PowerShell failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn prompt_hook_chains_existing_location_changed_action() {
        for shell in test_powershells() {
            let script = format!(
                "$inv = $ExecutionContext.SessionState.InvokeCommand; \
                 if (-not $inv.PSObject.Properties['LocationChangedAction']) {{ 'SKIP'; exit 0 }}; \
                 $global:seen = $false; \
                 $inv.LocationChangedAction = {{ $global:seen = $true }}; \
                 {POWERSHELL_CWD_HOOK}; \
                 Set-Location $env:TEMP; \
                 if ($global:seen -and ([Environment]::CurrentDirectory -ieq [IO.Path]::GetFullPath($env:TEMP))) {{ 'CHAINED' }} else {{ \"FAIL seen=$global:seen cwd=$([Environment]::CurrentDirectory)\" }}"
            );
            let output = run_powershell(&shell, &script);
            assert!(
                output.contains("CHAINED") || output.contains("SKIP"),
                "hook must chain pre-existing LocationChangedAction in {}, got {output:?}",
                shell.display()
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn prompt_hook_preserves_a_custom_prompts_success_status() {
        for shell in test_powershells() {
            let script = format!(
                "function global:prompt {{ \"CUSTOM ok=$? \" }}; {POWERSHELL_CWD_HOOK}; \
                 try {{ throw 'illness-test' }} catch {{}}; prompt"
            );
            let output = run_powershell(&shell, &script);
            assert!(
                output.contains("CUSTOM ok=False"),
                "a custom prompt must still see the failed command in {}, got {output:?}",
                shell.display()
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn prompt_hook_syncs_cwd_for_the_default_prompt() {
        for shell in test_powershells() {
            let script = format!(
                "{POWERSHELL_CWD_HOOK}; Set-Location $env:TEMP; prompt | Out-Null; \
                 if ([Environment]::CurrentDirectory -ieq [IO.Path]::GetFullPath($env:TEMP)) {{ 'MATCH' }} else {{ [Environment]::CurrentDirectory }}"
            );
            let output = run_powershell(&shell, &script);
            assert!(
                output.contains("MATCH"),
                "the cwd hook must update the process directory in {}, got {output:?}",
                shell.display()
            );
        }
    }

    /// A pointer sample over a bare, inert grid cell, already inside it.
    fn grid_hover() -> PointerSample {
        PointerSample {
            pos: Some(pos2(400.0, 400.0)),
            in_chrome: false,
            on_scrollbar: false,
            scrollbar_changed: false,
            entered_grid: false,
            motion_wanted: false,
            ime_preedit: false,
            ctrl: false,
            overlay_open: false,
            pointing: false,
        }
    }

    #[test]
    fn pointer_gate_repaints_for_chrome_and_overlays_only() {
        assert!(pointer_repaints(&PointerSample {
            in_chrome: true,
            pos: Some(pos2(40.0, 12.0)),
            ..grid_hover()
        }));
        assert!(!pointer_repaints(&grid_hover()));
        assert!(pointer_repaints(&PointerSample {
            ctrl: true,
            ..grid_hover()
        }));
        assert!(pointer_repaints(&PointerSample {
            overlay_open: true,
            ..grid_hover()
        }));
        assert!(pointer_repaints(&PointerSample {
            pos: None,
            ..grid_hover()
        }));
    }

    #[test]
    fn grid_hover_skips_repaint() {
        assert!(!pointer_repaints(&grid_hover()));
    }

    #[test]
    fn titlebar_hover_repaints() {
        assert!(pointer_repaints(&PointerSample {
            in_chrome: true,
            pos: Some(pos2(40.0, 12.0)),
            ..grid_hover()
        }));
    }

    #[test]
    fn scrollbar_band_hover_paints_only_on_a_transition() {
        // The bar's hover is one boolean for the whole band.
        let inside = PointerSample {
            pos: Some(pos2(1170.0, 400.0)),
            on_scrollbar: true,
            ..grid_hover()
        };
        assert!(pointer_repaints(&PointerSample {
            scrollbar_changed: true,
            ..inside
        }));
        assert!(!pointer_repaints(&inside));
        // A drag or an open overlay still follows the pointer along the band.
        assert!(pointer_repaints(&PointerSample {
            pointing: true,
            ..inside
        }));
        assert!(pointer_repaints(&PointerSample {
            overlay_open: true,
            ..inside
        }));
    }

    #[test]
    fn scrollbar_band_only_changes_on_entry_or_exit() {
        let mut memory = false;
        assert!(
            scrollbar_hover_changed(&mut memory, true),
            "entering the band paints"
        );
        assert!(
            !scrollbar_hover_changed(&mut memory, true),
            "a move along the band changes nothing"
        );
        assert!(
            scrollbar_hover_changed(&mut memory, false),
            "leaving the band clears the hover"
        );
        assert!(!scrollbar_hover_changed(&mut memory, false));
    }

    #[test]
    fn the_scrollbar_band_rect_is_the_strip_the_grid_leaves_out() {
        let (rect, _screen) = terminal_area();
        let band = scrollbar_band_rect(rect, 18.0);
        assert!(band.contains(pos2(rect.right() - 1.0, rect.top() + 1.0)));
        assert!(!band.contains(pos2(rect.right() - 19.0, rect.center().y)));
        // A band wider than the area cannot invert the strip.
        assert_eq!(scrollbar_band_rect(rect, rect.width() + 10.0), rect);
    }

    #[test]
    fn overlay_open_repaints() {
        assert!(pointer_repaints(&PointerSample {
            overlay_open: true,
            ..grid_hover()
        }));
    }

    #[test]
    fn link_hover_sample_repaints() {
        assert!(pointer_repaints(&PointerSample {
            ctrl: true,
            ..grid_hover()
        }));
    }

    #[test]
    fn a_link_hover_change_without_a_cell_change_repaints() {
        // The gate keys on the view's answer, not on Ctrl itself, so a Shift
        // override or a child that owns the pointer can flip the hand while
        // the cell stays put.
        let mut memory = None;
        assert!(!ctrl_hover_changed(&mut memory, Some((3, 3)), false));
        assert!(ctrl_hover_changed(&mut memory, Some((3, 3)), true));
        assert!(!ctrl_hover_changed(&mut memory, Some((3, 3)), true));
        assert!(ctrl_hover_changed(&mut memory, Some((3, 3)), false));
    }

    #[test]
    fn a_focus_loss_reaches_every_terminal_view() {
        let mut tabs = vec![
            TabEntry::Terminal(Box::new(Tab::pending(1, &Profile::default(), None))),
            TabEntry::Settings,
            TabEntry::Terminal(Box::new(Tab::pending(2, &Profile::default(), None))),
        ];
        // `host_focus_lost` is idempotent; a view with no press writes nothing.
        assert_eq!(notify_focus_lost(&mut tabs), 2);
    }

    #[test]
    fn pointer_left_repaints() {
        assert!(pointer_repaints(&PointerSample {
            pos: None,
            ..grid_hover()
        }));
    }

    #[test]
    fn selecting_repaints() {
        assert!(pointer_repaints(&PointerSample {
            pointing: true,
            ..grid_hover()
        }));
    }

    #[test]
    fn entering_the_inert_grid_repaints_once() {
        // Leaving a hover-lit widget for the grid must paint so egui starts its
        // hover fade-out; staying on grid cells keeps skipping.
        let entered = PointerSample {
            entered_grid: true,
            ..grid_hover()
        };
        assert!(pointer_repaints(&entered));
        assert!(!pointer_repaints(&grid_hover()));
    }

    #[test]
    fn a_move_into_a_new_cell_repaints_a_motion_grid() {
        // DECSET 1003 children get a report written when the pointer reaches a
        // different cell, so the paint is required.
        assert!(pointer_repaints(&PointerSample {
            motion_wanted: true,
            ..grid_hover()
        }));
    }

    #[test]
    fn a_move_inside_an_already_reported_cell_skips_the_repaint() {
        // The view's per-move answer is `false` for the last reported cell: a
        // full paint would write no bytes.
        assert!(!pointer_repaints(&grid_hover()));
    }

    /// A terminal area filling the window below a 40 pt titlebar.
    fn terminal_area() -> (Rect, Rect) {
        (
            Rect::from_min_max(pos2(0.0, 40.0), pos2(1000.0, 700.0)),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 700.0)),
        )
    }

    #[test]
    fn a_move_in_the_grid_gutter_skips_the_repaint() {
        // Padding between the cells and the inert rect edge is inside the inert
        // rect yet maps to no cell, so the view writes nothing and only the
        // per-move answer, not the mode, decides.
        let (rect, screen) = terminal_area();
        let inert = inert_grid(rect, 30.0, screen);
        let pos = pos2(960.0, 400.0);
        assert!(
            inert.contains(pos),
            "the gutter stays inside the inert rect"
        );
        assert!(!pointer_repaints(&PointerSample {
            pos: Some(pos),
            in_chrome: false,
            motion_wanted: false,
            ..grid_hover()
        }));
    }

    #[test]
    fn a_click_only_grid_skips_hover_repaints() {
        // DECSET 1002 with no button down writes nothing on a move, so the
        // recorded mode alone must not force a paint.
        assert!(!pointer_repaints(&grid_hover()));
    }

    #[test]
    fn a_view_without_grid_geometry_repaints_the_first_move() {
        // Before any frame recorded geometry the cell cannot be mapped, so the
        // move must paint.
        let view = TerminalView::default();
        assert!(view_motion_wanted(Some(&view), pos2(400.0, 400.0)));
        assert!(pointer_repaints(&PointerSample {
            motion_wanted: view_motion_wanted(Some(&view), pos2(400.0, 400.0)),
            ..grid_hover()
        }));
        // No view at all is chrome, which paints through `in_chrome`.
        assert!(!view_motion_wanted(None, pos2(400.0, 400.0)));
    }

    #[test]
    fn ime_preedit_repaints_hover() {
        // The candidate window is anchored at the hovered cell while composing.
        assert!(pointer_repaints(&PointerSample {
            ime_preedit: true,
            ..grid_hover()
        }));
    }

    #[test]
    fn inert_grid_excludes_scrollbar_and_resize_bands() {
        let (rect, screen) = terminal_area();
        let grid = inert_grid(rect, 30.0, screen);
        // A plain cell in the middle stays inert.
        assert!(grid.contains(pos2(500.0, 400.0)));
        // The scrollbar strip on the right is chrome.
        assert!(!grid.contains(pos2(990.0, 400.0)));
        // Every window resize band is chrome, so the cursor icon can change.
        assert!(!grid.contains(pos2(2.0, 400.0)));
        assert!(!grid.contains(pos2(998.0, 400.0)));
        assert!(!grid.contains(pos2(500.0, 698.0)));
        assert!(!grid.contains(pos2(2.0, 698.0)));
        // Inside the straight bands only 5 pt deep, so the rest of the left
        // padding gutter is inert.
        assert!(grid.contains(pos2(6.0, 400.0)));
        // Below the bottom band, the last row and its padding stay inert.
        assert!(grid.contains(pos2(500.0, 693.0)));
        // The titlebar sits above the terminal, so the first row is not chrome.
        assert!(grid.contains(pos2(500.0, 42.0)));
    }

    #[test]
    fn a_small_titlebar_still_keeps_the_top_resize_band_out_of_the_grid() {
        let rect = Rect::from_min_max(pos2(0.0, 4.0), pos2(1000.0, 700.0));
        let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 700.0));
        let grid = inert_grid(rect, 30.0, screen);
        assert!(!grid.contains(pos2(500.0, 4.5)), "top band is chrome");
        assert!(grid.contains(pos2(500.0, 6.0)), "plain cells stay inert");
    }

    #[test]
    fn the_padding_gutter_and_bottom_padding_stay_inert() {
        let (rect, screen) = terminal_area();
        // Padding (8 pt) plus the 30 pt scrollbar strip, as the paint pass
        // records it.
        let grid = inert_grid(rect, 38.0, screen);
        // The left and right padding gutters are not resize bands, so a parked
        // pointer there changes nothing: only the 5 pt bands paint.
        for pos in [pos2(6.5, 400.0), pos2(960.0, 400.0), pos2(500.0, 694.0)] {
            assert!(grid.contains(pos), "{pos:?} is inert padding");
            assert!(!pointer_repaints(&PointerSample {
                pos: Some(pos),
                in_chrome: false,
                ..grid_hover()
            }));
        }
        // The bottom padding gutter is only chrome where the resize band
        // actually is.
        assert!(!grid.contains(pos2(500.0, 697.0)));
        assert!(!grid.contains(pos2(4.0, 697.0)), "corner zone is chrome");
        assert!(!grid.contains(pos2(4.0, 400.0)), "edge band is chrome");
    }

    #[test]
    fn the_recovery_card_keeps_the_grid_out_of_the_inert_region() {
        let (rect, screen) = terminal_area();
        let grid = inert_grid(rect, 30.0, screen);
        // Hovering the card's buttons over the grid must keep painting.
        assert_eq!(recorded_inert(Some(grid), true), None);
        // Without a card the plain grid is still inert.
        assert_eq!(recorded_inert(Some(grid), false), Some(grid));
        assert_eq!(recorded_inert(None::<InertRegion>, false), None);
    }

    #[test]
    fn only_a_release_outside_the_window_is_swallowed() {
        // A release outside the window leaves egui-winit with no pointer
        // position, so the frame never reports it and only the host can end the
        // press.
        assert!(swallowed_release(true, false));
        // A normal release inside has a live position: the frame handles it,
        // and a second release would clear the press before the selection
        // finalizes.
        assert!(!swallowed_release(true, true));
        // A press is never a swallowed release, wherever it happens.
        assert!(!swallowed_release(false, false));
        assert!(!swallowed_release(false, true));
    }

    #[test]
    fn a_release_right_after_cursor_left_is_still_swallowed() {
        // winit reports presence in event order; egui's latest position is one
        // pass old. Leaving and releasing must be swallowed even if the last
        // painted pass still saw the pointer inside.
        let mut prev_inert = true;
        let mut down = true;
        let mut stale = false;
        // Leave while the button is still held: the drag stays live.
        leave_pointer_window(&mut down, &mut prev_inert, &mut stale, true);
        assert!(!stale, "a held drag crossing the edge stays live");
        assert!(!prev_inert, "the grid-entry memory is forgotten");
        // Release outside, which egui-winit drops for want of a position.
        let released = host_button_transition(&mut stale, &mut down, false, false);
        assert!(swallowed_release(released, false));
        assert!(stale, "the dropped release stays distrusted");
        // Re-entering after the outside release must not revive a ghost button.
        enter_pointer_window(&mut stale, false);
        assert!(!pointer_down_latched(&mut stale, true, false, true));
    }

    #[test]
    fn a_host_release_reaches_every_terminal_view() {
        let mut tabs = vec![
            TabEntry::Terminal(Box::new(Tab::pending(1, &Profile::default(), None))),
            TabEntry::Settings,
            TabEntry::Terminal(Box::new(Tab::pending(2, &Profile::default(), None))),
        ];
        let mut views = 0;
        for view in terminal_views(&mut tabs) {
            // Idempotent; a view without a press writes nothing.
            view.host_release(MouseButton::Left);
            views += 1;
        }
        assert_eq!(views, 2, "the settings tab has no terminal view");
    }

    #[test]
    fn the_right_band_only_reserves_room_for_a_real_scrollbar() {
        assert_eq!(scrollbar_hover_band(8.0, true), 8.0 + SCROLLBAR_HOVER_BAND);
        assert_eq!(scrollbar_hover_band(8.0, false), 8.0);
        // A negative padding cannot produce a negative band.
        assert_eq!(scrollbar_hover_band(-4.0, true), SCROLLBAR_HOVER_BAND);
        assert_eq!(scrollbar_hover_band(-4.0, false), 0.0);
    }

    #[test]
    fn an_empty_history_keeps_the_scrollbar_strip_inert() {
        let (rect, screen) = terminal_area();
        let strip = pos2(985.0, 400.0);
        // No scrollback: the bar does not exist, so the strip is padding and a
        // move across it must not repaint.
        let empty = inert_grid(rect, scrollbar_hover_band(8.0, false), screen);
        assert!(empty.contains(strip));
        assert!(!pointer_repaints(&PointerSample {
            pos: Some(strip),
            in_chrome: false,
            ..grid_hover()
        }));
        // With scrollback the bar highlights on hover and must repaint.
        let scrolled = inert_grid(rect, scrollbar_hover_band(8.0, true), screen);
        assert!(!scrolled.contains(strip));
        assert!(pointer_repaints(&PointerSample {
            pos: Some(strip),
            in_chrome: true,
            ..grid_hover()
        }));
    }

    #[test]
    fn a_drag_ending_outside_the_window_does_not_latch_the_gate() {
        let mut stale = false;
        assert!(pointer_down_latched(&mut stale, true, false, true));
        // egui keeps `any_down` set after `PointerGone`; without a position it
        // is a stale latch, not a drag.
        assert!(!pointer_down_latched(&mut stale, true, false, false));
        assert!(!pointer_down_latched(&mut stale, false, false, true));
        assert!(!pointer_down_latched(&mut stale, false, false, false));
    }

    #[test]
    fn re_entering_after_a_press_released_outside_stays_skipped() {
        let mut stale = false;
        assert!(
            pointer_down_latched(&mut stale, true, false, true),
            "a real held button paints"
        );
        // `pointer_left_window` marks the stale latch; egui still reports the
        // old button as down after re-entry.
        stale = true;
        assert!(!pointer_down_latched(&mut stale, true, false, true));
        assert!(
            !pointer_repaints(&PointerSample {
                pointing: false,
                ..grid_hover()
            }),
            "a re-entered move over the bare grid must not repaint"
        );
        // Only a fresh press with a live position clears the stale latch.
        assert!(pointer_down_latched(&mut stale, false, true, true));
        assert!(!stale);
        // A press without a position cannot clear it.
        stale = true;
        assert!(!pointer_down_latched(&mut stale, false, true, false));
        assert!(stale);
    }

    #[test]
    fn leaving_the_window_clears_the_pointer_gate_memory() {
        let (grid, screen) = terminal_area();
        let inert = inert_grid(grid, 30.0, screen);
        let pos = pos2(500.0, 400.0);
        let mut down = true;
        let mut prev_inert = true;

        reset_pointer_memory(&mut down, &mut prev_inert);
        assert!(!down, "a release outside the window must not stay latched");
        assert!(!prev_inert, "the grid-entry memory must be forgotten");

        // Re-entering directly onto the grid paints once to clear hover.
        let inside = inert.contains(pos);
        assert!(entered_inert(inside, &mut prev_inert));
        assert!(!entered_inert(inside, &mut prev_inert));
        // And the cleared latch no longer forces every move to paint.
        assert!(!pointer_repaints(&PointerSample {
            pos: Some(pos),
            in_chrome: false,
            on_scrollbar: false,
            scrollbar_changed: false,
            entered_grid: false,
            motion_wanted: false,
            ime_preedit: false,
            ctrl: false,
            overlay_open: false,
            pointing: down,
        }));
    }

    #[test]
    fn a_drag_that_leaves_and_returns_still_paints() {
        // Press on the grid, drag past the window edge, then come back with the
        // button still held: no new press arrives, so the exit must not latch.
        let mut down = false;
        let mut prev_inert = true;
        let mut stale = false;
        assert!(!host_button_transition(&mut stale, &mut down, true, true));
        leave_pointer_window(&mut down, &mut prev_inert, &mut stale, true);
        assert!(!stale, "a held drag is not stale");
        enter_pointer_window(&mut stale, true);
        assert!(!stale);
        // The next pass trusts egui's still-set `any_down` and keeps painting.
        assert!(pointer_down_latched(&mut stale, true, false, true));
        assert!(pointer_repaints(&PointerSample {
            pointing: true,
            ..grid_hover()
        }));
    }

    #[test]
    fn a_release_outside_then_re_entry_does_not_paint_forever() {
        // Press, leave, release outside (dropped by egui-winit), re-enter.
        let mut down = false;
        let mut prev_inert = false;
        let mut stale = false;
        assert!(!host_button_transition(&mut stale, &mut down, true, true));
        leave_pointer_window(&mut down, &mut prev_inert, &mut stale, true);
        // The release is outside, so the host latches the stale state.
        assert!(host_button_transition(&mut stale, &mut down, false, false));
        enter_pointer_window(&mut stale, false);
        assert!(stale);
        // egui still claims the button is down; the gate must not trust it.
        assert!(!pointer_down_latched(&mut stale, true, false, true));
        assert!(!pointer_repaints(&grid_hover()));
    }

    #[test]
    fn ctrl_hover_repaints_only_when_the_cell_or_ctrl_changes() {
        let mut memory = None;
        // A plain move with no Ctrl involvement never forces a paint, even when
        // it crosses into another cell.
        let mut plain = None;
        assert!(!ctrl_hover_changed(&mut plain, Some((0, 0)), false));
        assert!(!ctrl_hover_changed(&mut plain, Some((0, 1)), false));
        // The first Ctrl move paints so the hand can appear.
        assert!(ctrl_hover_changed(&mut memory, Some((1, 1)), true));
        // Staying in the same cell changes no pixel.
        assert!(!ctrl_hover_changed(&mut memory, Some((1, 1)), true));
        // Crossing into another cell may cross a link.
        assert!(ctrl_hover_changed(&mut memory, Some((1, 2)), true));
        // Releasing Ctrl paints once to clear the hand.
        assert!(ctrl_hover_changed(&mut memory, Some((1, 2)), false));
        // Plain moves are never forced to paint.
        assert!(!ctrl_hover_changed(&mut memory, Some((2, 2)), false));
        assert!(!ctrl_hover_changed(&mut memory, Some((2, 2)), false));
        // Pressing Ctrl again paints even on the unchanged cell.
        assert!(ctrl_hover_changed(&mut memory, Some((2, 2)), true));
        assert!(!ctrl_hover_changed(&mut memory, Some((2, 2)), true));
        // A gutter move has no cell; the first sample still paints once.
        assert!(ctrl_hover_changed(&mut memory, None, true));
        assert!(!ctrl_hover_changed(&mut memory, None, true));
    }

    #[test]
    fn a_ctrl_sweep_records_the_painted_cell() {
        let geometry = GridGeometry {
            rect: Rect::from_min_size(pos2(100.0, 50.0), vec2(160.0, 40.0)),
            padding: 8.0,
            metrics: CellMetrics {
                width: 8.0,
                height: 20.0,
                ..CellMetrics::default()
            },
            cells: (20, 2),
        };
        // One cell is 8x20 points, starting one padding inside the rect.
        assert_eq!(geometry.cell_at(pos2(108.0, 58.0)), Some((0, 0)));
        assert_eq!(geometry.cell_at(pos2(116.0, 78.0)), Some((1, 1)));
        // The padding gutter and everything outside map to no cell.
        assert_eq!(geometry.cell_at(pos2(102.0, 60.0)), None);
        assert_eq!(geometry.cell_at(pos2(300.0, 60.0)), None);
        // Negative padding is clamped, so the cells start at the rect edge.
        let unpadded = GridGeometry {
            padding: -4.0,
            ..geometry
        };
        assert_eq!(unpadded.cell_at(pos2(104.0, 54.0)), Some((0, 0)));
    }

    #[test]
    fn motion_reports_do_not_count_as_user_action() {
        // A motion-only frame writes only a hover report, so `input_sent` is
        // false: no user action. A wheel notch or press sets it and counts.
        assert!(!counts_as_user_action(false, false));
        assert!(counts_as_user_action(true, false));
        assert!(!counts_as_user_action(true, true));
        assert!(!counts_as_user_action(false, true));
    }

    #[test]
    fn unfocused_windows_do_not_record_a_motion_want() {
        assert!(recorded_motion(true, true));
        assert!(!recorded_motion(true, false));
        assert!(!recorded_motion(false, true));
        assert!(!recorded_motion(false, false));
    }

    #[test]
    fn ime_shortcut_gate() {
        let chord = |repeat| Event::Key {
            key: Key::C,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: ctrl_shift(),
        };
        let commit = Event::Ime(egui::ImeEvent::Commit("你".to_string()));
        assert!(ime_shortcuts_blocked(false, std::slice::from_ref(&commit)));
        assert!(ime_shortcuts_blocked(true, &[]));
        assert!(!ime_shortcuts_blocked(
            false,
            &[Event::Text("ordinary".to_string())]
        ));

        let bindings = &Config::default().keybindings;
        let mut events = vec![chord(false), chord(true), commit.clone()];
        assert_eq!(
            take_shortcuts(&mut events, bindings, true),
            Some(Vec::new())
        );
        assert_eq!(
            events,
            vec![commit],
            "both chord presses are removed, not the Commit"
        );
        assert!(terminal_input_allowed(false, false, false, false));
    }

    #[test]
    #[allow(deprecated)] // the `Disabled` variant is deprecated but still delivered
    fn ime_preedit_tracks_composition_and_focus() {
        let preedit = |text: &str| {
            [Event::Ime(egui::ImeEvent::Preedit {
                text: text.to_string(),
                active_range_chars: None,
            })]
        };
        assert!(ime_preedit_active(false, &preedit("ni"), true));
        assert!(!ime_preedit_active(true, &preedit(""), true));
        assert!(!ime_preedit_active(
            true,
            &[Event::Ime(egui::ImeEvent::Commit("你".to_string()))],
            true
        ));
        assert!(!ime_preedit_active(
            true,
            &[Event::Ime(egui::ImeEvent::Disabled)],
            true
        ));
        // Focus loss abandons the candidate window without a commit.
        assert!(!ime_preedit_active(true, &[], false));
        // Unrelated events leave the flag alone.
        assert!(ime_preedit_active(
            true,
            &[Event::Text("x".to_string())],
            true
        ));
    }

    #[test]
    fn scheme_is_dark_classifies_black_white_and_grey() {
        assert!(scheme_is_dark(Rgb::new(0, 0, 0)));
        assert!(!scheme_is_dark(Rgb::new(255, 255, 255)));
        // The threshold is inclusive: exactly 128 is still dark.
        assert!(scheme_is_dark(Rgb::new(128, 128, 128)));
        assert!(!scheme_is_dark(Rgb::new(129, 129, 129)));
        // Weighting is green-dominant, so a saturated green reads as light even
        // though two of its channels are zero.
        assert!(!scheme_is_dark(Rgb::new(0, 255, 0)));
        assert!(scheme_is_dark(Rgb::new(0, 0, 255)));
    }

    #[test]
    fn every_builtin_theme_classifies_consistently_with_its_name() {
        for theme in Theme::all() {
            assert_eq!(
                scheme_is_dark(theme.bg),
                !theme.is_light(),
                "{} background {} disagrees with `Theme::is_light`",
                theme.name,
                theme.bg.hex()
            );
        }
    }

    #[test]
    fn scheme_report_is_due_twice_across_a_generation_bump() {
        // First report for a fresh reporter.
        assert!(scheme_report_due(None, 0, true));
        let reported = Some((0, true));
        // Nothing changed: the next frame is a no-op.
        assert!(!scheme_report_due(reported, 0, true));
        // The child disabled and re-enabled DEC 2031 inside one frame, so the
        // generation moved while the scheme did not. The new reporter needs a report.
        assert!(scheme_report_due(reported, 1, true));
        let reported = Some((1, true));
        assert!(!scheme_report_due(reported, 1, true));
        // A theme flip still reports without a generation change.
        assert!(scheme_report_due(reported, 1, false));
        // A bump plus a theme flip still reports.
        assert!(scheme_report_due(Some((1, false)), 2, true));
    }
}
