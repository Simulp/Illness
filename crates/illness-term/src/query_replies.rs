//! Answers the queries alacritty 0.26 leaves unanswered.
//!
//! The event loop is generic over a [`tty::EventedPty`], so this module wraps the real PTY and
//! scans every chunk read from the child. Replies are written straight to the child through the
//! shared writer; the bytes handed back to the parser are never modified.
//!
//! Matching only happens in the ground state. Bytes inside DCS, OSC, APC, SOS, PM, and
//! bracketed-paste content are output, not input requests, and must never produce a reply.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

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
/// Maximum number of writable attempts before a reply is dropped.
const WRITE_ATTEMPTS: usize = 20;
/// Parameter bytes kept for one CSI sequence.
const CSI_PARAMS_CAPACITY: usize = 32;

/// Pack a cell size into one atomic slot so the reader and `Session::resize` share it.
pub(crate) fn pack_cell_px(cell_px: (u16, u16)) -> u32 {
    u32::from(cell_px.0) | (u32::from(cell_px.1) << 16)
}

/// Inverse of [`pack_cell_px`].
pub(crate) fn unpack_cell_px(packed: u32) -> (u16, u16) {
    (packed as u16, (packed >> 16) as u16)
}

fn xtversion_reply() -> String {
    format!("\x1bP>|Illness({})\x1b\\", env!("CARGO_PKG_VERSION"))
}

fn cell_size_reply(cell_px: (u16, u16)) -> String {
    format!("\x1b[6;{};{}t", cell_px.1, cell_px.0)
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
    Osc,
    /// Saw `ESC` inside an OSC string; `\\` terminates it, another `ESC` keeps waiting.
    OscEscape,
    /// DCS, APC, SOS, or PM body; only ST (`ESC \\`) terminates it.
    String,
    StringEscape,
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
    paste_match: usize,
    color_scheme_reporting: Arc<AtomicBool>,
}

impl QueryScanner {
    pub(crate) fn new(color_scheme_reporting: Arc<AtomicBool>) -> Self {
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
            paste_match: 0,
            color_scheme_reporting,
        }
    }

    /// Scan `data`, appending any reply bytes to `emit` and recording mode changes.
    pub(crate) fn feed(&mut self, data: &[u8], cell_px: (u16, u16), mut emit: impl FnMut(&[u8])) {
        for &byte in data {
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
                State::Csi => self.csi_byte(byte, cell_px, &mut emit),
                State::Osc => match byte {
                    ESC => State::OscEscape,
                    0x07 => State::Ground,
                    _ => State::Osc,
                },
                State::OscEscape => match byte {
                    b'\\' => State::Ground,
                    ESC => State::OscEscape,
                    _ => State::Osc,
                },
                State::String => {
                    if byte == ESC {
                        State::StringEscape
                    } else {
                        State::String
                    }
                }
                State::StringEscape => match byte {
                    b'\\' => State::Ground,
                    ESC => State::StringEscape,
                    _ => State::String,
                },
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
            // RIS resets every mode, including DEC mode 2031.
            b'c' => {
                self.color_scheme_reporting.store(false, Ordering::Release);
                State::Ground
            }
            0x20..=0x2f => State::EscapeIntermediate,
            _ => State::Ground,
        }
    }

    fn csi_byte(&mut self, byte: u8, cell_px: (u16, u16), emit: &mut impl FnMut(&[u8])) -> State {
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
            0x40..=0x7e => self.finish_csi(byte, cell_px, emit),
            // A C0 control inside CSI aborts the sequence in practice.
            _ => {
                self.csi.reset();
                State::Ground
            }
        }
    }

    fn finish_csi(
        &mut self,
        final_byte: u8,
        cell_px: (u16, u16),
        emit: &mut impl FnMut(&[u8]),
    ) -> State {
        let csi = self.csi;
        self.csi.reset();
        if csi.overflow {
            return State::Ground;
        }
        let params = csi.as_slice();

        match (csi.prefix, final_byte) {
            (b'>', b'q') if params == b"0" => emit(xtversion_reply().as_bytes()),
            (0, b't') if params == b"16" => emit(cell_size_reply(cell_px).as_bytes()),
            (0, b'~') if params == b"200" => {
                self.paste_match = 0;
                return State::Paste;
            }
            (b'?', b'h' | b'l') if params_contain(params, 2031) => {
                self.color_scheme_reporting
                    .store(final_byte == b'h', Ordering::Release);
            }
            _ => {}
        }
        State::Ground
    }

    fn paste_byte(&mut self, byte: u8) -> State {
        if byte == PASTE_END[self.paste_match] {
            self.paste_match += 1;
            if self.paste_match == PASTE_END.len() {
                self.paste_match = 0;
                return State::Ground;
            }
            State::Paste
        } else {
            self.paste_match = usize::from(byte == ESC);
            State::Paste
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

/// Write one coalesced reply buffer, retrying short writes a bounded number of times.
fn write_replies(writer: &mut impl Write, bytes: &[u8]) {
    let mut remaining = bytes;
    let mut attempts = 0;

    while !remaining.is_empty() && attempts < WRITE_ATTEMPTS {
        attempts += 1;
        match writer.write(remaining) {
            Ok(0) => {}
            Ok(written) => remaining = &remaining[written.min(remaining.len())..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                log::warn!("failed to answer terminal query: {error}");
                return;
            }
        }
        if !remaining.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    if !remaining.is_empty() {
        log::warn!(
            "dropping {} bytes of terminal query replies after {attempts} attempts",
            remaining.len()
        );
    }
}

/// Reader half: scans each chunk and answers from the shared writer.
pub(crate) struct QueryReader<P: EventedPty> {
    pty: Arc<Mutex<P>>,
    cell_px: Arc<AtomicU32>,
    scanner: QueryScanner,
}

impl<P: EventedPty> Read for QueryReader<P> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cell_px = unpack_cell_px(self.cell_px.load(Ordering::Relaxed));
        let mut pty = lock(&self.pty);
        let read = pty.reader().read(buf)?;

        if read > 0 {
            let mut replies = Vec::new();
            self.scanner.feed(&buf[..read], cell_px, |reply| {
                replies.extend_from_slice(reply)
            });
            if !replies.is_empty() {
                write_replies(pty.writer(), &replies);
            }
        }

        Ok(read)
    }
}

/// Writer half: forwards to the same PTY behind its mutex.
pub(crate) struct QueryWriter<P: EventedPty> {
    pty: Arc<Mutex<P>>,
}

impl<P: EventedPty> Write for QueryWriter<P> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        lock(&self.pty).writer().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        lock(&self.pty).writer().flush()
    }
}

