use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Flags;
use regex::{Regex, RegexBuilder};

use crate::snapshot::{CellFlags, Snapshot};

/// A compiled terminal search. Literal queries are escaped before compilation.
#[derive(Debug, Clone)]
pub struct SearchSpec {
    regex: Regex,
}

impl SearchSpec {
    pub fn new(query: &str, case_sensitive: bool, regex: bool) -> Result<Self, String> {
        let pattern = if regex {
            query.to_owned()
        } else {
            regex::escape(query)
        };
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self { regex })
    }
}

/// A point in the terminal's full-grid coordinate space.
///
/// Line zero is the oldest retained document row; these are not viewport rows
/// or Alacritty's history-relative raw lines. The private generation prevents
/// an anchor from being reused after a column-changing reflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SearchAnchor {
    pub line: i32,
    pub column: usize,
    pub(crate) reflow: u64,
}

impl SearchAnchor {
    fn new(line: i32, column: usize, reflow: u64) -> Self {
        Self {
            line,
            column,
            reflow,
        }
    }
}

/// A half-open match in full-grid coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SearchHit {
    pub start: SearchAnchor,
    pub end: SearchAnchor,
}

/// A half-open cell range on one visible row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellSpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

#[derive(Debug, Clone, Copy)]
struct Glyph {
    byte_start: usize,
    start: SearchAnchor,
    end: SearchAnchor,
    painted: bool,
}

/// Searchable UTF-8 text and the cell geometry of every character boundary.
#[derive(Default)]
struct Document {
    text: String,
    glyphs: Vec<Glyph>,
}

impl Document {
    fn clear(&mut self) {
        self.text.clear();
        self.glyphs.clear();
    }

    fn push(&mut self, ch: char, combining: &[char], start: SearchAnchor, end: SearchAnchor) {
        self.push_char(ch, start, end, true);
        for &mark in combining {
            self.push_char(mark, start, end, false);
        }
    }

    fn push_char(&mut self, ch: char, start: SearchAnchor, end: SearchAnchor, painted: bool) {
        let byte_start = self.text.len();
        self.text.push(ch);
        self.glyphs.push(Glyph {
            byte_start,
            start,
            end,
            painted,
        });
    }

    fn glyph_index(&self, byte: usize) -> Option<usize> {
        self.glyphs
            .binary_search_by_key(&byte, |glyph| glyph.byte_start)
            .ok()
    }

    fn for_each_hit(&self, search: &SearchSpec, mut visit: impl FnMut(SearchHit)) {
        for matched in search.regex.find_iter(&self.text) {
            if matched.is_empty() {
                continue;
            }
            let Some(start) = self.glyph_index(matched.start()) else {
                continue;
            };
            let end = if matched.end() == self.text.len() {
                self.glyphs.len()
            } else if let Some(end) = self.glyph_index(matched.end()) {
                end
            } else {
                continue;
            };
            if !self.glyphs[start..end].iter().any(|glyph| glyph.painted) {
                continue;
            }
            let Some(last) = end.checked_sub(1) else {
                continue;
            };
            let hit = SearchHit {
                start: self.glyphs[start].start,
                end: self.glyphs[last].end,
            };
            // Geometry clamping must not produce an unpaintable cell range.
            if hit.start.line == hit.end.line && hit.start.column == hit.end.column {
                continue;
            }
            visit(hit);
        }
    }
}

fn extend_visible_spans(
    spans: &mut Vec<CellSpan>,
    document: &Document,
    search: &SearchSpec,
    rows: usize,
    cols: usize,
) {
    document.for_each_hit(search, |hit| {
        let start_row = hit.start.line.max(0) as usize;
        let end_row = hit.end.line.max(0) as usize;
        for row in start_row..=end_row {
            if row >= rows {
                break;
            }
            let start_col = if row == start_row {
                hit.start.column
            } else {
                0
            };
            let end_col = if row == end_row { hit.end.column } else { cols };
            if start_col < end_col {
                spans.push(CellSpan {
                    row,
                    start_col,
                    end_col: end_col.min(cols),
                });
            }
        }
    });
}

