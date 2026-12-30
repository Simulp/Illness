//! Software compositor for the terminal grid.
//!
//! The whole terminal surface (backgrounds, selection, search highlights,
//! text, decorations, and cursor) is composed at physical-pixel resolution
//! into one premultiplied RGBA image. Mask glyphs contribute one grayscale
//! coverage byte per pixel, so every channel blends by the same amount and
//! light-on-dark text has no chroma fringing. Color glyphs (emoji) keep their
//! own premultiplied RGBA.
//!
//! After composition the image is premultiplied by a uniform material alpha
//! (Mica/Acrylic), which lets the window backdrop show through.

use std::hash::{Hash, Hasher};

use egui::{Color32, ColorImage, Rect};
use illness_core::{CursorKind, Material, Theme};
use illness_term::Snapshot;
use illness_term::snapshot::CellFlags;

use crate::design::{self, Tokens};
use crate::glyph::{GlyphAtlas, SoftGlyph};
use crate::terminal::{SearchState, cell_colors, dim, glyph_style, selection_ranges};

/// Refuse allocations that would exceed common GPU texture limits; the
/// caller falls back to the mesh path.
const MAX_SURFACE_DIMENSION: f32 = 8_192.0;
const MAX_SURFACE_PIXELS: usize = 36_000_000;
/// Alpha used for search highlights, matching every render path.
pub(crate) const SEARCH_ALPHA: u8 = 96;
/// Stronger accent for the active hit without introducing another theme token.
pub(crate) const ACTIVE_SEARCH_ALPHA: u8 = 160;

/// Everything needed to render or fingerprint one terminal surface.
#[derive(Clone, Copy)]
pub struct SurfaceSpec<'a> {
    pub cols: usize,
    pub rows: usize,
    /// Full terminal rectangle, in logical points, including padding.
    pub rect: Rect,
    pub ppp: f32,
    pub padding: f32,
    pub material: Material,
    pub show_cursor: bool,
    pub search: Option<&'a SearchState>,
    /// Paint glyph pixels. `false` keeps backgrounds, decorations, and the
    /// cursor fill so a GPU pass can draw the glyph quads on top.
    pub text: bool,
    /// Paint selection, search, and cursor fills. `false` leaves them to the
    /// GPU quad pass, so changes there do not invalidate this surface.
    pub fills: bool,
    pub theme: &'a Theme,
    pub tokens: &'a Tokens,
    pub font_size: f32,
    pub line_height: f32,
}

/// Align a logical rect to the physical pixel grid.
///
/// The compositor works in whole physical pixels. Painting its texture at a
/// fractional physical position would resample it even with `NEAREST`, which
/// softens hinted glyphs, so snap the destination before layout and
/// rendering.
pub fn snap_rect(rect: Rect, ppp: f32) -> Rect {
    if !ppp.is_finite() || ppp <= 0.0 {
        return rect;
    }
    let snap = |value: f32| (value * ppp).round() / ppp;
    Rect::from_min_max(
        egui::pos2(snap(rect.min.x), snap(rect.min.y)),
        egui::pos2(snap(rect.max.x), snap(rect.max.y)),
    )
}

/// Physical pixel size of the surface, or `None` when the rect is unusable.
pub fn surface_size(rect: Rect, ppp: f32) -> Option<[usize; 2]> {
    if !ppp.is_finite() || ppp <= 0.0 || !rect.width().is_finite() || !rect.height().is_finite() {
        return None;
    }
    let width = (rect.width() * ppp).round();
    let height = (rect.height() * ppp).round();
    if width < 1.0
        || height < 1.0
        || width > MAX_SURFACE_DIMENSION
        || height > MAX_SURFACE_DIMENSION
        || width as usize * height as usize > MAX_SURFACE_PIXELS
    {
        return None;
    }
    Some([width as usize, height as usize])
}

/// Composes the complete terminal surface for one frame.
pub fn render_surface(
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
) -> Option<ColorImage> {
    let [width, height] = surface_size(spec.rect, spec.ppp)?;
    if snapshot.cells.is_empty() {
        return None;
    }

    let metrics = atlas.metrics();
    let cell_width = metrics.width_px as i32;
    let cell_height = metrics.height_px as i32;
    if cell_width <= 0 || cell_height <= 0 {
        return None;
    }

    let base = design::color(spec.theme.bg);
    let mut surface = Surface::new(width, height, rgb(base), spec.material == Material::Solid);
    let origin_x = (spec.padding.max(0.0) * spec.ppp).round() as i32;
    let origin_y = origin_x;
    let baseline = (metrics.baseline * spec.ppp).round() as i32;

    paint_backgrounds(
        &mut surface,
        snapshot,
        spec,
        base,
        origin_x,
        origin_y,
        cell_width,
        cell_height,
    );
    if spec.fills {
        paint_selection(
            &mut surface,
            snapshot,
            spec,
            origin_x,
            origin_y,
            cell_width,
            cell_height,
        );
        paint_search(
            &mut surface,
            spec,
            origin_x,
            origin_y,
            cell_width,
            cell_height,
        );
    }
    paint_text(
        &mut surface,
        atlas,
        snapshot,
        spec,
        origin_x,
        origin_y,
        baseline,
        cell_width,
        cell_height,
    );
    if spec.fills && spec.show_cursor {
        paint_cursor(
            &mut surface,
            atlas,
            snapshot,
            spec,
            origin_x,
            origin_y,
            baseline,
            cell_width,
            cell_height,
        );
    }
    Some(surface.finish(design::material_alpha(spec.material)))
}

/// Compact FNV-1a hasher for the per-frame surface fingerprint.
///
/// The std default (SipHash) is tuned for adversarial input. This key is only
/// ever compared against itself in-process, so a fast non-cryptographic hasher
/// is enough. The integer overrides keep every `.hash()` call site unchanged
/// while avoiding the byte-at-a-time path for cell colors and flags.
struct FastHasher(u64);

impl FastHasher {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    const TAG_BYTES: u64 = 0x9e37_79b9_7f4a_7c15;
    const TAG_U8: u64 = 0x517c_c1b7_2722_0a95;
    const TAG_U32: u64 = 0x2545_f491_4f6c_dd1d;
    const TAG_U64: u64 = 0x94d0_49bb_1331_11eb;
    const TAG_USIZE: u64 = 0xd6e8_feb8_6659_fd93;

    fn new() -> Self {
        Self(Self::OFFSET)
    }

    #[inline]
    fn mix(&mut self, value: u64) {
        self.0 = (self.0 ^ value).wrapping_mul(Self::PRIME);
    }

    #[inline]
    fn mix_tagged(&mut self, value: u64, tag: u64) {
        self.mix(value ^ tag);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.mix(u64::from_le_bytes(*chunk));
        }
        if !remainder.is_empty() {
            let mut word = [0u8; 8];
            word[..remainder.len()].copy_from_slice(remainder);
            self.mix(u64::from_le_bytes(word));
        }
        self.mix_tagged(bytes.len() as u64, Self::TAG_BYTES);
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.mix_tagged(u64::from(value), Self::TAG_U8);
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.mix_tagged(u64::from(value), Self::TAG_U32);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.mix_tagged(value, Self::TAG_U64);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.mix_tagged(value as u64, Self::TAG_USIZE);
    }
}

