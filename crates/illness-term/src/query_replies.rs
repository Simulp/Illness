//! Answers the queries alacritty 0.26 leaves unanswered.
//!
//! The event loop is generic over a [`tty::EventedPty`], so this module wraps the real PTY and
//! scans every chunk read from the child. Replies are written straight to the child through the
//! shared writer; the bytes handed back to the parser are never modified.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::tty::{ChildEvent, EventedPty, EventedReadWrite};
use polling::{Event, PollMode, Poller};

/// XTVERSION request.
const XTVERSION_QUERY: &[u8] = b"\x1b[>0q";
/// Cell pixel size request.
const CELL_SIZE_QUERY: &[u8] = b"\x1b[16t";
/// DECSET 2031: the child wants `CSI ? 997 n` colour-scheme reports.
const COLOR_SCHEME_SET: &[u8] = b"\x1b[?2031h";
/// DECRST 2031: stop sending colour-scheme reports.
const COLOR_SCHEME_RESET: &[u8] = b"\x1b[?2031l";

/// A sequence the scanner knows how to act on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Query {
    XtVersion,
    CellSize,
    /// DEC mode 2031 was set (`true`) or reset (`false`).
    ColorSchemeReporting(bool),
}

const PATTERNS: [(&[u8], Query); 4] = [
    (XTVERSION_QUERY, Query::XtVersion),
    (CELL_SIZE_QUERY, Query::CellSize),
    (COLOR_SCHEME_SET, Query::ColorSchemeReporting(true)),
    (COLOR_SCHEME_RESET, Query::ColorSchemeReporting(false)),
];
/// Longest pattern, and therefore the carry-over cap.
const MAX_PATTERN: usize = 8;
const ESC: u8 = 0x1b;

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

/// Incremental scanner for the query sequences.
///
/// It keeps up to [`MAX_PATTERN`]` - 1` trailing bytes that could begin a pattern, so a sequence
/// split across two `read()` calls is still answered. Everything else is scanned in place; no
/// allocation happens unless a query actually matches.
pub(crate) struct QueryScanner {
    carry: [u8; MAX_PATTERN - 1],
    carry_len: usize,
    color_scheme_reporting: Arc<AtomicBool>,
}

impl QueryScanner {
    pub(crate) fn new(color_scheme_reporting: Arc<AtomicBool>) -> Self {
        Self {
            carry: [0; MAX_PATTERN - 1],
            carry_len: 0,
            color_scheme_reporting,
        }
    }

    /// Scan `data`, appending any reply bytes to `emit` and recording mode changes.
    pub(crate) fn feed(&mut self, data: &[u8], cell_px: (u16, u16), mut emit: impl FnMut(&[u8])) {
        let carry_len = self.carry_len;
        let total = carry_len + data.len();
        let mut cursor = 0;

        while cursor < total {
            let Some(esc) = self.next_escape(cursor, data) else {
                break;
            };

            if let Some((pattern, query)) = self.match_at(esc, data, total) {
                match query {
                    Query::XtVersion => emit(xtversion_reply().as_bytes()),
                    Query::CellSize => emit(cell_size_reply(cell_px).as_bytes()),
                    Query::ColorSchemeReporting(enabled) => {
                        self.color_scheme_reporting
                            .store(enabled, Ordering::Release);
                    }
                }
                cursor = esc + pattern.len();
            } else {
                cursor = esc + 1;
            }
        }

        self.update_carry(data);
    }

    /// Combined byte at `index`: the carry first, then this read's bytes.
    fn byte(&self, carry_len: usize, data: &[u8], index: usize) -> u8 {
        if index < carry_len {
            self.carry[index]
        } else {
            data[index - carry_len]
        }
    }

    /// First `ESC` at or after `cursor`, across the carry and the new data.
    fn next_escape(&self, cursor: usize, data: &[u8]) -> Option<usize> {
        let carry_len = self.carry_len;
        if cursor < carry_len {
            self.carry[cursor..carry_len]
                .iter()
                .position(|&byte| byte == ESC)
                .map(|offset| cursor + offset)
                .or_else(|| {
                    data.iter()
                        .position(|&byte| byte == ESC)
                        .map(|offset| carry_len + offset)
                })
        } else {
            data[cursor - carry_len..]
                .iter()
                .position(|&byte| byte == ESC)
                .map(|offset| cursor + offset)
        }
    }

    fn match_at(&self, start: usize, data: &[u8], total: usize) -> Option<(&'static [u8], Query)> {
        PATTERNS.iter().copied().find(|(pattern, _)| {
            start + pattern.len() <= total
                && pattern.iter().enumerate().all(|(offset, &expected)| {
                    self.byte(self.carry_len, data, start + offset) == expected
                })
        })
    }

    /// Keep the longest suffix (shorter than any full pattern) that prefixes a pattern.
    fn update_carry(&mut self, data: &[u8]) {
        let carry_len = self.carry_len;
        let total = carry_len + data.len();
        let max = (MAX_PATTERN - 1).min(total);

        let mut keep = 0;
        for len in (1..=max).rev() {
            let suffix = total - len;
            let is_prefix = PATTERNS.iter().any(|(pattern, _)| {
                pattern.len() > len
                    && (0..len).all(|offset| {
                        self.byte(carry_len, data, suffix + offset) == pattern[offset]
                    })
            });
            if is_prefix {
                keep = len;
                break;
            }
        }

        for offset in 0..keep {
            let byte = self.byte(carry_len, data, total - keep + offset);
            self.carry[offset] = byte;
        }
        self.carry_len = keep;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
            self.scanner.feed(&buf[..read], cell_px, |reply| {
                let writer = pty.writer();
                if let Err(error) = writer.write_all(reply).and_then(|()| writer.flush()) {
                    // Query replies are best-effort; a full pipe must not stop the event loop.
                    log::debug!("failed to answer terminal query: {error}");
                }
            });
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
    fn dec_mode_2031_is_recognised_across_chunk_boundaries() {
        let (mut scanner, reporting) = new_scanner();
        for chunk in [b"\x1b[?2" as &[u8], b"03", b"1", b"h"] {
            assert!(feed(&mut scanner, chunk, (8, 16)).is_empty());
        }
        assert!(reporting.load(Ordering::Acquire));

        // Every possible split of the reset must also clear the flag.
        for split in 1..COLOR_SCHEME_RESET.len() {
            let (mut scanner, reporting) = new_scanner();
            feed(&mut scanner, COLOR_SCHEME_SET, (8, 16));
            assert!(reporting.load(Ordering::Acquire));
            let (head, tail) = COLOR_SCHEME_RESET.split_at(split);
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
            b"\x1b[?2031;2h",
            b"\x1b[2031h",
        ] {
            assert!(feed(&mut scanner, chunk, (8, 16)).is_empty());
            assert!(!reporting.load(Ordering::Acquire), "{chunk:?} toggled 2031");
        }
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
