//! Answers the queries alacritty 0.26 leaves unanswered.
//!
//! The event loop is generic over a [`tty::EventedPty`], so this module wraps the real PTY and
//! scans every chunk read from the child. Replies are written straight to the child through the
//! shared writer; the bytes handed back to the parser are never modified.
//!
//! Matching only happens in the ground state. Bytes inside DCS, OSC, APC, SOS, PM, and
//! bracketed-paste content are output, not input requests. String states end at ESC (and
//! every state aborts on CAN/SUB) exactly like the real parser, so a sequence after the
//! terminator is scanned normally.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::tty::{ChildEvent, EventedPty, EventedReadWrite};
use polling::{Event, PollMode, Poller};

/// XTVERSION request (used by the scanner tests).
#[cfg(test)]
const XTVERSION_QUERY: &[u8] = b"\x1b[>0q";
/// Cell pixel size request (used by the scanner tests).
#[cfg(test)]
const CELL_SIZE_QUERY: &[u8] = b"\x1b[16t";
/// Bracketed-paste end marker, the only content that ends a paste block.
const PASTE_END: &[u8] = b"\x1b[201~";
const ESC: u8 = 0x1b;
/// CAN and SUB abort any control string, exactly like the real parser.
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
/// Payload size the over-budget paste tests use. A paste run stays inert until the
/// real end marker (or CAN/SUB), so its length never changes behaviour; only the
/// bounded marker candidate is tracked.
#[cfg(test)]
const PASTE_BYTE_BUDGET: usize = 1024 * 1024;
/// Parameter bytes kept for one CSI sequence.
const CSI_PARAMS_CAPACITY: usize = 32;
/// Bytes buffered for a possible `ESC [` sequence inside paste content. Only the
/// paste end marker is recognised there; every other byte stays inert paste and
/// produces neither a reply nor a state change.
const PASTE_SEQ_CAPACITY: usize = CSI_PARAMS_CAPACITY + 4;
/// Upper bound on replies retained for a child that is not draining stdin.
const PENDING_REPLY_CAPACITY: usize = 64 * 1024;
/// Upper bound on reply bytes emitted from a single `QueryScanner::feed` call.
/// Stops amplification floods (e.g. repeated `CSI > 0 q`) from filling the pipe.
const MAX_REPLIES_PER_FEED: usize = 4096;
/// A reply that sat unwritten this long is stale. Delivering it when the user finally
/// types would push an `ESC`-prefixed sequence into a TUI that never asked for it then.
const PENDING_REPLY_STALE_AFTER: Duration = Duration::from_secs(2);

/// Pack a cell size into one atomic slot so the reader and `Session::resize` share it.
pub(crate) fn pack_cell_px(cell_px: (u16, u16)) -> u32 {
    u32::from(cell_px.0) | (u32::from(cell_px.1) << 16)
}

/// Inverse of [`pack_cell_px`].
pub(crate) fn unpack_cell_px(packed: u32) -> (u16, u16) {
    (packed as u16, (packed >> 16) as u16)
}

/// Precomputed so answering a query never allocates for the version string.
const XTVERSION_REPLY: &str = concat!("\x1bP>|Illness(", env!("CARGO_PKG_VERSION"), ")\x1b\\");

fn push_xtversion_reply(replies: &mut Vec<u8>) {
    replies.extend_from_slice(XTVERSION_REPLY.as_bytes());
}

fn push_cell_size_reply(replies: &mut Vec<u8>, cell_px: (u16, u16)) {
    // Formatting straight into the coalescing buffer avoids a per-reply `String`.
    let _ = write!(replies, "\x1b[6;{};{}t", cell_px.1, cell_px.0);
}

/// `CSI ? 997 n`: mode 1 is dark, mode 2 is light.
pub(crate) fn color_scheme_report(dark: bool) -> &'static [u8] {
    if dark {
        b"\x1b[?997;1n"
    } else {
        b"\x1b[?997;2n"
    }
}

/// Bytes to write when the colour scheme changes, or `None` when the child never asked for
/// reports (DEC mode 2031 is off).
pub(crate) fn color_scheme_notification(reporting: bool, dark: bool) -> Option<&'static [u8]> {
    reporting.then(|| color_scheme_report(dark))
}

/// Where the incremental byte parser is inside a control sequence.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    /// `ESC` followed by an intermediate byte; ignored until its final byte.
    EscapeIntermediate,
    Csi,
    /// OSC body. BEL terminates it; `ESC` ends the string and starts a new sequence, so
    /// ST (`ESC \\`) closes it and any other `ESC` is parsed normally.
    Osc,
    /// DCS, APC, SOS, or PM body. `ESC` leaves the string, matching the real parser.
    String,
    /// Inside `ESC [ 200 ~ ... ESC [ 201 ~`; every byte is paste content.
    Paste,
}

/// Parameter bytes collected for the current CSI sequence.
#[derive(Clone, Copy)]
struct CsiParams {
    prefix: u8,
    bytes: [u8; CSI_PARAMS_CAPACITY],
    len: usize,
    overflow: bool,
}

impl CsiParams {
    fn reset(&mut self) {
        self.prefix = 0;
        self.len = 0;
        self.overflow = false;
    }