/// PTY wrapper that answers terminal queries without forking alacritty.
pub(crate) struct QueryAnsweringPty<P: EventedPty> {
    inner: Arc<Mutex<P>>,
    reader: QueryReader<P>,
    writer: QueryWriter<P>,
    cell_px: Arc<AtomicU32>,
    color_scheme_reporting: Arc<AtomicBool>,
}

impl<P: EventedPty> QueryAnsweringPty<P> {
    pub(crate) fn new(inner: P, cell_px: (u16, u16)) -> Self {
        let inner = Arc::new(Mutex::new(inner));
        let cell_px = Arc::new(AtomicU32::new(pack_cell_px(cell_px)));
        let color_scheme_reporting = Arc::new(AtomicBool::new(false));

        Self {
            reader: QueryReader {
                pty: inner.clone(),
                cell_px: cell_px.clone(),
                scanner: QueryScanner::new(color_scheme_reporting.clone()),
            },
            writer: QueryWriter { pty: inner.clone() },
            inner,
            cell_px,
            color_scheme_reporting,
        }
    }

    /// Handle shared with [`crate::Session`] so resizes reach the `CSI 16 t` reply.
    pub(crate) fn cell_px_handle(&self) -> Arc<AtomicU32> {
        self.cell_px.clone()
    }

    /// Handle shared with [`crate::Session`] so it can read DEC mode 2031.
    pub(crate) fn color_scheme_reporting_handle(&self) -> Arc<AtomicBool> {
        self.color_scheme_reporting.clone()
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
        (QueryScanner::new(reporting.clone()), reporting)
    }

    fn feed(scanner: &mut QueryScanner, chunk: &[u8], cell_px: (u16, u16)) -> Vec<u8> {
        let mut out = Vec::new();
        scanner.feed(chunk, cell_px, |reply| out.extend_from_slice(reply));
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
            out.extend(feed(&mut scanner, b"\x1b[>0q", (8, 16)));
            out.extend(feed(&mut scanner, b"\x1b[16t\x1b[?2031h", (8, 16)));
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
            let mut out = feed(&mut scanner, b"\x1b]0;\x1b[16t", (8, 16));
            out.extend(feed(&mut scanner, close, (8, 16)));
            assert!(out.is_empty());
            assert_eq!(
                feed(&mut scanner, CELL_SIZE_QUERY, (8, 16)),
                b"\x1b[6;16;8t"
            );
        }
    }

    #[test]
    fn query_split_inside_a_container_is_still_ignored() {
        let (mut scanner, _reporting) = new_scanner();
        let mut out = feed(&mut scanner, b"\x1bP", (8, 16));
        out.extend(feed(&mut scanner, b"\x1b[", (8, 16)));
        out.extend(feed(&mut scanner, b">0q\x1b[16t", (8, 16)));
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

    #[derive(Default)]
    struct MockWriter {
        zeroes: usize,
        always_zero: bool,
        written: Vec<u8>,
    }

    impl Write for MockWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.always_zero {
                return Ok(0);
            }
            if self.zeroes > 0 {
                self.zeroes -= 1;
                return Ok(0);
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn reply_survives_short_writes() {
        let mut writer = MockWriter {
            zeroes: 2,
            ..MockWriter::default()
        };
        write_replies(&mut writer, b"reply");
        assert_eq!(writer.written, b"reply");
    }

    #[test]
    fn permanently_full_writer_drops_after_bounded_retries() {
        let mut writer = MockWriter {
            always_zero: true,
            ..MockWriter::default()
        };
        write_replies(&mut writer, b"reply");
        assert!(writer.written.is_empty());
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
}