/// Cheap change key for the cached surface.
///
/// Covers every input that changes pixels: cell contents/colors/flags,
/// selection, search, cursor and blink state, theme/tokens, font geometry,
/// material, DPI, and the physical buffer size.
///
/// When `fills` is `false`, selection/search/cursor pixels are drawn by the
/// GPU quad pass and therefore excluded: the soft surface paints no caret, so
/// its blink and position cannot change this layer. Even when `fills` is
/// `true`, the caret fields are hashed only while `show_cursor` is set, since
/// a blink-off frame is pixel-identical to a cursor-less one. (The glyph skip
/// in [`paint_text`] is likewise moot, since production disables `text`
/// together with `fills`.) When `text` is also `false`, glyph characters
/// cannot change this surface, so typing does not force a re-composite of the
/// background layer.
pub fn fingerprint(snapshot: &Snapshot, spec: &SurfaceSpec<'_>) -> u64 {
    let mut hasher = FastHasher::new();

    surface_size(spec.rect, spec.ppp).hash(&mut hasher);
    spec.cols.hash(&mut hasher);
    spec.rows.hash(&mut hasher);
    spec.ppp.to_bits().hash(&mut hasher);
    spec.padding.to_bits().hash(&mut hasher);
    spec.font_size.to_bits().hash(&mut hasher);
    spec.line_height.to_bits().hash(&mut hasher);
    material_tag(spec.material).hash(&mut hasher);
    spec.text.hash(&mut hasher);
    spec.fills.hash(&mut hasher);

    if spec.fills {
        spec.show_cursor.hash(&mut hasher);
        match spec.search {
            Some(search) => {
                true.hash(&mut hasher);
                search.matches.hash(&mut hasher);
                search.active_spans.hash(&mut hasher);
            }
            None => false.hash(&mut hasher),
        }
    }

    for color in [
        spec.theme.bg,
        spec.theme.fg,
        spec.theme.cursor,
        spec.theme.accent,
    ] {
        hash_rgb(&mut hasher, color);
    }
    for color in &spec.theme.ansi {
        hash_rgb(&mut hasher, *color);
    }
    hash_color32(&mut hasher, spec.tokens.selection);
    hash_color32(&mut hasher, spec.tokens.accent);

    // Glyph characters only affect this surface through painted text and
    // search matches. Backgrounds and decorations depend on resolved colors
    // and a small flag subset, so plain output scrolling does not re-composite
    // the layer.
    let hashes_glyphs = spec.text || spec.fills;
    let mut soft_flags =
        CellFlags::ALL_UNDERLINES | CellFlags::STRIKEOUT | CellFlags::HIDDEN | CellFlags::WIDE_CHAR;
    if hashes_glyphs {
        soft_flags = soft_flags | CellFlags::BOLD | CellFlags::ITALIC;
    }
    snapshot.cells.len().hash(&mut hasher);
    for cell in &snapshot.cells {
        if hashes_glyphs {
            cell.ch.hash(&mut hasher);
            cell.combining_len.hash(&mut hasher);
            for ch in snapshot.zero_width(cell) {
                ch.hash(&mut hasher);
            }
        }
        // Hash resolved colors, not the enum representation: a default-bg
        // space and an explicitly painted background color produce identical
        // pixels and must not invalidate the surface.
        let (fg, bg) = cell_colors(cell, spec.theme);
        hash_color32(&mut hasher, bg);
        let flags = CellFlags::from_bits_truncate(cell.flags.bits() & soft_flags.bits());
        flags.bits().hash(&mut hasher);
        let decorated = flags.intersects(CellFlags::ALL_UNDERLINES | CellFlags::STRIKEOUT)
            && !flags.contains(CellFlags::HIDDEN);
        if hashes_glyphs || decorated {
            let fg = if cell.flags.contains(CellFlags::DIM) {
                dim(fg)
            } else {
                fg
            };
            hash_color32(&mut hasher, fg);
        }
    }

    if spec.fills {
        snapshot.selection.len().hash(&mut hasher);
        for span in &snapshot.selection {
            span.start.hash(&mut hasher);
            span.end.hash(&mut hasher);
        }

        // The caret is painted only when this surface owns fills and the
        // caret is currently shown. A GPU-owned fill pass or a blink-off
        // frame leaves the cached surface identical.
        if spec.show_cursor {
            snapshot.cursor.col.hash(&mut hasher);
            snapshot.cursor.row.hash(&mut hasher);
            cursor_tag(snapshot.cursor.kind).hash(&mut hasher);
            snapshot.cursor.blinking.hash(&mut hasher);
            snapshot.cursor.visible.hash(&mut hasher);
        }
    }

    hasher.finish()
}

/// Two change keys for the GPU vertex groups, produced in one cell pass.
///
/// The glyph key covers everything that changes a glyph quad: the frame
/// geometry, theme metrics, each cell's character, combining marks, resolved
/// foreground, and the flags that pick a face or decoration. It deliberately
/// excludes every cursor field, so blinking or moving the caret cannot
/// invalidate the glyph stream.
///
/// The overlay key covers the solid quads and the inverted block-caret glyph:
/// selection spans, search matches, the cursor cell/kind/colour, and every
/// cell's wide-char flag (it decides selection and caret widths). Search
/// changes enter through the already projected spans, not raw cell text.
pub(crate) fn group_fingerprints(snapshot: &Snapshot, spec: &SurfaceSpec<'_>) -> (u64, u64) {
    let mut glyph = FastHasher::new();
    let mut overlay = FastHasher::new();
    hash_frame_header(&mut glyph, spec);
    hash_frame_header(&mut overlay, spec);

    // Overlay-only state. Selection and search tints, plus the cursor and
    // accent colours, only ever reach solid quads or the inverted caret glyph,
    // so they stay out of the glyph key.
    hash_rgb(&mut overlay, spec.theme.cursor);
    hash_rgb(&mut overlay, spec.theme.accent);
    spec.show_cursor.hash(&mut overlay);
    match spec.search {
        Some(search) => {
            true.hash(&mut overlay);
            search.matches.hash(&mut overlay);
            search.active_spans.hash(&mut overlay);
        }
        None => false.hash(&mut overlay),
    }
    hash_color32(&mut overlay, spec.tokens.selection);
    hash_color32(&mut overlay, spec.tokens.accent);

    let glyph_flags = CellFlags::ALL_UNDERLINES
        | CellFlags::STRIKEOUT
        | CellFlags::HIDDEN
        | CellFlags::WIDE_CHAR_SPACER
        | CellFlags::LEADING_WIDE_CHAR_SPACER
        | CellFlags::BOLD
        | CellFlags::ITALIC;
    // `selection_ranges` widens a selection's last column over a wide character,
    // so a wide-ness flip must invalidate the overlay quads even when the
    // character and font stay the same. The glyph group is unaffected.
    let overlay_flags = glyph_flags | CellFlags::WIDE_CHAR;

    snapshot.cells.len().hash(&mut glyph);
    for cell in &snapshot.cells {
        cell.ch.hash(&mut glyph);
        cell.combining_len.hash(&mut glyph);
        for ch in snapshot.zero_width(cell) {
            ch.hash(&mut glyph);
        }
        let (fg, bg) = cell_colors(cell, spec.theme);
        hash_color32(&mut glyph, bg);
        let fg = if cell.flags.contains(CellFlags::DIM) {
            dim(fg)
        } else {
            fg
        };
        hash_color32(&mut glyph, fg);
        let flags = CellFlags::from_bits_truncate(cell.flags.bits() & glyph_flags.bits());
        flags.bits().hash(&mut glyph);
        let decorated = flags.intersects(CellFlags::ALL_UNDERLINES | CellFlags::STRIKEOUT)
            && !flags.contains(CellFlags::HIDDEN);
        if decorated {
            cell.flags.contains(CellFlags::WIDE_CHAR).hash(&mut glyph);
        }

        let overlay_bits = CellFlags::from_bits_truncate(cell.flags.bits() & overlay_flags.bits());
        overlay_bits.bits().hash(&mut overlay);
    }

    // Selection and caret quads are always emitted by the GPU quad pass, so
    // they are always part of the overlay key; `spec.fills` only tells the soft
    // surface whether it owns them.
    snapshot.selection.len().hash(&mut overlay);
    for span in &snapshot.selection {
        span.start.hash(&mut overlay);
        span.end.hash(&mut overlay);
    }

    if spec.show_cursor {
        snapshot.cursor.col.hash(&mut overlay);
        snapshot.cursor.row.hash(&mut overlay);
        cursor_tag(snapshot.cursor.kind).hash(&mut overlay);
        snapshot.cursor.blinking.hash(&mut overlay);
        snapshot.cursor.visible.hash(&mut overlay);
    }

    (glyph.finish(), overlay.finish())
}

/// Frame geometry, metrics, material, and the theme colours shared by both GPU
/// vertex groups. The cursor and accent colours live in the overlay hasher:
/// glyph quads only ever use the background, foreground, and ANSI palette.
fn hash_frame_header<H: Hasher>(hasher: &mut H, spec: &SurfaceSpec<'_>) {
    surface_size(spec.rect, spec.ppp).hash(hasher);
    spec.cols.hash(hasher);
    spec.rows.hash(hasher);
    spec.ppp.to_bits().hash(hasher);
    spec.padding.to_bits().hash(hasher);
    spec.font_size.to_bits().hash(hasher);
    spec.line_height.to_bits().hash(hasher);
    material_tag(spec.material).hash(hasher);
    for color in [spec.theme.bg, spec.theme.fg] {
        hash_rgb(hasher, color);
    }
    for color in &spec.theme.ansi {
        hash_rgb(hasher, *color);
    }
}