    fn push(&mut self, byte: u8) {
        if self.len < CSI_PARAMS_CAPACITY {
            self.bytes[self.len] = byte;
            self.len += 1;
        } else {
            self.overflow = true;
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Incremental parser for the query sequences.
///
/// It tracks enough of the escape-sequence state to know where queries are legal, so a query
/// printed by the child (inside a log line, a cast, a paste payload, or any string sequence) is
/// treated as output instead of steering input.
pub(crate) struct QueryScanner {
    state: State,
    csi: CsiParams,
    /// Bytes of a possible `ESC [` sequence seen inside paste content.
    paste_seq: [u8; PASTE_SEQ_CAPACITY],
    paste_seq_len: usize,
    color_scheme_reporting: Arc<AtomicBool>,
    /// Bumped on every enable of DEC mode 2031. A new TUI in the same tab re-pushes
    /// `?2031h`, and a child can disable and re-enable inside one chunk; either way
    /// the new reporter still needs its first report.
    color_scheme_generation: Arc<AtomicU32>,
    /// DEC mode 1004 (focus reporting), mirrored atomically so the UI never has
    /// to lock `FairMutex<Term>` on background tabs every frame.
    focus_reporting: Arc<AtomicBool>,
    /// Current theme polarity (`true` = dark) for synchronous `CSI ? 996 n` DSR queries.
    scheme_dark: Arc<AtomicBool>,
}

impl QueryScanner {
    #[cfg(test)]
    pub(crate) fn new(
        color_scheme_reporting: Arc<AtomicBool>,
        color_scheme_generation: Arc<AtomicU32>,
    ) -> Self {
        Self::with_handles(
            color_scheme_reporting,
            color_scheme_generation,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_focus(
        color_scheme_reporting: Arc<AtomicBool>,
        color_scheme_generation: Arc<AtomicU32>,
        focus_reporting: Arc<AtomicBool>,
    ) -> Self {
        Self::with_handles(
            color_scheme_reporting,
            color_scheme_generation,
            focus_reporting,
            Arc::new(AtomicBool::new(true)),
        )
    }

    pub(crate) fn with_handles(
        color_scheme_reporting: Arc<AtomicBool>,
        color_scheme_generation: Arc<AtomicU32>,
        focus_reporting: Arc<AtomicBool>,
        scheme_dark: Arc<AtomicBool>,
    ) -> Self {
        let mut csi = CsiParams {
            prefix: 0,
            bytes: [0; CSI_PARAMS_CAPACITY],
            len: 0,
            overflow: false,
        };
        csi.reset();
        Self {
            state: State::Ground,
            csi,
            paste_seq: [0; PASTE_SEQ_CAPACITY],
            paste_seq_len: 0,
            color_scheme_reporting,
            color_scheme_generation,
            focus_reporting,
            scheme_dark,
        }
    }

    /// Return to the ground state, dropping any partial sequence.
    ///
    /// [`crate::Session::reset_terminal`] calls this, so a scanner that was
    /// mid-sequence or inside a pasted block starts over cleanly. DEC mode 2031 is
    /// cleared too: a TUI killed while reporting would otherwise keep receiving
    /// `CSI ? 997 n` on later theme switches, and a live app re-enables it (bumping
    /// the generation) when it restarts.
    pub(crate) fn reset(&mut self) {
        self.state = State::Ground;
        self.csi.reset();
        self.paste_seq_len = 0;
        self.color_scheme_reporting.store(false, Ordering::Release);
        self.focus_reporting.store(false, Ordering::Release);
    }

    /// Scan `data`, appending any reply bytes to `replies` and recording mode changes.
    pub(crate) fn feed(&mut self, data: &[u8], cell_px: (u16, u16), replies: &mut Vec<u8>) {
        // Plain output cannot change the state, so skip it at memchr speed.
        if self.state == State::Ground && !data.contains(&ESC) {
            return;
        }

        for &byte in data {
            // CAN and SUB abort every state, including paste. Ground ignores them.
            if self.state != State::Ground && matches!(byte, CAN | SUB) {
                self.state = State::Ground;
                self.paste_seq_len = 0;
                continue;
            }
            self.state = match self.state {
                State::Ground => self.ground(byte),
                State::Escape => self.escape(byte),
                State::EscapeIntermediate => {
                    if byte == ESC {
                        State::Escape
                    } else if (0x30..=0x7e).contains(&byte) {
                        State::Ground
                    } else {
                        State::EscapeIntermediate
                    }
                }
                State::Csi => self.csi_byte(byte, cell_px, replies),
                State::Osc => match byte {
                    // The real parser ends an OSC string at ESC; ST then closes it from
                    // `Escape`, and any other ESC starts a fresh sequence.
                    ESC => State::Escape,
                    0x07 => State::Ground,
                    _ => State::Osc,
                },
                State::String => {
                    if byte == ESC {
                        State::Escape
                    } else {
                        State::String
                    }
                }
                State::Paste => self.paste_byte(byte),
            };
        }
    }

    fn ground(&self, byte: u8) -> State {
        if byte == ESC {
            State::Escape
        } else {
            State::Ground
        }
    }

    fn escape(&mut self, byte: u8) -> State {
        match byte {
            b'[' => {
                self.csi.reset();
                State::Csi
            }
            b']' => State::Osc,
            b'P' | b'_' | b'X' | b'^' => State::String,
            // RIS resets every mode, including DEC modes 1004 and 2031.
            b'c' => {
                self.color_scheme_reporting.store(false, Ordering::Release);
                self.focus_reporting.store(false, Ordering::Release);
                State::Ground
            }
            0x20..=0x2f => State::EscapeIntermediate,
            _ => State::Ground,
        }
    }

    fn csi_byte(&mut self, byte: u8, cell_px: (u16, u16), replies: &mut Vec<u8>) -> State {
        match byte {
            ESC => {
                self.csi.reset();
                State::Escape
            }
            0x3c..=0x3f if self.csi.len == 0 && self.csi.prefix == 0 => {
                self.csi.prefix = byte;
                State::Csi
            }
            0x30..=0x3b => {
                self.csi.push(byte);
                State::Csi
            }
            // Intermediates are not part of any query we answer.
            0x20..=0x2f => {
                self.csi.overflow = true;
                State::Csi
            }
            0x40..=0x7e => self.finish_csi(byte, cell_px, replies),
            // A C0 control inside CSI aborts the sequence in practice.
            _ => {
                self.csi.reset();
                State::Ground
            }
        }
    }

    fn finish_csi(&mut self, final_byte: u8, cell_px: (u16, u16), replies: &mut Vec<u8>) -> State {
        let csi = self.csi;
        self.csi.reset();
        if csi.overflow {
            return State::Ground;
        }
        let params = csi.as_slice();

        match (csi.prefix, final_byte) {
            (b'>', b'q') if params.is_empty() || params == b"0" => {
                if replies.len() < MAX_REPLIES_PER_FEED {
                    push_xtversion_reply(replies);
                }
            }
            (0, b't') if params == b"16" => {
                if replies.len() < MAX_REPLIES_PER_FEED {
                    push_cell_size_reply(replies, cell_px);
                }
            }
            (b'?', b'n') if params == b"996" => {
                if replies.len() < MAX_REPLIES_PER_FEED {
                    replies.extend_from_slice(color_scheme_report(
                        self.scheme_dark.load(Ordering::Acquire),
                    ));
                }
            }
            (0, b'~') if params == b"200" => {
                self.paste_seq_len = 0;
                return State::Paste;
            }
            (b'?', b'h' | b'l') => {
                let enabled = final_byte == b'h';
                if params_contain(params, 1004) {
                    self.focus_reporting.store(enabled, Ordering::Release);
                }
                if params_contain(params, 2031) {
                    self.color_scheme_reporting
                        .store(enabled, Ordering::Release);
                    if enabled {
                        // Every enable bumps, even if reporting was already on: a new TUI
                        // in the same tab re-pushes `?2031h`, and the generation must change
                        // so it still receives its first report.
                        self.color_scheme_generation.fetch_add(1, Ordering::AcqRel);
                    }
                }
            }
            _ => {}
        }
        State::Ground
    }

    /// Every byte is paste content, so nothing is answered and no state changes here:
    /// the whole point of the paste run is that its payload is inert. Only the end
    /// marker is recognised. `CSI 16 t`, XTVERSION, and DEC mode 2031 all stay
    /// suppressed until ground state is reached again.
    fn paste_byte(&mut self, byte: u8) -> State {
        // Nothing here records a reply or a mode change: the payload stays inert for
        // any length. Only the bounded 40-byte marker candidate is tracked, and it is
        // never dropped mid-sequence, so a split end marker is always recognised.
        //
        // No candidate sequence in progress: only ESC can start one.
        if self.paste_seq_len == 0 {
            if byte == ESC {
                self.paste_seq[0] = ESC;
                self.paste_seq_len = 1;
            }
            return State::Paste;
        }
        if self.paste_seq_len == 1 {
            if byte == b'[' {
                self.paste_seq[1] = b'[';
                self.paste_seq_len = 2;
            } else {
                self.restart_or_drop_paste_seq(byte);
            }
            return State::Paste;
        }

        // Inside a possible CSI. An ESC restarts the candidate, a final byte ends it.
        if byte == ESC {
            self.paste_seq[0] = ESC;
            self.paste_seq_len = 1;
            return State::Paste;
        }
        if self.paste_seq_len >= PASTE_SEQ_CAPACITY {
            self.paste_seq_len = 0;
            return State::Paste;
        }
        self.paste_seq[self.paste_seq_len] = byte;
        self.paste_seq_len += 1;

        let candidate = &self.paste_seq[..self.paste_seq_len];
        if candidate == PASTE_END {
            self.paste_seq_len = 0;
            return State::Ground;
        }
        if (0x40..=0x7e).contains(&byte) {
            self.paste_seq_len = 0;
        } else if !(0x20..=0x3f).contains(&byte) {
            // Not a CSI at all; no later byte can complete either marker.
            self.paste_seq_len = 0;
        }
        State::Paste
    }

    /// Keep an `ESC` as a fresh candidate, otherwise drop the partial sequence.
    fn restart_or_drop_paste_seq(&mut self, byte: u8) {
        self.paste_seq_len = usize::from(byte == ESC);
        if self.paste_seq_len == 1 {
            self.paste_seq[0] = ESC;
        }
    }
}

/// Whether a `;`-separated parameter list contains `wanted`. Subparameters (`:`) are ignored.
fn params_contain(params: &[u8], wanted: u32) -> bool {
    params.split(|&byte| byte == b';').any(|param| {
        let digits = param.split(|&byte| byte == b':').next().unwrap_or(&[]);
        std::str::from_utf8(digits)
            .ok()
            .and_then(|digits| digits.parse::<u32>().ok())
            == Some(wanted)
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Reader-visible wrapper state, shared with [`crate::Session`] so a reset can clear
/// the scanner and close a reply the child accepted only partly.
pub(crate) struct QueryShared {
    scanner: QueryScanner,
    /// Replies accepted by the scanner but not written in full yet. Kept here so a
    /// short write never truncates an unterminated DCS in the child's stdin.
    pending: Vec<u8>,
    /// When the oldest unwritten byte in [`Self::pending`] was queued. `None` while
    /// nothing is pending. Used to drop replies that went stale during a long idle
    /// instead of delivering them just as the user starts typing.
    pending_since: Option<Instant>,
    /// Whether at least part of `pending` already reached the child. Only then does a
    /// reset have to close an abandoned sequence; bytes the child never read clear
    /// silently.
    partial_written: bool,
    /// A string terminator is owed to the child after a reset abandoned a partly
    /// written reply. It stays owed until the remaining bytes are written, so any
    /// number of resets can never drop the escape that closes the child's DCS.
    abort_owed: bool,
    /// How many bytes of [`STRING_TERMINATOR`] already reached the child.
    abort_written: usize,
}

impl QueryShared {
    #[cfg(test)]
    pub(crate) fn new(
        color_scheme_reporting: Arc<AtomicBool>,
        color_scheme_generation: Arc<AtomicU32>,
    ) -> Self {
        Self::with_focus(
            color_scheme_reporting,
            color_scheme_generation,
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[cfg(test)]
    pub(crate) fn with_focus(
        color_scheme_reporting: Arc<AtomicBool>,
        color_scheme_generation: Arc<AtomicU32>,
        focus_reporting: Arc<AtomicBool>,
    ) -> Self {
        Self::with_handles(
            color_scheme_reporting,
            color_scheme_generation,
            focus_reporting,
            Arc::new(AtomicBool::new(true)),
        )
    }

    pub(crate) fn with_handles(
        color_scheme_reporting: Arc<AtomicBool>,
        color_scheme_generation: Arc<AtomicU32>,
        focus_reporting: Arc<AtomicBool>,
        scheme_dark: Arc<AtomicBool>,
    ) -> Self {
        Self {
            scanner: QueryScanner::with_handles(
                color_scheme_reporting,
                color_scheme_generation,
                focus_reporting,
                scheme_dark,
            ),
            pending: Vec::new(),
            pending_since: None,
            partial_written: false,
            abort_owed: false,
            abort_written: 0,
        }
    }

    /// Drop partial scanner state and unanswered replies.
    ///
    /// A reply that was only partly written is abandoned mid-sequence, so its
    /// remainder is replaced by the string terminator instead of being truncated.
    /// Bytes the child never accepted are cleared without a terminator. The terminator
    /// is tracked by [`Self::abort_owed`], not by matching the pending buffer, so a
    /// later reply queued before it is written cannot make a second reset erase it.
    pub(crate) fn reset(&mut self) {
        self.scanner.reset();
        if self.partial_written {
            self.abort_owed = true;
        }
        self.pending.clear();
        self.pending_since = None;
        self.partial_written = false;
    }

    /// Write queued replies, returning whether later input may follow them.
    fn flush(&mut self, writer: &mut impl Write) -> bool {
        self.drop_stale_pending();
        if self.abort_owed && !self.write_abort(writer) {
            return false;
        }
        if flush_replies(writer, &mut self.pending, &mut self.partial_written) {
            self.pending.clear();
            self.pending_since = None;
            self.abort_owed = true;
            self.abort_written = 0;
            return false;
        }
        if self.pending.is_empty() {
            self.pending_since = None;
        }
        !self.abort_owed && self.pending.is_empty()
    }

    /// Drop a reply that has been waiting longer than [`PENDING_REPLY_STALE_AFTER`].
    ///
    /// A reply short-filled behind a child that stopped reading can sit for a long
    /// idle. Flushing it ahead of the next keystroke would deliver an `ESC`-prefixed
    /// sequence to a TUI that never asked for it at that moment. If part of it already
    /// reached the child, a string terminator stays owed so the child's parser is not
    /// left inside an unterminated sequence.
    fn drop_stale_pending(&mut self) {
        let Some(since) = self.pending_since else {
            return;
        };
        if since.elapsed() < PENDING_REPLY_STALE_AFTER {
            return;
        }
        log::debug!(
            "dropping stale terminal query reply, {} bytes",
            self.pending.len()
        );
        if self.partial_written {
            self.abort_owed = true;
        }
        self.pending.clear();
        self.pending_since = None;
        self.partial_written = false;
    }

    /// Append scanner replies and write what the child accepts right now.
    fn queue(&mut self, writer: &mut impl Write, replies: &[u8]) {
        if replies.is_empty() {
            return;
        }
        if self.pending.len().saturating_add(replies.len()) > PENDING_REPLY_CAPACITY {
            log::debug!(
                "dropping {} bytes of terminal query replies; {} bytes are already pending",
                replies.len(),
                self.pending.len()
            );
            return;
        }
        if self.pending.is_empty() {
            self.pending_since = Some(Instant::now());
        }
        self.pending.extend_from_slice(replies);
        self.flush(writer);
    }

    /// Write the rest of an owed string terminator. Returns whether the whole
    /// terminator reached the child, i.e. whether later replies may follow it.
    fn write_abort(&mut self, writer: &mut impl Write) -> bool {
        while self.abort_written < STRING_TERMINATOR.len() {
            match writer.write(&STRING_TERMINATOR[self.abort_written..]) {
                Ok(0) => return false,
                Ok(written) => {
                    self.abort_written += written.min(STRING_TERMINATOR.len() - self.abort_written);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return false,
                Err(error) => {
                    log::debug!("failed to close an abandoned terminal reply: {error}");
                    self.abort_owed = false;
                    self.abort_written = 0;
                    return true;
                }
            }
        }
        self.abort_owed = false;
        self.abort_written = 0;
        true
    }

    /// Test hook: feed the scanner without a PTY.
    #[cfg(test)]
    pub(crate) fn scan_for_test(&mut self, data: &[u8]) {
        let mut replies = Vec::new();
        self.scanner.feed(data, (8, 16), &mut replies);
    }

    /// Test hook: whether the scanner is back at the start of a sequence.
    #[cfg(test)]
    pub(crate) fn scanner_in_ground(&self) -> bool {
        self.scanner.state == State::Ground
    }

    /// Test hook: replies still waiting for the child to read them.
    #[cfg(test)]
    pub(crate) fn pending_for_test(&self) -> &[u8] {
        &self.pending
    }

    /// Test hook: whether a terminator is still owed to the child.
    #[cfg(test)]
    pub(crate) fn abort_owed_for_test(&self) -> bool {
        self.abort_owed
    }

    /// Test hook: pretend the oldest pending reply was queued `age` ago.
    #[cfg(test)]
    pub(crate) fn backdate_pending_for_test(&mut self, age: Duration) {
        if self.pending_since.is_some() {
            self.pending_since = Instant::now().checked_sub(age).or(self.pending_since);
        }
    }
}

/// Preserve reply order before forwarding one caller-owned input buffer.
fn write_after_replies(
    state: &mut QueryShared,
    writer: &mut impl Write,
    buf: &[u8],
) -> io::Result<usize> {
    if state.flush(writer) {
        writer.write(buf)
    } else {
        Ok(0)
    }
}

/// Queue replies and write what the child accepts right now.
///
/// Kept for the write-path unit tests; production code goes through
/// [`QueryShared::queue`], which also flushes an owed abort terminator first.
///
/// The reader thread must never block or sleep: a child that is not draining stdin
/// keeps the unwritten remainder in `pending`, bounded by [`PENDING_REPLY_CAPACITY`],
/// and the next [`QueryReader::read`] flushes it before reading. Dropping the tail
/// would leave an unterminated DCS in the child's stdin.
#[cfg(test)]
fn queue_replies(
    writer: &mut impl Write,
    pending: &mut Vec<u8>,
    replies: &[u8],
    partial_written: &mut bool,
) {
    if replies.is_empty() {
        return;
    }
    if pending.len().saturating_add(replies.len()) > PENDING_REPLY_CAPACITY {
        log::debug!(
            "dropping {} bytes of terminal query replies; {} bytes are already pending",
            replies.len(),
            pending.len()
        );
        return;
    }
    pending.extend_from_slice(replies);
    flush_replies(writer, pending, partial_written);
}

/// Closes a reply that was abandoned after a partial write, so the child's parser
/// is not left waiting inside an unterminated DCS, APC, or CSI.
const STRING_TERMINATOR: &[u8] = b"\x1b\\";

/// Replace an abandoned reply tail with the string terminator when the child already
/// received part of it.
///
/// A buffer that was never written clears silently: nothing is mid-sequence in the
/// child's parser, so a terminator would be stray input.
fn abort_pending(pending: &mut Vec<u8>, partial_written: bool) {
    if pending.is_empty() {
        return;
    }
    pending.clear();
    if partial_written {
        pending.extend_from_slice(STRING_TERMINATOR);
    }
}

/// Write as much of `pending` as the child accepts, retaining the remainder.
///
/// `partial_written` is set as soon as a write accepts only part of the buffer and
/// cleared once nothing is left, so a later abort knows whether the child is
/// mid-sequence.
/// Returns whether an I/O error abandoned a reply after a partial write.
fn flush_replies(
    writer: &mut impl Write,
    pending: &mut Vec<u8>,
    partial_written: &mut bool,
) -> bool {
    let mut retried = false;
    while !pending.is_empty() {
        match writer.write(pending) {
            Ok(0) => {
                log::debug!(
                    "terminal query replies are not being read; keeping {} bytes",
                    pending.len()
                );
                return false;
            }
            Ok(written) => {
                let written = written.min(pending.len());
                pending.drain(..written);
                if !pending.is_empty() {
                    // Short write: keep the rest for the next read or write instead
                    // of blocking here or truncating the tail of a reply.
                    if written > 0 {
                        *partial_written = true;
                    }
                    log::debug!(
                        "short terminal query reply write; keeping {} bytes",
                        pending.len()
                    );
                    return false;
                }
                *partial_written = false;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                if retried {
                    // Retry once immediately, then keep the bytes for the next read.
                    log::debug!(
                        "terminal query reply write interrupted twice; keeping {} bytes",
                        pending.len()
                    );
                    return false;
                }
                retried = true;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // The pipe is full for now, but the child may drain it later. Keep
                // both the reply tail and partial-write state for the next flush.
                return false;
            }
            Err(error) => {
                log::debug!("failed to answer terminal query: {error}");
                let abandoned_partial = *partial_written;
                abort_pending(pending, *partial_written);
                *partial_written = false;
                return abandoned_partial;
            }
        }
    }
    false
}

/// Reader half: scans each chunk and answers from the shared writer.
pub(crate) struct QueryReader<P: EventedPty> {
    pty: Arc<Mutex<P>>,
    cell_px: Arc<AtomicU32>,
    state: Arc<Mutex<QueryShared>>,
}

impl<P: EventedPty> Read for QueryReader<P> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cell_px = unpack_cell_px(self.cell_px.load(Ordering::Relaxed));
        let mut pty = lock(&self.pty);

        // Replies a short write left behind go out before anything new is read.
        {
            let mut state = lock(&self.state);
            state.flush(pty.writer());
        }

        let read = pty.reader().read(buf)?;

        if read > 0 {
            let mut replies = Vec::new();
            let mut state = lock(&self.state);
            state.scanner.feed(&buf[..read], cell_px, &mut replies);
            state.queue(pty.writer(), &replies);
        }

        Ok(read)
    }
}

/// Writer half: flushes pending replies, then forwards to the same PTY behind its mutex.
pub(crate) struct QueryWriter<P: EventedPty> {
    pty: Arc<Mutex<P>>,
    state: Arc<Mutex<QueryShared>>,
}

impl<P: EventedPty> Write for QueryWriter<P> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut pty = lock(&self.pty);
        // A child that waits for the rest of a reply without writing again would
        // otherwise never get it, and a keystroke would jump ahead of the tail.
        // Fresh replies always precede input; a reply that went stale during an
        // idle is dropped by `flush` instead of arriving with the keystroke.
        let mut state = lock(&self.state);
        write_after_replies(&mut state, pty.writer(), buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut pty = lock(&self.pty);
        {
            let mut state = lock(&self.state);
            if !state.flush(pty.writer()) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "terminal query replies are still pending",
                ));
            }
        }
        pty.writer().flush()
    }
}

/// PTY wrapper that answers terminal queries without forking alacritty.
pub(crate) struct QueryAnsweringPty<P: EventedPty> {
    inner: Arc<Mutex<P>>,
    reader: QueryReader<P>,
    writer: QueryWriter<P>,
    cell_px: Arc<AtomicU32>,
    color_scheme_reporting: Arc<AtomicBool>,
    color_scheme_generation: Arc<AtomicU32>,
    focus_reporting: Arc<AtomicBool>,
    scheme_dark: Arc<AtomicBool>,
    state: Arc<Mutex<QueryShared>>,
}

impl<P: EventedPty> QueryAnsweringPty<P> {
    pub(crate) fn new(inner: P, cell_px: (u16, u16)) -> Self {
        let inner = Arc::new(Mutex::new(inner));
        let cell_px = Arc::new(AtomicU32::new(pack_cell_px(cell_px)));
        let color_scheme_reporting = Arc::new(AtomicBool::new(false));
        let color_scheme_generation = Arc::new(AtomicU32::new(0));
        let focus_reporting = Arc::new(AtomicBool::new(false));
        let scheme_dark = Arc::new(AtomicBool::new(true));
        let state = Arc::new(Mutex::new(QueryShared::with_handles(
            color_scheme_reporting.clone(),
            color_scheme_generation.clone(),
            focus_reporting.clone(),
            scheme_dark.clone(),
        )));

        Self {
            reader: QueryReader {
                pty: inner.clone(),
                cell_px: cell_px.clone(),
                state: state.clone(),
            },
            writer: QueryWriter {
                pty: inner.clone(),
                state: state.clone(),
            },
            inner,
            cell_px,
            color_scheme_reporting,
            color_scheme_generation,
            focus_reporting,
            scheme_dark,
            state,
        }
    }

    /// Handle shared with [`crate::Session`] so `reset_terminal` can clear the
    /// scanner and close a reply the child accepted only partly.
    pub(crate) fn query_state_handle(&self) -> Arc<Mutex<QueryShared>> {
        self.state.clone()
    }

    /// Handle shared with [`crate::Session`] so resizes reach the `CSI 16 t` reply.
    pub(crate) fn cell_px_handle(&self) -> Arc<AtomicU32> {
        self.cell_px.clone()
    }

    /// Handle shared with [`crate::Session`] so it can read DEC mode 2031.
    pub(crate) fn color_scheme_reporting_handle(&self) -> Arc<AtomicBool> {
        self.color_scheme_reporting.clone()
    }

    /// Handle shared with [`crate::Session`] so it can key its report cache on
    /// every off→on transition of DEC mode 2031.
    pub(crate) fn color_scheme_generation_handle(&self) -> Arc<AtomicU32> {
        self.color_scheme_generation.clone()
    }

    /// Handle shared with [`crate::Session`] so focus reporting can be read
    /// without locking `FairMutex<Term>`.
    pub(crate) fn focus_reporting_handle(&self) -> Arc<AtomicBool> {
        self.focus_reporting.clone()
    }

    /// Handle shared with [`crate::Session`] so `CSI ? 996 n` answers with the
    /// current theme polarity.
    pub(crate) fn scheme_dark_handle(&self) -> Arc<AtomicBool> {
        self.scheme_dark.clone()
    }
}

impl<P: EventedPty> EventedReadWrite for QueryAnsweringPty<P> {
    type Reader = QueryReader<P>;
    type Writer = QueryWriter<P>;

    // Forced by the upstream trait: forwarding registration is only as safe as the caller's
    // contract, and the inner PTY lives in the `Arc` owned by this wrapper.
    #[allow(unsafe_code)]
    unsafe fn register(
        &mut self,
        poll: &Arc<Poller>,
        event: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        // SAFETY: the caller guarantees the registered sources outlive the poller; we forward
        // that guarantee unchanged to the inner PTY.
        unsafe { lock(&self.inner).register(poll, event, mode) }
    }

    fn reregister(&mut self, poll: &Arc<Poller>, event: Event, mode: PollMode) -> io::Result<()> {
        lock(&self.inner).reregister(poll, event, mode)
    }

    fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
        lock(&self.inner).deregister(poll)
    }

    fn reader(&mut self) -> &mut Self::Reader {
        &mut self.reader
    }

    fn writer(&mut self) -> &mut Self::Writer {
        &mut self.writer
    }
}

impl<P: EventedPty> EventedPty for QueryAnsweringPty<P> {
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        lock(&self.inner).next_child_event()
    }
}

impl<P: EventedPty + OnResize> OnResize for QueryAnsweringPty<P> {
    fn on_resize(&mut self, window_size: WindowSize) {
        self.cell_px.store(
            pack_cell_px((window_size.cell_width, window_size.cell_height)),
            Ordering::Relaxed,
        );
        lock(&self.inner).on_resize(window_size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_scanner() -> (QueryScanner, Arc<AtomicBool>) {
        let reporting = Arc::new(AtomicBool::new(false));
        (
            QueryScanner::new(reporting.clone(), Arc::new(AtomicU32::new(0))),
            reporting,
        )
    }

    fn new_scanner_with_generation() -> (QueryScanner, Arc<AtomicBool>, Arc<AtomicU32>) {
        let reporting = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU32::new(0));
        (
            QueryScanner::new(reporting.clone(), generation.clone()),
            reporting,
            generation,
        )
    }

    fn new_shared() -> (QueryShared, Arc<AtomicBool>, Arc<AtomicU32>) {
        let reporting = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU32::new(0));
        (
            QueryShared::new(reporting.clone(), generation.clone()),
            reporting,
            generation,
        )
    }

    fn feed(scanner: &mut QueryScanner, chunk: &[u8], cell_px: (u16, u16)) -> Vec<u8> {
        let mut out = Vec::new();
        scanner.feed(chunk, cell_px, &mut out);
        out
    }

    #[test]
    fn answers_xtversion_exactly() {
        let (mut scanner, _reporting) = new_scanner();
        let reply = feed(&mut scanner, XTVERSION_QUERY, (8, 16));
        let expected = format!("\x1bP>|Illness({})\x1b\\", env!("CARGO_PKG_VERSION"));
        assert_eq!(reply, expected.into_bytes());
    }

    #[test]
    fn answers_cell_size_from_current_cell_pixels() {
        let (mut scanner, _reporting) = new_scanner();
        assert_eq!(
            feed(&mut scanner, CELL_SIZE_QUERY, (10, 20)),
            b"\x1b[6;20;10t"
        );
        assert_eq!(feed(&mut scanner, CELL_SIZE_QUERY, (4, 9)), b"\x1b[6;9;4t");
    }

    #[test]
    fn cell_pixel_atomic_updates_reach_the_reply() {
        let cell_px = AtomicU32::new(pack_cell_px((8, 16)));
        let (mut scanner, _reporting) = new_scanner();

        let read = |scanner: &mut QueryScanner| {
            let current = unpack_cell_px(cell_px.load(Ordering::Relaxed));
            feed(scanner, CELL_SIZE_QUERY, current)
        };

        assert_eq!(read(&mut scanner), b"\x1b[6;16;8t");
        cell_px.store(pack_cell_px((12, 24)), Ordering::Relaxed);
        assert_eq!(read(&mut scanner), b"\x1b[6;24;12t");
    }

    #[test]
    fn finds_sequences_split_across_chunks() {
        let (mut scanner, _reporting) = new_scanner();
        let mut out = Vec::new();
        for chunk in [b"\x1b[" as &[u8], b">", b"0", b"q"] {
            out.extend_from_slice(&feed(&mut scanner, chunk, (8, 16)));
        }
        assert_eq!(
            out,
            format!("\x1bP>|Illness({})\x1b\\", env!("CARGO_PKG_VERSION")).into_bytes()
        );

        let (mut scanner, _reporting) = new_scanner();
        let mut out = Vec::new();
        for chunk in [b"\x1b[1" as &[u8], b"6", b"t"] {
            out.extend_from_slice(&feed(&mut scanner, chunk, (8, 16)));
        }
        assert_eq!(out, b"\x1b[6;16;8t");
    }

    #[test]
    fn unrelated_output_produces_no_reply() {
        let (mut scanner, _reporting) = new_scanner();
        assert!(feed(&mut scanner, b"hello, world\r\n", (8, 16)).is_empty());
        // Longer or unrelated numeric variants must not match.
        assert!(feed(&mut scanner, b"\x1b[>10q\x1b[116t\x1b[>1q", (8, 16)).is_empty());
        // A bare prefix stays pending but does not answer.
        assert!(feed(&mut scanner, b"\x1b[>0", (8, 16)).is_empty());
    }

    #[test]
    fn bracketed_paste_delimiters_are_not_queries() {
        let (mut scanner, _reporting) = new_scanner();
        let paste = b"\x1b[200~pasted text\x1b[201~";
        assert!(feed(&mut scanner, paste, (8, 16)).is_empty());
    }

    #[test]
    fn answers_multiple_queries_in_one_chunk() {
        let (mut scanner, _reporting) = new_scanner();
        let reply = feed(&mut scanner, b"a\x1b[16tb\x1b[>0q", (8, 16));
        let expected = format!(
            "\x1b[6;16;8t\x1bP>|Illness({})\x1b\\",
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(reply, expected.into_bytes());
    }

    #[test]
    fn dec_mode_2031_toggles_colour_scheme_reporting() {
        let (mut scanner, reporting) = new_scanner();
        assert!(!reporting.load(Ordering::Acquire));

        assert!(feed(&mut scanner, b"\x1b[?2031h", (8, 16)).is_empty());
        assert!(reporting.load(Ordering::Acquire));

        assert!(feed(&mut scanner, b"\x1b[?2031l", (8, 16)).is_empty());
        assert!(!reporting.load(Ordering::Acquire));
    }

    #[test]
    fn dec_mode_2031_matches_inside_a_parameter_list() {
        let (mut scanner, reporting) = new_scanner();

        assert!(feed(&mut scanner, b"\x1b[?2031;1004h", (8, 16)).is_empty());
        assert!(reporting.load(Ordering::Acquire));

        assert!(feed(&mut scanner, b"\x1b[?1004;2031l", (8, 16)).is_empty());
        assert!(!reporting.load(Ordering::Acquire));

        assert!(feed(&mut scanner, b"\x1b[?1;2031h", (8, 16)).is_empty());
        assert!(reporting.load(Ordering::Acquire));

        // A reset anywhere in the list clears it.
        assert!(feed(&mut scanner, b"\x1b[?1;2031l", (8, 16)).is_empty());
        assert!(!reporting.load(Ordering::Acquire));
    }

    #[test]
    fn dec_mode_2031_is_recognised_across_chunk_boundaries() {
        let (mut scanner, reporting) = new_scanner();
        for chunk in [b"\x1b[?2" as &[u8], b"03", b"1", b"h"] {
            assert!(feed(&mut scanner, chunk, (8, 16)).is_empty());
        }
        assert!(reporting.load(Ordering::Acquire));

        // Every possible split of the reset must also clear the flag.
        for split in 1..b"\x1b[?2031l".len() {
            let (mut scanner, reporting) = new_scanner();
            feed(&mut scanner, b"\x1b[?2031h", (8, 16));
            assert!(reporting.load(Ordering::Acquire));
            let (head, tail) = b"\x1b[?2031l".split_at(split);
            feed(&mut scanner, head, (8, 16));
            feed(&mut scanner, tail, (8, 16));
            assert!(
                !reporting.load(Ordering::Acquire),
                "reset split at {split} was missed"
            );
        }
    }

    #[test]
    fn similar_mode_numbers_do_not_toggle_reporting() {
        let (mut scanner, reporting) = new_scanner();
        for chunk in [
            b"\x1b[?203h" as &[u8],
            b"\x1b[?20311h",
            b"\x1b[?1031h",
            b"\x1b[2031h",
        ] {
            assert!(feed(&mut scanner, chunk, (8, 16)).is_empty());
            assert!(!reporting.load(Ordering::Acquire), "{chunk:?} toggled 2031");
        }
    }

    #[test]
    fn dec_mode_2031_bumps_the_generation_on_every_enable() {
        let (mut scanner, reporting, generation) = new_scanner_with_generation();
        assert_eq!(generation.load(Ordering::Acquire), 0);

        // Enabling bumps; a redundant enable bumps again because a new TUI may have
        // pushed the same no-op mode.
        feed(&mut scanner, b"\x1b[?2031h", (8, 16));
        assert_eq!(generation.load(Ordering::Acquire), 1);
        feed(&mut scanner, b"\x1b[?2031h", (8, 16));
        assert_eq!(generation.load(Ordering::Acquire), 2);

        // Disabling alone is not a transition.
        feed(&mut scanner, b"\x1b[?2031l", (8, 16));
        assert_eq!(generation.load(Ordering::Acquire), 2);
        assert!(!reporting.load(Ordering::Acquire));

        // A disable and enable inside one chunk bumps exactly once for the enable.
        feed(&mut scanner, b"\x1b[?2031l\x1b[?2031h", (8, 16));
        assert_eq!(generation.load(Ordering::Acquire), 3);
        assert!(reporting.load(Ordering::Acquire));
    }

    #[test]
    fn ris_clears_colour_scheme_reporting() {
        let (mut scanner, reporting) = new_scanner();
        feed(&mut scanner, b"\x1b[?2031h", (8, 16));
        assert!(reporting.load(Ordering::Acquire));

        assert!(feed(&mut scanner, b"\x1bc", (8, 16)).is_empty());
        assert!(!reporting.load(Ordering::Acquire));
    }

    #[test]
    fn containers_suppress_matching() {
        let containers: [(&[u8], &[u8]); 5] = [
            (b"\x1bP", b"\x1b\\"),
            (b"\x1b]", b"\x07"),
            (b"\x1b_", b"\x1b\\"),
            (b"\x1bX", b"\x1b\\"),
            (b"\x1b^", b"\x1b\\"),
        ];

        for (open, close) in containers {
            let (mut scanner, reporting) = new_scanner();
            let mut out = feed(&mut scanner, open, (8, 16));
            // Without an ESC these bytes stay inside the container.
            out.extend(feed(&mut scanner, b">0q16t?2031h", (8, 16)));
            out.extend(feed(&mut scanner, close, (8, 16)));

            assert!(out.is_empty(), "{open:?} leaked a reply");
            assert!(!reporting.load(Ordering::Acquire), "{open:?} toggled 2031");
            // Ground-state matching works again once the container closes.
            assert_eq!(
                feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
                b"\x1b[6;16;8t"
            );
        }
    }

    #[test]
    fn osc_accepts_bel_and_st_terminators() {
        for close in [b"\x07" as &[u8], b"\x1b\\"] {
            let (mut scanner, _reporting) = new_scanner();
            let mut out = feed(&mut scanner, b"\x1b]0;title", (8, 16));
            out.extend(feed(&mut scanner, close, (8, 16)));
            assert!(out.is_empty());
            assert_eq!(
                feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
                b"\x1b[6;16;8t"
            );
        }
    }

    #[test]
    fn unterminated_strings_end_at_escape() {
        for open in [b"\x1b]" as &[u8], b"\x1bP", b"\x1b_", b"\x1bX", b"\x1b^"] {
            let (mut scanner, _reporting) = new_scanner();
            let mut out = feed(&mut scanner, open, (8, 16));
            out.extend(feed(&mut scanner, b"0;unterminated", (8, 16)));
            // The real parser ends the string at ESC, so the query is live again.
            out.extend(feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)));
            assert_eq!(out, b"\x1b[6;16;8t", "{open:?} swallowed the query");
        }
    }

    #[test]
    fn can_and_sub_abort_every_string_state() {
        for abort in [CAN, SUB] {
            for open in [b"\x1b]" as &[u8], b"\x1bP", b"\x1b[200~"] {
                let (mut scanner, _reporting) = new_scanner();
                let mut out = feed(&mut scanner, open, (8, 16));
                out.extend(feed(&mut scanner, b"x", (8, 16)));
                out.extend(feed(&mut scanner, &[abort], (8, 16)));
                out.extend(feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)));
                assert_eq!(out, b"\x1b[6;16;8t", "0x{abort:02x} after {open:?}");
            }
        }
    }