/// Find every nonempty match in the viewport, excluding wide-character spacer text.
pub fn find_visible_matches(snapshot: &Snapshot, search: &SearchSpec) -> Vec<CellSpan> {
    if snapshot.cols == 0 || snapshot.rows == 0 {
        return Vec::new();
    }

    let mut spans = Vec::new();
    let mut document = Document::default();
    for row in 0..snapshot.rows {
        if row > 0 {
            let wrapped = snapshot
                .cell(snapshot.cols - 1, row - 1)
                .is_some_and(|cell| cell.flags.contains(CellFlags::WRAPLINE));
            if !wrapped {
                extend_visible_spans(&mut spans, &document, search, snapshot.rows, snapshot.cols);
                document.clear();
            }
        }
        for col in 0..snapshot.cols {
            let Some(cell) = snapshot.cell(col, row) else {
                continue;
            };
            if cell
                .flags
                .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let width = if cell.flags.contains(CellFlags::WIDE_CHAR) {
                2
            } else {
                1
            };
            document.push(
                cell.ch,
                snapshot.zero_width(cell),
                SearchAnchor::new(row as i32, col, 0),
                SearchAnchor::new(row as i32, (col + width).min(snapshot.cols), 0),
            );
        }
    }
    extend_visible_spans(&mut spans, &document, search, snapshot.rows, snapshot.cols);
    spans
}

/// Result of a full-grid search navigation, including 1-based position and total count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchSummary {
    pub hit: Option<SearchHit>,
    /// 1-based match index when `hit` is `Some`, or `0` when there are no matches.
    pub index: usize,
    /// Total non-overlapping matches across the entire scrollback and viewport.
    pub total: usize,
}

/// Find full-grid matches in document order, joining only Alacritty-wrapped rows.
pub(crate) fn find_term_matches<T>(
    term: &Term<T>,
    search: &SearchSpec,
    reflow: u64,
) -> Vec<SearchHit> {
    let cols = term.columns();
    if cols == 0 {
        return Vec::new();
    }

    let grid = term.grid();
    let history_offset = i32::try_from(term.history_size()).unwrap_or(i32::MAX);
    let mut matches = Vec::new();
    let mut document = Document::default();
    for line in term.topmost_line().0..=term.bottommost_line().0 {
        let document_line = line.saturating_add(history_offset);
        for col in 0..cols {
            let point = Point::new(Line(line), Column(col));
            let cell = &grid[point];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            document.push(
                cell.c,
                cell.zerowidth().unwrap_or(&[]),
                SearchAnchor::new(document_line, col, reflow),
                SearchAnchor::new(document_line, (col + width).min(cols), reflow),
            );
        }
        let last = Point::new(Line(line), Column(cols - 1));
        if !grid[last].flags.contains(Flags::WRAPLINE) {
            document.for_each_hit(search, |hit| matches.push(hit));
            document.clear();
        }
    }
    document.for_each_hit(search, |hit| matches.push(hit));
    matches
}

/// Count full-grid matches without allocating a `Vec<SearchHit>`.
pub(crate) fn count_term_matches<T>(term: &Term<T>, search: &SearchSpec) -> usize {
    let cols = term.columns();
    if cols == 0 {
        return 0;
    }

    let grid = term.grid();
    let mut count = 0usize;
    let mut document = Document::default();
    for line in term.topmost_line().0..=term.bottommost_line().0 {
        for col in 0..cols {
            let point = Point::new(Line(line), Column(col));
            let cell = &grid[point];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            document.push(
                cell.c,
                cell.zerowidth().unwrap_or(&[]),
                SearchAnchor::new(0, col, 0),
                SearchAnchor::new(0, (col + width).min(cols), 0),
            );
        }
        let last = Point::new(Line(line), Column(cols - 1));
        if !grid[last].flags.contains(Flags::WRAPLINE) {
            document.for_each_hit(search, |_| count += 1);
            document.clear();
        }
    }
    document.for_each_hit(search, |_| count += 1);
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_a_document_keeps_text_and_glyph_capacity() {
        let mut document = Document::default();
        let start = SearchAnchor::new(0, 0, 0);
        let end = SearchAnchor::new(0, 2, 0);
        document.push('é', &['\u{301}'], start, end);
        let text_capacity = document.text.capacity();
        let glyph_capacity = document.glyphs.capacity();

        document.clear();

        assert!(document.text.is_empty());
        assert!(document.glyphs.is_empty());
        assert_eq!(document.text.capacity(), text_capacity);
        assert_eq!(document.glyphs.capacity(), glyph_capacity);
    }
}