/// Row bands whose pixels differ between two surfaces of the same size.
///
/// Consecutive dirty rows are merged so one partial texture update covers a
/// block of changed lines instead of one upload per row. A size change always
/// requires a full upload.
pub fn dirty_bands(previous: &ColorImage, next: &ColorImage) -> Vec<(usize, usize)> {
    if previous.size != next.size {
        return vec![(0, next.size[1])];
    }
    let width = next.size[0];
    let mut bands = Vec::new();
    let mut band_start = None;
    for row in 0..next.size[1] {
        let start = row * width;
        let end = start + width;
        let dirty = previous.pixels[start..end] != next.pixels[start..end];
        match (dirty, band_start) {
            (true, None) => band_start = Some(row),
            (false, Some(start)) => {
                bands.push((start, row - start));
                band_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = band_start {
        bands.push((start, next.size[1] - start));
    }
    bands
}

fn material_tag(material: Material) -> u8 {
    match material {
        Material::Solid => 0,
        Material::Mica => 1,
        Material::Acrylic => 2,
    }
}

fn cursor_tag(kind: CursorKind) -> u8 {
    match kind {
        CursorKind::Block => 0,
        CursorKind::Beam => 1,
        CursorKind::Underline => 2,
    }
}

fn hash_rgb<H: Hasher>(hasher: &mut H, color: illness_core::Rgb) {
    color.r.hash(hasher);
    color.g.hash(hasher);
    color.b.hash(hasher);
}

fn hash_color32<H: Hasher>(hasher: &mut H, color: Color32) {
    color.to_array().hash(hasher);
}

fn rgb(color: Color32) -> [u8; 3] {
    [color.r(), color.g(), color.b()]
}

#[allow(clippy::too_many_arguments)]
fn paint_backgrounds(
    surface: &mut Surface,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
    base: Color32,
    origin_x: i32,
    origin_y: i32,
    cell_width: i32,
    cell_height: i32,
) {
    for row in 0..spec.rows {
        for col in 0..spec.cols {
            let bg = snapshot
                .cell(col, row)
                .map(|cell| cell_colors(cell, spec.theme).1)
                .unwrap_or(base);
            if bg != base {
                let x0 = origin_x + col as i32 * cell_width;
                let y0 = origin_y + row as i32 * cell_height;
                surface.fill_rect(x0, y0, x0 + cell_width, y0 + cell_height, rgb(bg));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_selection(
    surface: &mut Surface,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
    origin_x: i32,
    origin_y: i32,
    cell_width: i32,
    cell_height: i32,
) {
    let color = rgb(spec.tokens.selection);
    for (row, start, end) in selection_ranges(snapshot, spec.cols, spec.rows) {
        if start >= end {
            continue;
        }
        let x0 = origin_x + start as i32 * cell_width;
        let x1 = origin_x + end as i32 * cell_width;
        let y0 = origin_y + row as i32 * cell_height;
        surface.fill_rect(x0, y0, x1, y0 + cell_height, color);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_search(
    surface: &mut Surface,
    spec: &SurfaceSpec<'_>,
    origin_x: i32,
    origin_y: i32,
    cell_width: i32,
    cell_height: i32,
) {
    let Some(search) = spec.search else {
        return;
    };
    let color = rgb(spec.tokens.accent);
    let mut paint_span = |span: illness_term::CellSpan, alpha| {
        if span.row >= spec.rows {
            return;
        }
        let start = span.start_col.min(spec.cols);
        let end = span.end_col.min(spec.cols);
        if start >= end {
            return;
        }
        let x0 = origin_x + start as i32 * cell_width;
        let x1 = origin_x + end as i32 * cell_width;
        let y0 = origin_y + span.row as i32 * cell_height;
        surface.blend_rect(x0, y0, x1, y0 + cell_height, color, alpha);
    };
    for span in search
        .matches
        .iter()
        .copied()
        .filter(|span| !search.active_spans.contains(span))
    {
        paint_span(span, SEARCH_ALPHA);
    }
    for active in search.active_spans.iter().copied() {
        paint_span(active, ACTIVE_SEARCH_ALPHA);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_text(
    surface: &mut Surface,
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
    origin_x: i32,
    origin_y: i32,
    baseline: i32,
    cell_width: i32,
    cell_height: i32,
) {
    let skip = block_caret_cell(snapshot, spec);
    for row in 0..spec.rows {
        for col in 0..spec.cols {
            // The caret pass inverts this cell's glyph ink; normal ink under it
            // would show through the inset and the 92% fill. Decorations are
            // never skipped: when the GPU owns text and fills, this layer is
            // the only one that draws underlines and strikeouts.
            let skip_glyph = skip == Some((col, row));
            let Some(cell) = snapshot.cell(col, row) else {
                continue;
            };
            let flags = cell.flags;
            if flags.intersects(
                CellFlags::HIDDEN
                    | CellFlags::WIDE_CHAR_SPACER
                    | CellFlags::LEADING_WIDE_CHAR_SPACER,
            ) {
                continue;
            }
            let has_decoration = flags.intersects(CellFlags::ALL_UNDERLINES | CellFlags::STRIKEOUT);
            if cell.ch == ' ' && !has_decoration {
                continue;
            }

            let (fg, _) = cell_colors(cell, spec.theme);
            let fg = if flags.contains(CellFlags::DIM) {
                rgb(dim(fg))
            } else {
                rgb(fg)
            };
            let x0 = origin_x + col as i32 * cell_width;
            let y0 = origin_y + row as i32 * cell_height;
            let x1 = if flags.contains(CellFlags::WIDE_CHAR) {
                x0 + cell_width * 2
            } else {
                x0 + cell_width
            };
            let y1 = y0 + cell_height;

            if !skip_glyph
                && cell.ch != ' '
                && spec.text
                && let Some(glyph) = atlas.soft_glyph(cell.ch, glyph_style(flags))
                && glyph.width > 0
                && glyph.height > 0
            {
                let x = x0 + glyph.left;
                let y = y0 + baseline - glyph.top;
                if glyph.color {
                    surface.blend_rgba(x, y, &glyph);
                } else {
                    surface.blend_mask(x, y, &glyph, fg);
                }
            }

            // Combining marks share the base cell's origin and never advance.
            for &mark in snapshot.zero_width(cell) {
                if !skip_glyph
                    && spec.text
                    && let Some(glyph) = atlas.soft_glyph(mark, glyph_style(flags))
                    && glyph.width > 0
                    && glyph.height > 0
                {
                    let x = x0 + glyph.left;
                    let y = y0 + baseline - glyph.top;
                    if glyph.color {
                        surface.blend_rgba(x, y, &glyph);
                    } else {
                        surface.blend_mask(x, y, &glyph, fg);
                    }
                }
            }

            if flags.intersects(CellFlags::ALL_UNDERLINES) {
                surface.fill_rect(x0, y1 - 1, x1, y1, fg);
                surface.mark_ink(x0, y1 - 1, x1, y1);
            }
            if flags.contains(CellFlags::STRIKEOUT) {
                let y = y0 + cell_height / 2;
                surface.fill_rect(x0, y, x1, y + 1, fg);
                surface.mark_ink(x0, y, x1, y + 1);
            }
        }
    }
}

/// Cell whose normal text ink the block caret replaces, if any.
fn block_caret_cell(snapshot: &Snapshot, spec: &SurfaceSpec<'_>) -> Option<(usize, usize)> {
    if !spec.show_cursor || snapshot.cursor.kind != CursorKind::Block {
        return None;
    }
    cursor_cell(snapshot, spec.cols, spec.rows)
}

#[allow(clippy::too_many_arguments)]
fn paint_cursor(
    surface: &mut Surface,
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
    origin_x: i32,
    origin_y: i32,
    baseline: i32,
    cell_width: i32,
    cell_height: i32,
) {
    if spec.cols == 0 || spec.rows == 0 {
        return;
    }
    let Some((col, row)) = cursor_cell(snapshot, spec.cols, spec.rows) else {
        return;
    };
    let wide = snapshot
        .cell(col, row)
        .is_some_and(|cell| cell.flags.contains(CellFlags::WIDE_CHAR));

    let x0 = origin_x + col as i32 * cell_width;
    let y0 = origin_y + row as i32 * cell_height;
    let x1 = if wide {
        x0 + cell_width * 2
    } else {
        x0 + cell_width
    };
    let y1 = y0 + cell_height;
    let (cx0, cy0, cx1, cy1) = cursor_bounds(x0, y0, x1, y1);
    let color = rgb(design::color(spec.theme.cursor));

    match snapshot.cursor.kind {
        CursorKind::Block => {
            surface.fill_caret(cx0, cy0, cx1, cy1, color, CURSOR_COVERAGE);
            if let Some(cell) = snapshot.cell(col, row) {
                let flags = cell.flags;
                if !flags.intersects(
                    CellFlags::HIDDEN
                        | CellFlags::WIDE_CHAR_SPACER
                        | CellFlags::LEADING_WIDE_CHAR_SPACER,
                ) && cell.ch != ' '
                    && spec.text
                    && let Some(glyph) = atlas.soft_glyph(cell.ch, glyph_style(flags))
                    && glyph.width > 0
                    && glyph.height > 0
                {
                    // The inverted glyph keeps the cell origin: only the fill
                    // is inset, so a blinking caret never nudges the glyph.
                    let x = x0 + glyph.left;
                    let y = y0 + baseline - glyph.top;
                    if glyph.color {
                        surface.blend_rgba(x, y, &glyph);
                    } else {
                        surface.blend_mask(x, y, &glyph, rgb(design::color(spec.theme.bg)));
                    }
                }
                for &mark in snapshot.zero_width(cell) {
                    if spec.text
                        && let Some(glyph) = atlas.soft_glyph(mark, glyph_style(flags))
                        && glyph.width > 0
                        && glyph.height > 0
                    {
                        let x = x0 + glyph.left;
                        let y = y0 + baseline - glyph.top;
                        if glyph.color {
                            surface.blend_rgba(x, y, &glyph);
                        } else {
                            surface.blend_mask(x, y, &glyph, rgb(design::color(spec.theme.bg)));
                        }
                    }
                }
            }
        }
        CursorKind::Beam => {
            let width = 2.min(cx1 - cx0).max(1);
            surface.fill_rect(cx0, cy0, cx0 + width, cy1, color);
            surface.mark_ink(cx0, cy0, cx0 + width, cy1);
        }
        CursorKind::Underline => {
            let thickness = 2.min(cy1 - cy0).max(1);
            surface.fill_rect(cx0, cy1 - thickness, cx1, cy1, color);
            surface.mark_ink(cx0, cy1 - thickness, cx1, cy1);
        }
    }
}

/// Physical-pixel inset from the cell edge for every caret shape.
pub(crate) const CURSOR_INSET_PX: i32 = 1;
/// Maximum physical-pixel corner rounding for the block caret.
pub(crate) const CURSOR_RADIUS_PX: i32 = 2;
/// Mix weight of the block caret fill toward the cursor colour.
///
/// The caret is softened by this colour mix alone; its pixels are ordinary
/// opaque ink on both render paths.
pub(crate) const CURSOR_COVERAGE: u8 = 235;

/// Inset a caret rectangle by one physical pixel on every side.
///
/// Degenerate cells keep their full extent rather than collapsing, so the
/// caret always covers at least one pixel and never leaves the cell.
pub(crate) fn cursor_bounds(x0: i32, y0: i32, x1: i32, y1: i32) -> (i32, i32, i32, i32) {
    let inset_x = if x1 - x0 > 2 * CURSOR_INSET_PX {
        CURSOR_INSET_PX
    } else {
        0
    };
    let inset_y = if y1 - y0 > 2 * CURSOR_INSET_PX {
        CURSOR_INSET_PX
    } else {
        0
    };
    (x0 + inset_x, y0 + inset_y, x1 - inset_x, y1 - inset_y)
}

/// Cell the block caret covers, after wide-char and grid clamping.
///
/// A caret on the trailing half of a wide glyph owns the whole glyph, so every
/// render path resolves the same lead cell (and can skip its normal glyph).
pub(crate) fn cursor_cell(snapshot: &Snapshot, cols: usize, rows: usize) -> Option<(usize, usize)> {
    if cols == 0 || rows == 0 {
        return None;
    }
    let mut col = snapshot.cursor.col.min(cols - 1);
    let row = snapshot.cursor.row.min(rows - 1);
    if col > 0
        && snapshot
            .cell(col, row)
            .is_some_and(|cell| cell.flags.contains(CellFlags::WIDE_CHAR_SPACER))
    {
        col -= 1;
    }
    Some((col, row))
}

/// Corner radius of a caret rectangle, in whole physical pixels.
///
/// Two pixels at most, and never more than the caret can give away while
/// keeping a two-pixel body: a radius that consumes the whole height turns the
/// caret into a floating bar instead of a rounded block.
pub(crate) fn caret_radius(x0: i32, y0: i32, x1: i32, y1: i32) -> i32 {
    CURSOR_RADIUS_PX
        .min((x1 - x0 - 2) / 2)
        .min((y1 - y0 - 2) / 2)
        .max(0)
}

/// Three horizontal bands that approximate rounded corners.
///
/// The middle band spans the full width; the top and bottom bands are inset by
/// the radius. A cell too small to round yields one plain rectangle, so the
/// painter, software and GPU paths share the same degenerate case.
pub(crate) fn caret_bands(x0: i32, y0: i32, x1: i32, y1: i32) -> [(i32, i32, i32, i32); 3] {
    let radius = caret_radius(x0, y0, x1, y1);
    if radius == 0 {
        return [(x0, y0, x1, y1), (x0, y0, x0, y0), (x1, y1, x1, y1)];
    }
    [
        (x0 + radius, y0, x1 - radius, y0 + radius),
        (x0, y0 + radius, x1, y1 - radius),
        (x0 + radius, y1 - radius, x1 - radius, y1),
    ]
}

/// Intermediate surface: straight sRGB plus a coverage byte in the alpha
/// channel. Background pixels start at zero coverage and are premultiplied by
/// the material alpha at the end; text, decorations and the cursor carry their
/// own coverage, so both glyph edges and full ink survive that pass.
struct Surface {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

impl Surface {
    fn new(width: usize, height: usize, base: [u8; 3], solid: bool) -> Self {
        let mut rgba = vec![0u8; width * height * 4];
        let ink = if solid { 255 } else { 0 };
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[0] = base[0];
            pixel[1] = base[1];
            pixel[2] = base[2];
            pixel[3] = ink;
        }
        Self {
            width,
            height,
            rgba,
        }
    }

    fn bounds(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> Option<(usize, usize, usize, usize)> {
        let x0 = x0.clamp(0, self.width as i32);
        let y0 = y0.clamp(0, self.height as i32);
        let x1 = x1.clamp(0, self.width as i32);
        let y1 = y1.clamp(0, self.height as i32);
        (x0 < x1 && y0 < y1).then_some((x0 as usize, y0 as usize, x1 as usize, y1 as usize))
    }

    fn fill_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: [u8; 3]) {
        let Some((x0, y0, x1, y1)) = self.bounds(x0, y0, x1, y1) else {
            return;
        };
        for y in y0..y1 {
            let row = &mut self.rgba[y * self.width * 4..];
            for x in x0..x1 {
                let index = x * 4;
                row[index] = color[0];
                row[index + 1] = color[1];
                row[index + 2] = color[2];
            }
        }
    }

    /// Fills an inset caret rectangle with rounded corners, mixing `color` at
    /// `coverage` over the cell beneath and marking the result as ordinary ink.
    ///
    /// The caret is softened by colour mixing only: its pixels are as opaque as
    /// text, so the material tint never shows through the fill itself.
    fn fill_caret(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: [u8; 3], coverage: u8) {
        for (bx0, by0, bx1, by1) in caret_bands(x0, y0, x1, y1) {
            let Some((bx0, by0, bx1, by1)) = self.bounds(bx0, by0, bx1, by1) else {
                continue;
            };
            for y in by0..by1 {
                let row = &mut self.rgba[y * self.width * 4..];
                for x in bx0..bx1 {
                    let index = x * 4;
                    let inverse = 255 - u32::from(coverage);
                    for channel in 0..3 {
                        let source = u32::from(color[channel]) * u32::from(coverage);
                        let destination = u32::from(row[index + channel]) * inverse;
                        row[index + channel] = ((source + destination + 127) / 255).min(255) as u8;
                    }
                    // Ordinary ink: the mix above is the whole softening.
                    row[index + 3] = 255;
                }
            }
        }
    }

    /// Mark a rectangle as opaque ink (cursor, underline, strikeout).
    fn mark_ink(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let Some((x0, y0, x1, y1)) = self.bounds(x0, y0, x1, y1) else {
            return;
        };
        for y in y0..y1 {
            let row = &mut self.rgba[y * self.width * 4..];
            for x in x0..x1 {
                row[x * 4 + 3] = 255;
            }
        }
    }

    fn blend_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: [u8; 3], alpha: u8) {
        let Some((x0, y0, x1, y1)) = self.bounds(x0, y0, x1, y1) else {
            return;
        };
        let alpha = u32::from(alpha);
        let inverse = 255 - alpha;
        for y in y0..y1 {
            let row = &mut self.rgba[y * self.width * 4..];
            for x in x0..x1 {
                let index = x * 4;
                for channel in 0..3 {
                    let source = u32::from(color[channel]);
                    let destination = u32::from(row[index + channel]);
                    row[index + channel] =
                        ((source * alpha + destination * inverse + 127) / 255) as u8;
                }
            }
        }
    }

    fn blend_mask(&mut self, x: i32, y: i32, glyph: &SoftGlyph, fg: [u8; 3]) {
        let Some((x0, y0, x1, y1)) =
            self.bounds(x, y, x + glyph.width as i32, y + glyph.height as i32)
        else {
            return;
        };
        let stride = glyph.width as usize;
        for pixel_y in y0..y1 {
            let source_row = (pixel_y as i32 - y) as usize * stride;
            let destination_row = pixel_y * self.width * 4;
            for pixel_x in x0..x1 {
                let source = source_row + (pixel_x as i32 - x) as usize;
                let coverage = u32::from(glyph.data[source]);
                if coverage == 0 {
                    continue;
                }
                let inverse = 255 - coverage;
                let destination = destination_row + pixel_x * 4;
                for (channel, &fg_channel) in fg.iter().enumerate() {
                    let blended = (u32::from(fg_channel) * coverage
                        + u32::from(self.rgba[destination + channel]) * inverse
                        + 127)
                        / 255;
                    self.rgba[destination + channel] = blended as u8;
                }
                self.rgba[destination + 3] = self.rgba[destination + 3].max(coverage as u8);
            }
        }
    }

    fn blend_rgba(&mut self, x: i32, y: i32, glyph: &SoftGlyph) {
        let Some((x0, y0, x1, y1)) =
            self.bounds(x, y, x + glyph.width as i32, y + glyph.height as i32)
        else {
            return;
        };
        let stride = glyph.width as usize * 4;
        for pixel_y in y0..y1 {
            let source_row = (pixel_y as i32 - y) as usize * stride;
            let destination_row = pixel_y * self.width * 4;
            for pixel_x in x0..x1 {
                let source = source_row + (pixel_x as i32 - x) as usize * 4;
                let alpha = u32::from(glyph.data[source + 3]);
                if alpha == 0 {
                    continue;
                }
                let inverse = 255 - alpha;
                let destination = destination_row + pixel_x * 4;
                for channel in 0..3 {
                    // Colour glyph tiles arrive premultiplied. The buffer is
                    // straight sRGB, so un-premultiply first; otherwise the
                    // material pass would apply this pixel's coverage twice.
                    let source_channel = u32::from(glyph.data[source + channel]);
                    let straight = (source_channel * 255 / alpha).min(255);
                    let destination_channel = u32::from(self.rgba[destination + channel]);
                    let blended = (straight * alpha + destination_channel * inverse + 127) / 255;
                    self.rgba[destination + channel] = blended.min(255) as u8;
                }
                self.rgba[destination + 3] = self.rgba[destination + 3].max(alpha as u8);
            }
        }
    }

    fn finish(mut self, alpha: u8) -> ColorImage {
        let size = [self.width, self.height];
        if alpha == 255 {
            // Solid windows are already opaque; skip the per-pixel premultiply.
            return ColorImage::from_rgba_premultiplied(size, &self.rgba);
        }
        for pixel in self.rgba.as_chunks_mut::<4>().0 {
            // Keep per-pixel coverage: the material alpha is the floor, and
            // antialiased glyph edges stay as translucent as their glyph
            // coverage. Full ink (text cores, decorations, the caret fill)
            // still wins, so the wallpaper never leaks through those pixels.
            let out_alpha = alpha.max(pixel[3]);
            pixel[0] = premultiply(pixel[0], out_alpha);
            pixel[1] = premultiply(pixel[1], out_alpha);
            pixel[2] = premultiply(pixel[2], out_alpha);
            pixel[3] = out_alpha;
        }
        ColorImage::from_rgba_premultiplied(size, &self.rgba)
    }
}

fn premultiply(value: u8, alpha: u8) -> u8 {
    ((u16::from(value) * u16::from(alpha) + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use egui::{pos2, vec2};

    use super::*;
    use crate::fonts::CASCADIA_MONO;

    fn themed_spec<'a>(rect: Rect, theme: &'a Theme, tokens: &'a Tokens) -> SurfaceSpec<'a> {
        SurfaceSpec {
            cols: 4,
            rows: 2,
            rect,
            ppp: 1.0,
            padding: 0.0,
            material: Material::Mica,
            show_cursor: false,
            search: None,
            text: true,
            fills: true,
            theme,
            tokens,
            font_size: 14.0,
            line_height: 1.2,
        }
    }

    fn pixel_rgb(image: &ColorImage, x: usize, y: usize) -> [u8; 3] {
        let pixel = image.pixels[y * image.size[0] + x];
        [pixel.r(), pixel.g(), pixel.b()]
    }

    fn blended_rgb(base: [u8; 3], tint: [u8; 3], alpha: u8) -> [u8; 3] {
        let alpha = u32::from(alpha);
        let inverse = 255 - alpha;
        std::array::from_fn(|channel| {
            ((u32::from(tint[channel]) * alpha + u32::from(base[channel]) * inverse + 127) / 255)
                as u8
        })
    }

    #[test]
    fn render_surface_composites_text_and_material_alpha() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let spec = themed_spec(rect, theme, &tokens);

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'A';
        snapshot.cells[1].ch = 'B';

        let image = render_surface(&mut atlas, &snapshot, &spec).expect("software surface");
        assert_eq!(
            image.size,
            [
                metrics.width_px as usize * 4,
                metrics.height_px as usize * 2
            ]
        );

        let alpha = design::material_alpha(spec.material);
        assert_eq!(alpha, design::material_alpha(Material::Mica));
        assert!(
            image.pixels.iter().any(|pixel| pixel.a() == alpha),
            "background pixels keep the material alpha"
        );
        assert!(
            image.pixels.iter().any(|pixel| pixel.a() == 255),
            "glyph ink stays opaque so text does not dim"
        );
        assert!(
            image.pixels.iter().all(|pixel| pixel.a() >= alpha),
            "the material alpha is the floor for every pixel"
        );
        assert!(
            image
                .pixels
                .iter()
                .any(|pixel| pixel.a() > alpha && pixel.a() < 255),
            "antialiased edges keep their coverage above the material alpha"
        );

        let colors: HashSet<(u8, u8, u8)> = image
            .pixels
            .iter()
            .map(|pixel| (pixel.r(), pixel.g(), pixel.b()))
            .collect();
        assert!(
            colors.len() > 8,
            "expected text/background variety, got {} colors",
            colors.len()
        );
    }

    /// TUI surfaces can set the same explicit background across adjacent
    /// cells. The software compositor must cover their shared edge while
    /// retaining the window material alpha.
    #[test]
    fn adjacent_explicit_background_cells_have_no_material_seams() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let cell_width = metrics.width_px as usize;
        let cell_height = metrics.height_px as usize;
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2((cell_width * 2) as f32, cell_height as f32),
        );
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.material = Material::Acrylic;
        let mut snapshot = Snapshot::empty(2, 1);
        let background = illness_term::Color::Indexed(234);
        for cell in &mut snapshot.cells {
            cell.bg = background;
        }

        let image = render_surface(&mut atlas, &snapshot, &spec).expect("software surface");
        let alpha = design::material_alpha(spec.material);
        let background_rgb = crate::terminal::cell_colors(&snapshot.cells[0], theme).1;
        let expected = [
            premultiply(background_rgb.r(), alpha),
            premultiply(background_rgb.g(), alpha),
            premultiply(background_rgb.b(), alpha),
        ];
        assert!(
            image.pixels.iter().all(|pixel| {
                pixel.a() == alpha && [pixel.r(), pixel.g(), pixel.b()] == expected
            })
        );
    }

    #[test]
    fn soft_wide_highlight() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let width = metrics.width_px as usize;
        let height = metrics.height_px as usize;
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.material = Material::Solid;
        spec.text = false;
        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'a';
        snapshot.cells[1].ch = '界';
        snapshot.cells[1].flags = CellFlags::WIDE_CHAR;
        snapshot.cells[2].flags = CellFlags::WIDE_CHAR_SPACER;
        snapshot.cells[3].ch = 'a';
        let search = SearchState {
            query: "a界".to_string(),
            case_sensitive: true,
            matches: std::sync::Arc::from([illness_term::CellSpan {
                row: 0,
                start_col: 0,
                end_col: 3,
            }]),
            ..SearchState::default()
        };
        spec.search = Some(&search);

        let wide = render_surface(&mut atlas, &snapshot, &spec).expect("wide search surface");
        let base = rgb(design::color(theme.bg));
        let tint = rgb(tokens.accent);
        let normal = blended_rgb(base, tint, SEARCH_ALPHA);
        for col in 0..3 {
            assert_eq!(
                pixel_rgb(&wide, col * width + width / 2, height / 2),
                normal,
                "a wide match must cover its lead and spacer cells"
            );
        }
        assert_eq!(pixel_rgb(&wide, 3 * width + width / 2, height / 2), base);

        let narrow_search = SearchState {
            query: "a".to_string(),
            matches: std::sync::Arc::from([illness_term::CellSpan {
                row: 0,
                start_col: 3,
                end_col: 4,
            }]),
            ..search.clone()
        };
        spec.search = Some(&narrow_search);
        let narrow = render_surface(&mut atlas, &snapshot, &spec).expect("narrow search surface");
        assert_eq!(pixel_rgb(&narrow, width / 2, height / 2), base);
        assert_eq!(
            pixel_rgb(&narrow, 3 * width + width / 2, height / 2),
            normal,
            "a one-cell match must not paint an extra cell"
        );
    }

    #[test]
    fn soft_active_hit_change_repaints_and_invalidates_fill_keys() {
        const ACTIVE_ALPHA: u8 = 160;

        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let width = metrics.width_px as usize;
        let height = metrics.height_px as usize;
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.material = Material::Solid;
        spec.text = false;
        spec.fills = true;
        let spans = [
            illness_term::CellSpan {
                row: 0,
                start_col: 0,
                end_col: 2,
            },
            illness_term::CellSpan {
                row: 0,
                start_col: 2,
                end_col: 4,
            },
        ];
        let search = SearchState {
            query: "AAAA".to_string(),
            case_sensitive: true,
            matches: std::sync::Arc::from(spans),
            active_spans: std::sync::Arc::from([spans[0]]),
            ..SearchState::default()
        };
        spec.search = Some(&search);
        let mut snapshot = Snapshot::empty(4, 2);
        for cell in &mut snapshot.cells[0..4] {
            cell.ch = 'A';
        }

        let first = render_surface(&mut atlas, &snapshot, &spec).expect("first active surface");
        let first_key = fingerprint(&snapshot, &spec);
        let (first_glyph, first_overlay) = group_fingerprints(&snapshot, &spec);
        let second_search = SearchState {
            active_spans: std::sync::Arc::from([spans[1]]),
            ..search.clone()
        };
        spec.search = Some(&second_search);
        let second = render_surface(&mut atlas, &snapshot, &spec).expect("second active surface");
        let second_key = fingerprint(&snapshot, &spec);
        let (second_glyph, second_overlay) = group_fingerprints(&snapshot, &spec);

        assert_ne!(
            first.pixels, second.pixels,
            "active-only changes must repaint"
        );
        assert_ne!(
            first_key, second_key,
            "fills-owned active changes must invalidate"
        );
        assert_eq!(
            first_glyph, second_glyph,
            "active fills must not rebuild glyphs"
        );
        assert_ne!(
            first_overlay, second_overlay,
            "the GPU overlay key must follow the active hit"
        );
        assert_eq!(dirty_bands(&first, &second), vec![(0, height)]);

        let base = rgb(design::color(theme.bg));
        let tint = rgb(tokens.accent);
        // The active fill replaces (rather than duplicates) the ordinary fill.
        assert_eq!(
            pixel_rgb(&first, width / 2, height / 2),
            blended_rgb(base, tint, ACTIVE_ALPHA)
        );
        assert_eq!(
            pixel_rgb(&second, width / 2, height / 2),
            blended_rgb(base, tint, SEARCH_ALPHA)
        );
        assert_eq!(
            pixel_rgb(&second, 3 * width + width / 2, height / 2),
            blended_rgb(base, tint, ACTIVE_ALPHA)
        );
    }

    #[test]
    fn fingerprint_tracks_cell_edits() {
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(36.0, 36.0));
        let spec = themed_spec(rect, theme, &tokens);
        let mut snapshot = Snapshot::empty(4, 2);

        let before = fingerprint(&snapshot, &spec);
        assert_eq!(before, fingerprint(&snapshot, &spec));

        snapshot.cells[0].ch = 'A';
        let changed = fingerprint(&snapshot, &spec);
        assert_ne!(before, changed);

        snapshot.cells[0].ch = ' ';
        assert_eq!(before, fingerprint(&snapshot, &spec));

        snapshot.combining.push('\u{301}');
        snapshot.cells[0].combining_start = 0;
        snapshot.cells[0].combining_len = 1;
        let marked = fingerprint(&snapshot, &spec);
        assert_ne!(before, marked);
        assert_eq!(marked, fingerprint(&snapshot, &spec));
    }

    /// With GPU text and GPU fills, typing and selection changes must not
    /// invalidate the background surface.
    #[test]
    fn gpu_layer_fingerprint_ignores_glyphs_and_fills() {
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(36.0, 36.0));
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.text = false;
        spec.fills = false;
        let mut snapshot = Snapshot::empty(4, 2);

        let before = fingerprint(&snapshot, &spec);

        snapshot.cells[0].ch = 'A';
        assert_eq!(
            before,
            fingerprint(&snapshot, &spec),
            "glyph text alone must not re-composite backgrounds"
        );
        snapshot.combining.push('\u{301}');
        snapshot.cells[0].combining_start = 0;
        snapshot.cells[0].combining_len = 1;
        assert_eq!(before, fingerprint(&snapshot, &spec));

        snapshot.selection = vec![illness_term::SelectionSpan {
            start: (0, 0),
            end: (0, 3),
        }];
        assert_eq!(before, fingerprint(&snapshot, &spec));

        snapshot.cursor.visible = true;
        snapshot.cursor.col = 2;
        snapshot.cursor.kind = CursorKind::Beam;
        assert_eq!(before, fingerprint(&snapshot, &spec));

        let search = SearchState {
            query: "A".to_string(),
            case_sensitive: false,
            ..SearchState::default()
        };
        spec.search = Some(&search);
        assert_eq!(before, fingerprint(&snapshot, &spec));

        // A cell background edit still invalidates the surface.
        snapshot.cells[1].bg = illness_term::Color::Indexed(3);
        assert_ne!(before, fingerprint(&snapshot, &spec));
    }

    /// With the GPU compositor live, a blank grid produces no GPU fills either,
    /// but the soft layer still must not own the caret: blinking over empty
    /// cells is a pixel-identical picture, so it must not invalidate the cache.
    #[test]
    fn gpu_blank_grid_caret_does_not_invalidate_the_cached_surface() {
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(36.0, 36.0));
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.text = false;
        spec.fills = false;
        spec.show_cursor = false;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.cursor.col = 1;
        snapshot.cursor.row = 1;
        let before = fingerprint(&snapshot, &spec);

        // Blink on, then move the visible caret across the blank grid.
        spec.show_cursor = true;
        assert_eq!(
            before,
            fingerprint(&snapshot, &spec),
            "a GPU-owned caret must not invalidate the background surface"
        );
        snapshot.cursor.col = 3;
        snapshot.cursor.row = 0;
        assert_eq!(before, fingerprint(&snapshot, &spec));
    }

    /// The GPU quad pass always emits the caret, so `fills = false` must not
    /// stop the overlay key from tracking it.
    #[test]
    fn overlay_key_tracks_the_caret_without_soft_fills() {
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(36.0, 36.0));
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.text = false;
        spec.fills = false;
        spec.show_cursor = true;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.cursor.col = 1;
        snapshot.cursor.row = 0;
        let (glyph, overlay) = group_fingerprints(&snapshot, &spec);

        snapshot.cursor.col = 2;
        let moved = group_fingerprints(&snapshot, &spec);
        assert_eq!(moved.0, glyph, "a caret move must not touch the glyph key");
        assert_ne!(moved.1, overlay, "the overlay key must follow the caret");

        snapshot.cursor.kind = CursorKind::Beam;
        assert_ne!(group_fingerprints(&snapshot, &spec).1, moved.1);

        spec.show_cursor = false;
        let hidden = group_fingerprints(&snapshot, &spec);
        assert_ne!(hidden.1, moved.1, "hiding the caret changes the overlay");
        assert_eq!(hidden.0, glyph);

        snapshot.selection = vec![illness_term::SelectionSpan {
            start: (0, 0),
            end: (0, 2),
        }];
        assert_ne!(
            group_fingerprints(&snapshot, &spec).1,
            hidden.1,
            "the overlay key must follow the selection too"
        );
    }

    /// A wide-ness flip widens the selection and caret quads. It must move the
    /// overlay key even when the character and font are unchanged.
    #[test]
    fn overlay_key_tracks_a_wide_char_flip() {
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(36.0, 36.0));
        let spec = themed_spec(rect, theme, &tokens);
        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[1].ch = 'a';
        snapshot.selection = vec![illness_term::SelectionSpan {
            start: (0, 0),
            end: (0, 2),
        }];
        let (glyph, overlay) = group_fingerprints(&snapshot, &spec);

        snapshot.cells[1].flags = snapshot.cells[1].flags | CellFlags::WIDE_CHAR;
        let (wide_glyph, wide_overlay) = group_fingerprints(&snapshot, &spec);
        assert_eq!(
            wide_glyph, glyph,
            "a wide-char flip must not rebuild glyph quads"
        );
        assert_ne!(
            wide_overlay, overlay,
            "the overlay key must follow the selection's widened last column"
        );
    }

    /// Cursor and accent colours only reach solid quads, so they belong to the
    /// overlay key alone.
    #[test]
    fn cursor_and_accent_colours_stay_out_of_the_glyph_key() {
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(36.0, 36.0));
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.show_cursor = true;
        let snapshot = Snapshot::empty(4, 2);
        let (glyph, overlay) = group_fingerprints(&snapshot, &spec);

        let mut recoloured = *theme;
        recoloured.cursor = illness_core::Rgb::new(0xff, 0x00, 0x00);
        recoloured.accent = illness_core::Rgb::new(0x00, 0xff, 0x00);
        spec.theme = &recoloured;

        let (changed_glyph, changed_overlay) = group_fingerprints(&snapshot, &spec);
        assert_eq!(changed_glyph, glyph, "a cursor colour rebuilt glyph quads");
        assert_ne!(
            changed_overlay, overlay,
            "the overlay key missed a recolour"
        );
    }

    #[test]
    fn dirty_bands_reports_changed_row_groups() {
        let base = ColorImage::filled([8, 4], Color32::BLACK);
        assert!(dirty_bands(&base, &base).is_empty());

        let mut changed = base.clone();
        changed.pixels[8 * 2 + 1] = Color32::WHITE;
        assert_eq!(dirty_bands(&base, &changed), vec![(2, 1)]);

        let mut block = base.clone();
        for row in 1..=2 {
            block.pixels[8 * row] = Color32::WHITE;
        }
        assert_eq!(dirty_bands(&base, &block), vec![(1, 2)]);

        let resized = ColorImage::filled([8, 6], Color32::BLACK);
        assert_eq!(dirty_bands(&base, &resized), vec![(0, 6)]);
    }

    /// The GPU path reuses this compositor for backgrounds and decorations.
    #[test]
    fn text_can_be_omitted_without_losing_decorations() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.material = Material::Solid;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'A';
        snapshot.cells[0].flags = CellFlags::UNDERLINE;

        let with_text = render_surface(&mut atlas, &snapshot, &spec).expect("text surface");
        spec.text = false;
        let without_text = render_surface(&mut atlas, &snapshot, &spec).expect("plain surface");

        assert_ne!(with_text.pixels, without_text.pixels);
        let fg = design::color(theme.fg);
        let underline_y = metrics.height_px as usize - 1;
        for x in 0..metrics.width_px as usize {
            let pixel = without_text.pixels[underline_y * without_text.size[0] + x];
            assert_eq!(
                (pixel.r(), pixel.g(), pixel.b()),
                (fg.r(), fg.g(), fg.b()),
                "underline should stay on the CPU surface"
            );
        }
    }

    #[test]
    fn material_alpha_matches_design() {
        assert_eq!(design::material_alpha(Material::Solid), 255);
        assert_eq!(design::material_alpha(Material::Mica), 210);
        assert_eq!(design::material_alpha(Material::Acrylic), 185);
    }

    #[test]
    fn solid_surfaces_start_opaque_and_skip_premultiplication() {
        let surface = Surface::new(2, 1, [1, 2, 3], true);
        assert!(
            surface.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255),
            "solid surfaces must start fully opaque"
        );
        let image = surface.finish(255);
        assert_eq!(image.pixels[0].a(), 255);
        assert_eq!(
            (
                image.pixels[0].r(),
                image.pixels[0].g(),
                image.pixels[0].b()
            ),
            (1, 2, 3)
        );
    }

    /// A grayscale mask must move all three channels by the same amount, so a
    /// white glyph on black never produces chroma fringing.
    #[test]
    fn mask_blending_is_channel_neutral() {
        let mut surface = Surface::new(2, 1, [0, 0, 0], false);
        let glyph = SoftGlyph {
            width: 2,
            height: 1,
            left: 0,
            top: 0,
            data: vec![255, 128],
            color: false,
        };
        surface.blend_mask(0, 0, &glyph, [255, 255, 255]);
        assert_eq!(surface.rgba[0..3], [255, 255, 255]);
        for channel in 0..3 {
            assert_eq!(
                surface.rgba[4 + channel],
                128,
                "channel {channel} blended differently"
            );
        }
    }

    /// A colour glyph edge must land on the same straight-colour composite as
    /// the mask path for the same coverage. Otherwise the material pass would
    /// apply the pixel's coverage twice and leave a dark fringe under Mica.
    #[test]
    fn color_glyph_edge_keeps_straight_colour_under_mica() {
        // Premultiplied red at edge coverage 200, i.e. straight (255, 0, 0).
        let color = SoftGlyph {
            width: 1,
            height: 1,
            left: 0,
            top: 0,
            data: vec![200, 0, 0, 200],
            color: true,
        };
        let mut surface = Surface::new(1, 1, [0, 0, 0], false);
        surface.blend_rgba(0, 0, &color);
        let material = design::material_alpha(Material::Mica);
        let pixel = surface.finish(material).pixels[0];

        // Straight-colour expectation: the same coverage through the mask path.
        let mask = SoftGlyph {
            width: 1,
            height: 1,
            left: 0,
            top: 0,
            data: vec![200],
            color: false,
        };
        let mut reference = Surface::new(1, 1, [0, 0, 0], false);
        reference.blend_mask(0, 0, &mask, [255, 0, 0]);
        let expected = reference.finish(material).pixels[0];

        assert_eq!(pixel.a(), expected.a(), "edge alpha differs");
        for (got, want) in [
            (pixel.r(), expected.r()),
            (pixel.g(), expected.g()),
            (pixel.b(), expected.b()),
        ] {
            assert!(
                got.abs_diff(want) <= 1,
                "colour glyph edge {got} is not the straight composite {want}; \
                 a double-weighted alpha would darken it further"
            );
        }
    }

    /// Drawing a glyph partly off-surface must clip, never read or write out of
    /// bounds. The one visible pixel receives its correct coverage.
    #[test]
    fn mask_blending_clips_offscreen_edges() {
        let mut surface = Surface::new(2, 2, [0, 0, 0], false);
        let glyph = SoftGlyph {
            width: 2,
            height: 2,
            left: -1,
            top: -1,
            data: vec![10, 20, 30, 255],
            color: false,
        };
        surface.blend_mask(-1, -1, &glyph, [255, 255, 255]);
        assert_eq!(surface.rgba[0..3], [255, 255, 255]);
        for pixel in 1..4 {
            let i = pixel * 4;
            assert_eq!(
                (surface.rgba[i], surface.rgba[i + 1], surface.rgba[i + 2]),
                (0, 0, 0),
                "pixel {pixel} must stay untouched"
            );
        }
    }

    #[test]
    fn snap_rect_lands_on_physical_pixels() {
        let rect = Rect::from_min_max(pos2(0.3, 1.1), pos2(100.7, 50.2));
        for ppp in [1.0, 1.25, 1.5, 2.0] {
            let snapped = snap_rect(rect, ppp);
            for value in [snapped.min.x, snapped.min.y, snapped.max.x, snapped.max.y] {
                let physical = value * ppp;
                assert!(
                    (physical - physical.round()).abs() < 1e-3,
                    "{value} is not on the {ppp}x pixel grid"
                );
            }
        }
    }

    #[test]
    fn cursor_and_selection_reach_the_surface() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.material = Material::Solid;
        spec.show_cursor = true;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.cursor.col = 2;
        snapshot.cursor.row = 1;
        snapshot.selection = vec![illness_term::SelectionSpan {
            start: (0, 0),
            end: (0, 3),
        }];

        let image = render_surface(&mut atlas, &snapshot, &spec).expect("software surface");
        assert!(image.pixels.iter().all(|pixel| pixel.a() == 255));
        // The caret blends the cursor colour at reduced coverage over the cell,
        // inset and rounded, so its centre is a mix rather than a solid glyph.
        let cell_width = metrics.width_px as usize;
        let cell_height = metrics.height_px as usize;
        let x = 2 * cell_width + cell_width / 2;
        let y = cell_height + cell_height / 2;
        let pixel = image.pixels[y * image.size[0] + x];
        let cursor = design::color(theme.cursor);
        let bg = design::color(theme.bg);
        let mix = |src: u8, dst: u8| {
            (u32::from(src) * u32::from(CURSOR_COVERAGE)
                + u32::from(dst) * (255 - u32::from(CURSOR_COVERAGE))
                + 127)
                / 255
        };
        assert_eq!(pixel.r() as u32, mix(cursor.r(), bg.r()));
        assert_eq!(pixel.g() as u32, mix(cursor.g(), bg.g()));
        assert_eq!(pixel.b() as u32, mix(cursor.b(), bg.b()));
        // The cell origin stays clear, so the caret no longer bleeds into the
        // neighbouring cell.
        let corner = image.pixels[cell_height * image.size[0] + 2 * cell_width];
        assert_ne!(corner.r() as u32, mix(cursor.r(), bg.r()));
    }

    /// The inverted glyph is drawn at the cell origin; only the caret fill is
    /// inset, so blinking cannot shift the character by one pixel.
    #[test]
    fn soft_inverted_glyph_stays_at_cell_origin() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.material = Material::Solid;
        spec.show_cursor = true;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[5].ch = 'A';
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.cursor.col = 1;
        snapshot.cursor.row = 1;

        let image = render_surface(&mut atlas, &snapshot, &spec).expect("software surface");
        let glyph = atlas
            .soft_glyph('A', crate::glyph::GlyphStyle::Regular)
            .expect("rasterized A");
        assert!(!glyph.color);
        let width = glyph.width as i32;
        // An opaque texel whose up-left neighbour is empty: if the glyph were
        // drawn at the inset fill origin, this pixel would show the fill.
        let mut probe = None;
        for gy in 1..glyph.height as i32 {
            for gx in 1..width {
                let index = (gy * width + gx) as usize;
                if glyph.data[index] == 255 && glyph.data[index - width as usize - 1] == 0 {
                    probe = Some((gx, gy));
                    break;
                }
            }
            if probe.is_some() {
                break;
            }
        }
        let (gx, gy) = probe.expect("opaque glyph texel with an empty up-left neighbour");

        let cell_x = metrics.width_px as i32;
        let cell_y = metrics.height_px as i32;
        let baseline = (metrics.baseline * spec.ppp).round() as i32;
        let x = cell_x + glyph.left + gx;
        let y = cell_y + baseline - glyph.top + gy;
        let pixel = image.pixels[(y as usize) * image.size[0] + x as usize];
        let bg = design::color(theme.bg);
        assert_eq!(
            (pixel.r(), pixel.g(), pixel.b()),
            (bg.r(), bg.g(), bg.b()),
            "inverted glyph was translated with the caret fill"
        );
    }

    /// The normal text pass must skip the caret cell's glyph ink, but only the
    /// glyph: with the GPU fill pass owning the caret, the underline this layer
    /// draws still has to reach the surface.
    #[test]
    fn soft_text_pass_skips_block_caret_glyphs_only() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let cell_width = metrics.width_px as usize;
        let cell_height = metrics.height_px as usize;
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2((cell_width * 4) as f32, (cell_height * 2) as f32),
        );
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.material = Material::Solid;
        spec.show_cursor = true;
        // The GPU owns the fills, as it does whenever the quad pass is live.
        spec.fills = false;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[5].ch = 'A';
        snapshot.cells[5].flags = CellFlags::UNDERLINE;
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.cursor.col = 1;
        snapshot.cursor.row = 1;

        let caret_on = render_surface(&mut atlas, &snapshot, &spec).expect("caret surface");
        spec.show_cursor = false;
        let caret_off = render_surface(&mut atlas, &snapshot, &spec).expect("plain surface");
        assert_ne!(
            caret_on.pixels, caret_off.pixels,
            "a block caret must change the soft text pass with GPU fills"
        );

        let fg = design::color(theme.fg);
        // Glyph ink only: the underline lives in the cell's last pixel row.
        let glyph_ink = |image: &ColorImage| {
            let mut count = 0;
            for y in cell_height..2 * cell_height - 1 {
                for x in cell_width..2 * cell_width {
                    let pixel = image.pixels[y * image.size[0] + x];
                    if (pixel.r(), pixel.g(), pixel.b()) == (fg.r(), fg.g(), fg.b()) {
                        count += 1;
                    }
                }
            }
            count
        };
        // Without the caret, the same cell paints glyph ink. With it, the ink
        // is gone while the underline below stays.
        assert!(
            glyph_ink(&caret_off) > 0,
            "fixture glyph produced no foreground ink to skip"
        );
        assert_eq!(
            glyph_ink(&caret_on),
            0,
            "normal glyph ink survived under the caret"
        );

        // The underline is not glyph ink, so it must survive the skip.
        let underline_y = 2 * cell_height - 1;
        for x in cell_width..2 * cell_width {
            let pixel = caret_on.pixels[underline_y * caret_on.size[0] + x];
            assert_eq!(
                (pixel.r(), pixel.g(), pixel.b()),
                (fg.r(), fg.g(), fg.b()),
                "the caret cell lost its underline"
            );
        }
    }

    /// When the soft surface owns the fills, it paints the caret itself, so a
    /// caret move or blink must invalidate the cached surface.
    #[test]
    fn soft_painted_caret_invalidates_the_cached_surface() {
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(36.0, 36.0));
        let mut spec = themed_spec(rect, theme, &tokens);
        spec.fills = true;
        spec.show_cursor = true;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.cursor.col = 1;
        snapshot.cursor.row = 1;
        let first = fingerprint(&snapshot, &spec);

        snapshot.cursor.col = 2;
        snapshot.cursor.row = 0;
        let moved = fingerprint(&snapshot, &spec);
        assert_ne!(first, moved, "the caret cell must invalidate the surface");

        spec.show_cursor = false;
        assert_ne!(
            moved,
            fingerprint(&snapshot, &spec),
            "hiding the caret must invalidate the surface"
        );
    }

    /// The soft caret is ordinary opaque ink: its softening is the colour mix,
    /// never a translucent alpha.
    #[test]
    fn soft_caret_is_opaque_colour_mix() {
        let mut surface = Surface::new(8, 8, [0, 0, 0], false);
        surface.fill_caret(0, 0, 8, 8, [10, 20, 30], CURSOR_COVERAGE);
        let interior = (4 * surface.width + 4) * 4;
        assert_eq!(
            surface.rgba[interior + 3],
            255,
            "the caret must mark ordinary ink, not partial coverage"
        );
        let mix = |src: u8, dst: u8| {
            (u32::from(src) * u32::from(CURSOR_COVERAGE)
                + u32::from(dst) * (255 - u32::from(CURSOR_COVERAGE))
                + 127)
                / 255
        };
        assert_eq!(surface.rgba[interior] as u32, mix(10, 0));
        assert_eq!(surface.rgba[interior + 1] as u32, mix(20, 0));
        assert_eq!(surface.rgba[interior + 2] as u32, mix(30, 0));
    }

    /// The material pass promotes any ink to opaque, so the caret is exactly as
    /// opaque as text under Mica/Acrylic.
    #[test]
    fn soft_caret_stays_opaque_through_the_material_pass() {
        let mut surface = Surface::new(8, 8, [0, 0, 0], false);
        surface.fill_caret(0, 0, 8, 8, [10, 20, 30], CURSOR_COVERAGE);
        let index = (4 * surface.width + 4) * 4;
        let mixed: [u8; 3] = [
            surface.rgba[index],
            surface.rgba[index + 1],
            surface.rgba[index + 2],
        ];
        let image = surface.finish(design::material_alpha(Material::Mica));
        let interior = image.pixels[4 * image.size[0] + 4];
        assert_eq!(
            interior.a(),
            255,
            "the caret must not keep a translucent alpha"
        );
        assert_eq!(
            [interior.r(), interior.g(), interior.b()],
            mixed,
            "the colour mix is the caret's only softening"
        );
        let alpha = design::material_alpha(Material::Mica);
        assert_eq!(
            image.pixels[0].a(),
            alpha,
            "background keeps material alpha"
        );
    }

    /// Antialiased glyph edges keep their own coverage over Mica instead of
    /// being promoted to opaque; only full ink reaches 255.
    #[test]
    fn material_pass_keeps_antialiased_edge_coverage() {
        let mut surface = Surface::new(2, 1, [0, 0, 0], false);
        let glyph = SoftGlyph {
            width: 2,
            height: 1,
            left: 0,
            top: 0,
            data: vec![128, 240],
            color: false,
        };
        surface.blend_mask(0, 0, &glyph, [255, 255, 255]);
        let material = design::material_alpha(Material::Mica);
        let image = surface.finish(material);

        let edge = image.pixels[0];
        assert_eq!(
            edge.a(),
            material.max(128),
            "a soft edge keeps max(material, coverage)"
        );
        assert_eq!(
            [edge.r(), edge.g(), edge.b()],
            [
                premultiply(128, material.max(128)),
                premultiply(128, material.max(128)),
                premultiply(128, material.max(128)),
            ],
            "edge colour stays premultiplied by the chosen alpha"
        );

        let core = image.pixels[1];
        assert_eq!(core.a(), 240, "near-opaque coverage outranks the material");
        assert_eq!(
            [core.r(), core.g(), core.b()],
            [
                premultiply(240, 240),
                premultiply(240, 240),
                premultiply(240, 240),
            ],
            "near-opaque ink stays premultiplied by its coverage"
        );
    }

    /// Rounded corners clamp to the cell, and tiny cells fall back to a plain
    /// rectangle instead of a floating bar.
    #[test]
    fn caret_bands_stay_inside_and_round_only_roomy_cells() {
        for height in [2, 4, 6, 18] {
            for width in [2, 4, 6, 8] {
                let bands = caret_bands(0, 0, width, height);
                let radius = caret_radius(0, 0, width, height);
                assert_eq!(radius, 2.min((width - 2) / 2).min((height - 2) / 2).max(0));
                for (x0, y0, x1, y1) in bands {
                    assert!(x0 >= 0 && y0 >= 0 && x1 <= width && y1 <= height);
                    assert!(x1 >= x0 && y1 >= y0);
                }
                if radius == 0 {
                    assert_eq!(bands[0], (0, 0, width, height));
                    assert!(bands[1].0 == bands[1].2 && bands[2].0 == bands[2].2);
                } else {
                    assert_eq!(bands[1], (0, radius, width, height - radius));
                }
            }
        }
    }
}