    #[test]
    fn stray_paste_marker_suppresses_output_past_the_byte_budget() {
        let (mut scanner, _reporting) = new_scanner();
        assert!(feed(&mut scanner, b"\x1b[200~", (8, 16)).is_empty());
        assert!(
            feed(&mut scanner, &vec![b'x'; PASTE_BYTE_BUDGET], (8, 16)).is_empty(),
            "content inside the budget is paste"
        );
        // Past the budget the run is still paste: a query here must stay silent.
        assert!(feed(&mut scanner, b"x\x1b[16t", (8, 16)).is_empty());
        // Only the real end marker (or CAN/SUB) returns to ground.
        assert!(feed(&mut scanner, b"\x1b[201~", (8, 16)).is_empty());
        assert_eq!(
            feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
            b"\x1b[6;16;8t"
        );
    }

    #[test]
    fn over_budget_paste_never_answers_or_enables_2031() {
        let (mut scanner, reporting, generation) = new_scanner_with_generation();
        assert!(feed(&mut scanner, b"\x1b[200~", (8, 16)).is_empty());

        // 1.2 MiB of payload with a cell-size query and a 2031 enable near the end.
        let mut run = vec![b'x'; PASTE_BYTE_BUDGET + 200 * 1024];
        run.extend_from_slice(b"\x1b[16t\x1b[?2031h");
        assert!(feed(&mut scanner, &run, (8, 16)).is_empty());

        assert!(!reporting.load(Ordering::Acquire), "paste enabled 2031");
        assert_eq!(generation.load(Ordering::Acquire), 0);
        assert!(
            feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)).is_empty(),
            "an over-budget paste re-enabled query answering"
        );

        // The real end marker still returns the scanner to ground.
        assert!(feed(&mut scanner, b"\x1b[201~", (8, 16)).is_empty());
        assert_eq!(
            feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
            b"\x1b[6;16;8t"
        );
    }

    #[test]
    fn over_budget_paste_ends_at_can_or_sub() {
        for abort in [CAN, SUB] {
            let (mut scanner, _reporting) = new_scanner();
            assert!(feed(&mut scanner, b"\x1b[200~", (8, 16)).is_empty());
            assert!(feed(&mut scanner, &vec![b'x'; PASTE_BYTE_BUDGET + 1024], (8, 16)).is_empty());
            assert!(feed(&mut scanner, &[abort], (8, 16)).is_empty());
            assert_eq!(
                feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
                b"\x1b[6;16;8t"
            );
        }
    }

    #[test]
    fn container_content_split_across_reads_is_ignored() {
        let (mut scanner, _reporting) = new_scanner();
        let mut out = feed(&mut scanner, b"\x1bP", (8, 16));
        out.extend(feed(&mut scanner, b">0", (8, 16)));
        out.extend(feed(&mut scanner, b"q16t", (8, 16)));
        out.extend(feed(&mut scanner, b"\x1b", (8, 16)));
        out.extend(feed(&mut scanner, b"\\", (8, 16)));
        assert!(out.is_empty());

        assert_eq!(
            feed(&mut scanner, XTVERSION_QUERY, (8, 16)),
            format!("\x1bP>|Illness({})\x1b\\", env!("CARGO_PKG_VERSION")).into_bytes()
        );
    }

    #[test]
    fn paste_payload_query_produces_no_reply() {
        let (mut scanner, _reporting) = new_scanner();
        assert!(feed(&mut scanner, b"\x1b[200~", (8, 16)).is_empty());
        assert!(feed(&mut scanner, b"\x1b[16t", (8, 16)).is_empty());
        // The end marker may itself be split across reads.
        assert!(feed(&mut scanner, b"\x1b[201", (8, 16)).is_empty());
        assert!(feed(&mut scanner, b"~", (8, 16)).is_empty());

        assert_eq!(
            feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
            b"\x1b[6;16;8t"
        );
    }

    #[test]
    fn paste_content_changes_no_state_and_answers_nothing() {
        let (mut scanner, reporting, generation) = new_scanner_with_generation();
        assert!(feed(&mut scanner, b"\x1b[200~text", (8, 16)).is_empty());

        // Queries stay suppressed inside the paste run.
        assert!(feed(&mut scanner, b"\x1b[16t\x1b[>0q", (8, 16)).is_empty());

        // Paste content must produce no state change, even for a mode sequence that
        // would be honoured in ground state. Nothing about the payload is trusted.
        assert!(feed(&mut scanner, b"\x1b[?2", (8, 16)).is_empty());
        assert!(feed(&mut scanner, b"031h", (8, 16)).is_empty());
        assert!(!reporting.load(Ordering::Acquire));
        assert_eq!(generation.load(Ordering::Acquire), 0);

        // The run still ends at the real end marker and ground matching resumes.
        assert!(feed(&mut scanner, b"\x1b[201~", (8, 16)).is_empty());
        assert_eq!(
            feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
            b"\x1b[6;16;8t"
        );

        // Disabling inside a paste run is ignored too.
        assert!(feed(&mut scanner, b"\x1b[?2031h", (8, 16)).is_empty());
        assert!(reporting.load(Ordering::Acquire));
        assert!(feed(&mut scanner, b"\x1b[200~", (8, 16)).is_empty());
        assert!(feed(&mut scanner, b"\x1b[?2031l", (8, 16)).is_empty());
        assert!(reporting.load(Ordering::Acquire), "paste turned 2031 off");
    }

    #[derive(Default)]
    struct MockWriter {
        /// Bytes accepted per call; `None` accepts everything.
        accept: Option<usize>,
        /// Return `Interrupted` this many times before accepting.
        interrupts: usize,
        /// Return `WouldBlock` this many times before accepting.
        would_blocks: usize,
        calls: usize,
        written: Vec<u8>,
    }

    impl Write for MockWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.interrupts > 0 {
                self.interrupts -= 1;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            if self.would_blocks > 0 {
                self.would_blocks -= 1;
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let accepted = self.accept.unwrap_or(buf.len()).min(buf.len());
            self.written.extend_from_slice(&buf[..accepted]);
            Ok(accepted)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Writer that always reports a broken pipe.
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn short_write_keeps_the_remainder_for_the_next_read() {
        let mut writer = MockWriter {
            accept: Some(2),
            ..MockWriter::default()
        };
        let mut pending = Vec::new();
        let mut partial = false;
        queue_replies(&mut writer, &mut pending, b"reply", &mut partial);
        assert_eq!(writer.written, b"re");
        assert_eq!(pending, b"ply");
        assert_eq!(writer.calls, 1);
        assert!(partial, "a short write reached the child");

        // The next read flushes the remainder instead of writing a new reply first.
        writer.accept = None;
        flush_replies(&mut writer, &mut pending, &mut partial);
        assert_eq!(writer.written, b"reply");
        assert!(pending.is_empty());
        assert!(!partial, "a complete reply needs no abort");
        assert_eq!(writer.calls, 2);
    }

    #[test]
    fn interrupted_write_is_retried_once_immediately() {
        let mut writer = MockWriter {
            interrupts: 1,
            ..MockWriter::default()
        };
        let mut pending = Vec::new();
        let mut partial = false;
        queue_replies(&mut writer, &mut pending, b"reply", &mut partial);
        assert_eq!(writer.written, b"reply");
        assert!(pending.is_empty());
        assert_eq!(writer.calls, 2);
    }

    #[test]
    fn repeated_interrupts_keep_the_remainder() {
        let mut writer = MockWriter {
            interrupts: 2,
            ..MockWriter::default()
        };
        let mut pending = Vec::new();
        let mut partial = false;
        queue_replies(&mut writer, &mut pending, b"reply", &mut partial);
        assert!(writer.written.is_empty());
        assert_eq!(pending, b"reply");
        assert!(!partial, "nothing was written, so nothing is mid-sequence");
        assert_eq!(writer.calls, 2);

        flush_replies(&mut writer, &mut pending, &mut partial);
        assert_eq!(writer.written, b"reply");
        assert!(pending.is_empty());
    }

    #[test]
    fn would_block_keeps_a_partially_written_reply_for_the_next_flush() {
        let (mut state, _reporting, _generation) = new_shared();
        let mut writer = MockWriter {
            accept: Some(1),
            ..MockWriter::default()
        };
        state.queue(&mut writer, b"reply");
        assert_eq!(writer.written, b"r");
        assert_eq!(state.pending_for_test(), b"eply");
        assert!(state.partial_written);

        writer.would_blocks = 1;
        assert!(!state.flush(&mut writer));
        assert_eq!(state.pending_for_test(), b"eply");
        assert!(state.partial_written);
        assert!(!state.abort_owed_for_test());

        writer.accept = None;
        assert!(state.flush(&mut writer));
        assert_eq!(writer.written, b"reply");
        assert!(state.pending_for_test().is_empty());
        assert!(!state.partial_written);
        assert!(!state.abort_owed_for_test());
    }

    #[test]
    fn permanently_full_pipe_keeps_a_bounded_whole_reply() {
        let mut writer = MockWriter {
            accept: Some(0),
            ..MockWriter::default()
        };
        let mut pending = Vec::new();
        let mut partial = false;
        queue_replies(&mut writer, &mut pending, b"reply", &mut partial);
        assert!(writer.written.is_empty(), "no truncated prefix was emitted");
        assert_eq!(pending, b"reply");
        assert!(!partial, "an unread reply was never written");

        // Overflowing the bound drops the new reply, never the retained bytes.
        let chunk = vec![b'x'; 4096];
        for _ in 0..(PENDING_REPLY_CAPACITY / chunk.len() + 4) {
            queue_replies(&mut writer, &mut pending, &chunk, &mut partial);
        }
        assert!(pending.len() <= PENDING_REPLY_CAPACITY);
        assert!(pending.starts_with(b"reply"));
        assert!(writer.written.is_empty());

        // Once the child drains, the retained bytes arrive whole.
        let retained = pending.clone();
        writer.accept = None;
        flush_replies(&mut writer, &mut pending, &mut partial);
        assert!(pending.is_empty());
        assert_eq!(writer.written, retained);
    }

    #[test]
    fn fresh_pending_reply_still_flushes_before_input() {
        let (mut state, _reporting, _generation) = new_shared();
        let mut writer = MockWriter {
            accept: Some(0),
            ..MockWriter::default()
        };
        state.queue(&mut writer, b"\x1b[6;16;8t");
        assert!(writer.written.is_empty(), "nothing was accepted yet");

        // Written well inside the stale window: it goes out ahead of the input that
        // triggered the flush, exactly as before.
        state.backdate_pending_for_test(Duration::from_millis(500));
        writer.accept = None;
        state.flush(&mut writer);
        assert_eq!(writer.written, b"\x1b[6;16;8t");
        assert!(state.pending_for_test().is_empty());
    }

    #[test]
    fn stale_pending_reply_is_dropped_instead_of_flushed() {
        let (mut state, _reporting, _generation) = new_shared();
        let mut writer = MockWriter {
            accept: Some(0),
            ..MockWriter::default()
        };
        state.queue(&mut writer, b"\x1b[6;16;8t");
        state.queue(&mut writer, XTVERSION_REPLY.as_bytes());
        state.backdate_pending_for_test(PENDING_REPLY_STALE_AFTER + Duration::from_secs(600));

        // The child drained in the meantime, but the reply aged out during the idle.
        writer.accept = None;
        state.flush(&mut writer);
        assert!(writer.written.is_empty(), "a stale reply reached the child");
        assert!(state.pending_for_test().is_empty());
        assert!(!state.abort_owed_for_test());

        // The write path still delivers replies queued from now on.
        state.queue(&mut writer, b"fresh");
        assert_eq!(writer.written, b"fresh");
    }

    #[test]
    fn stale_partial_reply_writes_its_terminator_before_input() {
        let (mut state, _reporting, _generation) = new_shared();
        let mut writer = MockWriter {
            accept: Some(2),
            ..MockWriter::default()
        };
        state.queue(&mut writer, XTVERSION_REPLY.as_bytes());
        assert!(state.partial_written);
        state.backdate_pending_for_test(PENDING_REPLY_STALE_AFTER + Duration::from_secs(1));

        writer.accept = None;
        assert!(state.flush(&mut writer));
        assert_eq!(
            writer.written,
            [&XTVERSION_REPLY.as_bytes()[..2], STRING_TERMINATOR].concat()
        );
        assert!(!state.abort_owed_for_test());
        assert!(state.pending_for_test().is_empty());
    }

    #[test]
    fn retained_reply_blocks_following_input_until_it_is_written() {
        let (mut state, _reporting, _generation) = new_shared();
        let mut writer = MockWriter {
            accept: Some(2),
            ..MockWriter::default()
        };
        state.queue(&mut writer, XTVERSION_REPLY.as_bytes());
        writer.accept = Some(0);

        assert_eq!(
            write_after_replies(&mut state, &mut writer, b"input").unwrap(),
            0
        );
        assert_eq!(writer.written, XTVERSION_REPLY.as_bytes()[..2]);

        writer.accept = None;
        assert_eq!(
            write_after_replies(&mut state, &mut writer, b"input").unwrap(),
            5
        );
        assert_eq!(
            writer.written,
            [XTVERSION_REPLY.as_bytes(), b"input"].concat()
        );
    }

    #[test]
    fn bounded_pending_buffer_is_unchanged_by_staleness_tracking() {
        let (mut state, _reporting, _generation) = new_shared();
        let mut writer = MockWriter {
            accept: Some(0),
            ..MockWriter::default()
        };
        let chunk = vec![b'x'; 4096];
        for _ in 0..(PENDING_REPLY_CAPACITY / chunk.len() + 4) {
            state.queue(&mut writer, &chunk);
        }
        assert!(state.pending_for_test().len() <= PENDING_REPLY_CAPACITY);
        assert!(writer.written.is_empty());
    }

    #[test]
    fn over_budget_paste_end_marker_straddling_the_budget_returns_to_ground() {
        let (mut scanner, _reporting) = new_scanner();
        assert!(feed(&mut scanner, b"\x1b[200~", (8, 16)).is_empty());

        // A 1.2 MiB payload whose `ESC [ 201 ~` starts two bytes before the byte
        // budget and ends two bytes after it. The candidate counter is small and
        // survives the boundary, so the marker is still recognised.
        let mut run = vec![b'x'; PASTE_BYTE_BUDGET - 2];
        run.extend_from_slice(b"\x1b[201~");
        run.extend_from_slice(&vec![b'x'; 200 * 1024]);
        assert!(feed(&mut scanner, &run, (8, 16)).is_empty());

        assert!(
            scanner.state == State::Ground,
            "the straddling end marker was lost and the scanner is still paste"
        );
        assert_eq!(
            feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
            b"\x1b[6;16;8t"
        );
    }

    #[test]
    fn two_resets_leave_the_abort_owed_until_it_is_written() {
        let (mut state, _reporting, _generation) = new_shared();
        state.pending.extend_from_slice(b"\x1bP>|Illness");
        state.partial_written = true;

        state.reset();
        assert!(state.abort_owed_for_test());
        assert!(state.pending_for_test().is_empty());

        // A second reset must deliver the abort it already owes, not erase it.
        state.reset();
        assert!(
            state.abort_owed_for_test(),
            "the abandoned DCS terminator was dropped"
        );
    }

    #[test]
    fn reset_preserves_an_owed_terminator_when_a_later_reply_is_queued() {
        let (mut state, _reporting, _generation) = new_shared();
        state.pending.extend_from_slice(b"\x1bP>|Illness");
        state.partial_written = true;
        state.reset();
        assert!(state.abort_owed_for_test());

        // The child is not draining, so the terminator is still unwritten when a new
        // reply is queued behind it.
        let mut writer = MockWriter {
            accept: Some(0),
            ..MockWriter::default()
        };
        state.queue(&mut writer, b"reply");
        state.reset();
        assert!(
            state.abort_owed_for_test(),
            "a second reset erased the owed terminator"
        );
        assert!(state.pending_for_test().is_empty());

        // Once the child drains, the terminator still arrives.
        writer.accept = None;
        state.flush(&mut writer);
        assert_eq!(writer.written, STRING_TERMINATOR);
        assert!(!state.abort_owed_for_test());
    }

    #[test]
    fn reset_clears_the_scanner_and_aborts_a_partial_reply() {
        let (mut state, reporting, _generation) = new_shared();
        state.scan_for_test(b"\x1b[?2031h\x1b[200~");
        assert!(reporting.load(Ordering::Acquire));
        assert!(!state.scanner_in_ground(), "scanner is inside a paste run");

        state.pending.extend_from_slice(b"\x1bP>|Illness");
        state.partial_written = true;
        assert!(!state.pending_for_test().is_empty());

        state.reset();

        assert!(state.scanner_in_ground());
        // DEC 2031 is cleared so a killed TUI stops receiving theme reports.
        assert!(!reporting.load(Ordering::Acquire));
        // The truncated DCS is closed rather than left unterminated in the child.
        assert!(state.abort_owed_for_test());
        assert!(!state.partial_written);
    }

    #[test]
    fn reset_clears_an_unwritten_reply_without_a_terminator() {
        let (mut state, _reporting, _generation) = new_shared();
        // Queued by the scanner but never accepted by the child.
        state.pending.extend_from_slice(b"\x1bP>|Illness");
        assert!(!state.partial_written);

        state.reset();

        assert!(
            state.pending_for_test().is_empty(),
            "a reply the child never read must clear silently"
        );
    }

    #[test]
    fn reset_leaves_nothing_pending_when_no_reply_was_queued() {
        let (mut state, _reporting, _generation) = new_shared();
        state.reset();
        assert!(state.pending_for_test().is_empty());
    }

    #[test]
    fn io_error_aborts_a_partial_reply_instead_of_truncating_it() {
        let mut writer = FailingWriter;
        let mut pending = b"\x1bP>|Illness".to_vec();
        let mut partial = true;
        flush_replies(&mut writer, &mut pending, &mut partial);
        assert_eq!(pending, STRING_TERMINATOR);
        assert!(!partial);
    }

    #[test]
    fn io_error_on_an_unwritten_reply_clears_it_silently() {
        let mut writer = FailingWriter;
        let mut pending = b"\x1bP>|Illness".to_vec();
        let mut partial = false;
        flush_replies(&mut writer, &mut pending, &mut partial);
        assert!(
            pending.is_empty(),
            "no terminator for bytes the child never saw"
        );
    }

    #[test]
    fn io_error_abort_is_not_lost_when_pending_ages_out() {
        let (mut state, _reporting, _generation) = new_shared();
        state.pending.extend_from_slice(b"\x1bP>|Illness");
        state.pending_since = Some(Instant::now());
        state.partial_written = true;
        state.flush(&mut FailingWriter);
        assert!(state.abort_owed_for_test());
        assert!(state.pending_for_test().is_empty());

        state.backdate_pending_for_test(PENDING_REPLY_STALE_AFTER + Duration::from_secs(1));
        let mut writer = MockWriter::default();
        state.flush(&mut writer);
        assert_eq!(writer.written, STRING_TERMINATOR);
        assert!(!state.abort_owed_for_test());
    }

    #[test]
    fn interrupted_and_blocked_abort_writes_remain_pending() {
        let (mut state, _reporting, _generation) = new_shared();
        state.abort_owed = true;
        let mut writer = MockWriter {
            accept: Some(1),
            interrupts: 2,
            would_blocks: 1,
            ..MockWriter::default()
        };

        assert!(!state.flush(&mut writer));
        assert!(state.abort_owed_for_test());
        assert_eq!(state.abort_written, 0);
        assert!(writer.written.is_empty());

        writer.accept = None;
        assert!(state.flush(&mut writer));
        assert_eq!(writer.written, STRING_TERMINATOR);
        assert!(!state.abort_owed_for_test());
        assert_eq!(state.abort_written, 0);
    }

    #[test]
    fn colour_scheme_notification_is_silent_when_reporting_is_off() {
        assert_eq!(color_scheme_notification(false, true), None);
        assert_eq!(color_scheme_notification(false, false), None);
    }

    #[test]
    fn colour_scheme_notification_bytes_are_exact() {
        assert_eq!(
            color_scheme_notification(true, true),
            Some(b"\x1b[?997;1n" as &[u8])
        );
        assert_eq!(
            color_scheme_notification(true, false),
            Some(b"\x1b[?997;2n" as &[u8])
        );
    }

    #[test]
    fn focus_reporting_tracks_dec_mode_1004_and_resets() {
        let focus = Arc::new(AtomicBool::new(false));
        let mut scanner = QueryScanner::with_focus(
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(0)),
            focus.clone(),
        );
        let mut replies = Vec::new();
        scanner.feed(b"\x1b[?1004h", (8, 16), &mut replies);
        assert!(focus.load(Ordering::Acquire));
        scanner.feed(b"\x1b[?1004l", (8, 16), &mut replies);
        assert!(!focus.load(Ordering::Acquire));
        scanner.feed(b"\x1b[?1000;1004h", (8, 16), &mut replies);
        assert!(focus.load(Ordering::Acquire));
        scanner.feed(b"\x1bc", (8, 16), &mut replies);
        assert!(!focus.load(Ordering::Acquire));
    }

    #[test]
    fn single_feed_caps_reply_amplification() {
        let mut scanner = QueryScanner::new(
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(0)),
        );
        let flood = XTVERSION_QUERY.repeat(1000);
        let mut replies = Vec::new();
        scanner.feed(&flood, (8, 16), &mut replies);
        assert!(
            replies.len() < MAX_REPLIES_PER_FEED + XTVERSION_REPLY.len(),
            "reply length {} exceeded cap",
            replies.len()
        );
        assert!(!replies.is_empty());
    }

    #[test]
    fn answers_parameterless_xtversion_and_dsr_996() {
        let dark = Arc::new(AtomicBool::new(true));
        let mut scanner = QueryScanner::with_handles(
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            dark.clone(),
        );
        let mut replies = Vec::new();
        scanner.feed(b"\x1b[>q", (8, 16), &mut replies);
        assert_eq!(replies, XTVERSION_REPLY.as_bytes());

        replies.clear();
        scanner.feed(b"\x1b[?996n", (8, 16), &mut replies);
        assert_eq!(replies, b"\x1b[?997;1n");

        dark.store(false, Ordering::Release);
        replies.clear();
        scanner.feed(b"\x1b[?996n", (8, 16), &mut replies);
        assert_eq!(replies, b"\x1b[?997;2n");
    }
}
