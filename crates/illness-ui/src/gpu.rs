//! GPU glyph and fill compositor for the terminal grid.
//!
//! The CPU [`crate::soft`] pass keeps base/cell backgrounds and
//! underline/strike decorations. Selection and search fills are solid quads
//! drawn here before the glyph quads. The block-caret fill is a solid quad
//! drawn after the glyph group so the caret cell's normal ink is covered, with
//! the inverted caret glyph on top of it; beam and underline carets are drawn
//! last. All of them avoid invalidating the CPU surface. Glyph quads sample a
//! dedicated atlas of grayscale coverage and color (premultiplied RGBA)
//! glyphs.
//!
//! Mask glyphs are one coverage byte per pixel and use ordinary premultiplied
//! alpha blending: `fg * coverage` over the destination, with coverage folded
//! into alpha. That has no per-channel blending and therefore no ClearType
//! fringing, and it composites correctly over translucent Mica/Acrylic
//! surfaces. Color glyphs (emoji) use premultiplied `One`/`OneMinusSrcAlpha`.
//! Both use nearest sampling and physical-pixel quad positions, so atlas
//! texels map 1:1 to screen pixels.
//!
//! Vertex data is cached by two content fingerprints (glyph content and
//! cursor/fill overlays) and uploaded into per-group three-slot grow-only
//! buffer rings. A blink or caret move therefore rebuilds and uploads only the
//! small overlay stream, never the full grid's glyph quads. Unchanged groups
//! rebuild and upload nothing. wgpu resources are created lazily in `prepare`
//! on the render thread. If the atlas overflows or shared state is poisoned,
//! [`GpuText::build_frame`] returns `None` and the caller keeps CPU text for
//! the whole frame.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use egui::{Color32, Rect};
use egui_wgpu::wgpu;
use egui_wgpu::{CallbackTrait, ScreenDescriptor};
use illness_core::CursorKind;
use illness_term::Snapshot;
use illness_term::snapshot::CellFlags;

use crate::design;
use crate::glyph::{CellMetrics, GlyphAtlas, GlyphStyle};
use crate::soft::{self, SurfaceSpec};
use crate::terminal::{cell_colors, dim, glyph_style, selection_ranges};

/// Side length of the GPU atlas in texels.
const ATLAS_SIZE: u32 = 2048;
/// Bytes per instanced quad: NDC rect (4×f32), atlas UV in texels (4×u16),
/// premultiplied RGBA8 color (4×u8).
const INSTANCE_SIZE: usize = 16 + 8 + 4;
/// Smallest vertex buffer allocation, so short frames do not churn buffers.
const MIN_VERTEX_BYTES: u64 = 4096;
/// Number of vertex buffers; one is uploaded while earlier ones may still be
/// read by submitted frames.
const SLOT_COUNT: usize = 3;
/// Padding strips and run-length-merged cell backgrounds. Glyph group, drawn first.
const LAYER_BG: usize = 0;
/// Grayscale mask glyphs. Glyph group.
const LAYER_MASK: usize = 1;
/// Color glyphs (emoji). Glyph group.
const LAYER_COLOR: usize = 2;
/// 1px underline and strikeout decorations. Glyph group.
const LAYER_DECORATIONS: usize = 3;
/// Selection and search quads. Overlay group, drawn under the glyphs.
const LAYER_FILLS: usize = 4;
/// The block caret's fill. Overlay group, drawn over the glyph group so the
/// caret cell's normal ink is covered before the inverted glyph lands.
const LAYER_CARET_FILL: usize = 5;
/// The inverted block-caret glyph, drawn over the caret fill but rebuilt with
/// the cursor.
const LAYER_CARET_MASK: usize = 6;
/// Beam and underline cursor fills are drawn over glyphs. Overlay group.
const LAYER_CURSOR: usize = 7;
const LAYER_COUNT: usize = 8;

/// Instance layers that only change with grid content.
const GLYPH_LAYERS: std::ops::Range<usize> = LAYER_BG..LAYER_DECORATIONS + 1;
/// Instance layers that change with fills or the cursor.
const OVERLAY_LAYERS: std::ops::Range<usize> = LAYER_FILLS..LAYER_COUNT;

/// Layers in paint order, bottom to top. Base/cell backgrounds sit beneath
/// everything; selection and search stay under the glyphs; decorations paint
/// above glyphs and beneath the block caret; then the inverted caret glyph and
/// beam/underline.
const STACK_ORDER: [usize; LAYER_COUNT] = [
    LAYER_BG,
    LAYER_FILLS,
    LAYER_MASK,
    LAYER_COLOR,
    LAYER_DECORATIONS,
    LAYER_CARET_FILL,
    LAYER_CARET_MASK,
    LAYER_CURSOR,
];

const SHADER: &str = r#"
struct InstanceInput {
    @location(0) rect: vec4<f32>,
    @location(1) uv_px: vec4<u32>,
    @location(2) color: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@group(0) @binding(0) var atlas: texture_2d<f32>;
@group(0) @binding(1) var atlas_sampler: sampler;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, in: InstanceInput) -> VertexOutput {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let corner = corners[vid];
    let pos = vec2<f32>(
        mix(in.rect.x, in.rect.z, corner.x),
        mix(in.rect.y, in.rect.w, corner.y),
    );
    let uv_px = vec2<f32>(
        mix(f32(in.uv_px.x), f32(in.uv_px.z), corner.x),
        mix(f32(in.uv_px.y), f32(in.uv_px.w), corner.y),
    );
    var out: VertexOutput;
    out.clip_position = vec4<f32>(pos, 0.0, 1.0);
    out.uv = uv_px / 2048.0;
    out.color = in.color;
    return out;
}

@fragment
fn fs_mask(in: VertexOutput) -> @location(0) vec4<f32> {
    // Mask glyphs store one coverage byte replicated across RGB with an opaque
    // alpha, so premultiplied alpha blending applies the same coverage to
    // every channel.
    let coverage = textureSample(atlas, atlas_sampler, in.uv).r;
    let alpha = in.color.a * coverage;
    return vec4<f32>(in.color.rgb * alpha, alpha);
}

@fragment
fn fs_color(in: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(atlas, atlas_sampler, in.uv) * in.color.a;
}

@fragment
fn fs_solid(in: VertexOutput) -> @location(0) vec4<f32> {
    // Instance colors are premultiplied by material and fill alpha.
    return in.color;
}
"#;

/// Cell metrics and DPI that a packed glyph's pixels were rasterized for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MetricsKey {
    width_px: u32,
    height_px: u32,
    baseline: u32,
    ppp: u32,
}

impl MetricsKey {
    fn new(metrics: CellMetrics, ppp: f32) -> Self {
        Self {
            width_px: metrics.width_px,
            height_px: metrics.height_px,
            baseline: metrics.baseline.to_bits(),
            ppp: ppp.to_bits(),
        }
    }
}

/// One glyph's placement inside the GPU atlas, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GlyphSlot {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    /// Offset from the cell's left edge to the glyph bitmap.
    left: i32,
    /// Offset from the cell's baseline up to the glyph bitmap's top.
    top: i32,
    color: bool,
}

/// A packed tile waiting to be copied into the atlas texture.
struct Upload {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

#[derive(Default)]
struct Shelf {
    x: u32,
    y: u32,
    row_height: u32,
}

impl Shelf {
    /// Reserves `width × height` plus one texel of trailing padding.
    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        let width = width.checked_add(1)?;
        let height = height.checked_add(1)?;
        if width > ATLAS_SIZE || height > ATLAS_SIZE {
            return None;
        }
        if self.x + width > ATLAS_SIZE {
            self.y += self.row_height;
            self.x = 0;
            self.row_height = 0;
        }
        if self.y + height > ATLAS_SIZE {
            return None;
        }
        let origin = (self.x, self.y);
        self.x += width;
        self.row_height = self.row_height.max(height);
        Some(origin)
    }
}

/// CPU-side packing state for the GPU atlas.
struct GlyphCache {
    slots: HashMap<(char, GlyphStyle), Option<GlyphSlot>>,
    shelf: Shelf,
    uploads: Vec<Upload>,
    metrics: Option<MetricsKey>,
    /// Bumped whenever existing UVs stop being valid.
    generation: u64,
    /// Sticky until the font metrics change; a partially packed frame must
    /// fall back to CPU text instead of silently dropping glyphs.
    overflowed: bool,
}

impl GlyphCache {
    fn new() -> Self {
        Self {
            slots: HashMap::new(),
            shelf: Shelf::default(),
            uploads: Vec::new(),
            metrics: None,
            generation: 1,
            overflowed: false,
        }
    }

    fn reset(&mut self) {
        self.slots.clear();
        self.shelf = Shelf::default();
        self.uploads.clear();
        self.overflowed = false;
        self.metrics = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Drops packed glyphs while keeping current metrics so the caller can
    /// repack the active frame once after shelf exhaustion.
    fn reset_for_repack(&mut self) {
        let metrics = self.metrics;
        self.reset();
        self.metrics = metrics;
    }

    /// Drops cached glyphs only when the rasterization geometry changes.
    /// Overflow is sticky until then so a broken frame does not rebuild the
    /// whole atlas on every repaint.
    fn begin_frame(&mut self, metrics: CellMetrics, ppp: f32) {
        let key = MetricsKey::new(metrics, ppp);
        if self.metrics != Some(key) {
            self.reset();
            self.metrics = Some(key);
        }
    }

    fn slot(&mut self, atlas: &mut GlyphAtlas, ch: char, style: GlyphStyle) -> Option<GlyphSlot> {
        let key = (ch, style);
        if let Some(cached) = self.slots.get(&key) {
            return *cached;
        }
        if self.overflowed {
            return None;
        }

        let glyph = atlas.soft_glyph(ch, style)?;
        if glyph.width == 0 || glyph.height == 0 {
            self.slots.insert(key, None);
            return None;
        }
        let Some((x, y)) = self.shelf.allocate(glyph.width, glyph.height) else {
            self.overflowed = true;
            log::warn!("GPU glyph atlas is full; using CPU text until the font or metrics change");
            return None;
        };

        let pixel_count = glyph.width as usize * glyph.height as usize;
        let mut data = Vec::with_capacity(pixel_count * 4);
        if glyph.color {
            let bytes = &glyph.data[..glyph.data.len().min(pixel_count * 4)];
            data.extend_from_slice(bytes);
            data.resize(pixel_count * 4, 0);
        } else {
            // Mask glyphs are one coverage byte per pixel. Replicate it into
            // RGB so the shader's `.r` sample and the debug dumps both show
            // neutral (equal-channel) coverage.
            for &coverage in glyph.data.iter().take(pixel_count) {
                data.extend_from_slice(&[coverage, coverage, coverage, 255]);
            }
            data.resize(pixel_count * 4, 0);
        }

        self.uploads.push(Upload {
            x,
            y,
            width: glyph.width,
            height: glyph.height,
            data,
        });
        let slot = GlyphSlot {
            x,
            y,
            width: glyph.width,
            height: glyph.height,
            left: glyph.left,
            top: glyph.top,
            color: glyph.color,
        };
        self.slots.insert(key, Some(slot));
        Some(slot)
    }
}

/// Content key and atlas generation for one independently rebuilt group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GroupKey {
    fingerprint: u64,
    generation: u64,
}

/// Which vertex groups a rebuild covers.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Rebuilt {
    glyph: bool,
    overlay: bool,
}

impl Rebuilt {
    fn any(self) -> bool {
        self.glyph || self.overlay
    }
}

/// Reusable vertex scratch layers plus the two assembled streams for one
/// frame.
///
/// `layers` keeps its capacity across rebuilds and the assembled buffers grow
/// to the high-water mark, so a changed group does not allocate a new buffer.
/// The glyph group ([`GLYPH_LAYERS`]) and the overlay group
/// ([`OVERLAY_LAYERS`]) are keyed separately: a blink or caret move rebuilds
/// and uploads only the overlay stream.
struct VertexStream {
    glyph_key: Option<GroupKey>,
    overlay_key: Option<GroupKey>,
    layers: [Vec<u8>; LAYER_COUNT],
    glyph: Vec<u8>,
    overlay: Vec<u8>,
    counts: [u32; LAYER_COUNT],
    glyph_slot: usize,
    overlay_slot: usize,
    glyph_rebuilds: u64,
    overlay_rebuilds: u64,
}

impl Default for VertexStream {
    fn default() -> Self {
        Self {
            glyph_key: None,
            overlay_key: None,
            layers: std::array::from_fn(|_| Vec::new()),
            glyph: Vec::new(),
            overlay: Vec::new(),
            counts: [0; LAYER_COUNT],
            glyph_slot: 0,
            overlay_slot: 0,
            glyph_rebuilds: 0,
            overlay_rebuilds: 0,
        }
    }
}

impl VertexStream {
    /// Rebuilds only the groups whose key or atlas generation changed. A
    /// glyph rebuild always rebuilds the overlay too, since both come from
    /// the same cell pass. Returns which groups now need uploading.
    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        glyph_fingerprint: u64,
        overlay_fingerprint: u64,
        generation: u64,
        surface_size: [u32; 2],
        material_alpha: u8,
        build: impl FnOnce(&mut VertexBuilder, Rebuilt),
    ) -> Rebuilt {
        let glyph_key = GroupKey {
            fingerprint: glyph_fingerprint,
            generation,
        };
        let overlay_key = GroupKey {
            fingerprint: overlay_fingerprint,
            generation,
        };
        let glyph_changed = self.glyph_key != Some(glyph_key);
        let rebuilt = Rebuilt {
            glyph: glyph_changed,
            overlay: glyph_changed || self.overlay_key != Some(overlay_key),
        };
        if !rebuilt.any() {
            return rebuilt;
        }

        let layers = std::mem::take(&mut self.layers);
        let mut builder = VertexBuilder::for_groups(surface_size, material_alpha, layers, rebuilt);
        build(&mut builder, rebuilt);
        let (counts, layers) = builder.finish();
        self.layers = layers;
        self.counts = counts;

        if rebuilt.glyph {
            self.glyph.clear();
            for index in GLYPH_LAYERS {
                self.glyph.extend_from_slice(&self.layers[index]);
            }
            self.glyph_key = Some(glyph_key);
            self.glyph_slot = (self.glyph_slot + 1) % SLOT_COUNT;
            self.glyph_rebuilds += 1;
        }
        if rebuilt.overlay {
            self.overlay.clear();
            for index in OVERLAY_LAYERS {
                self.overlay.extend_from_slice(&self.layers[index]);
            }
            self.overlay_key = Some(overlay_key);
            self.overlay_slot = (self.overlay_slot + 1) % SLOT_COUNT;
            self.overlay_rebuilds += 1;
        }
        rebuilt
    }

    /// Number of times the glyph group was rebuilt. Test observability.
    #[cfg(test)]
    fn glyph_rebuilds(&self) -> u64 {
        self.glyph_rebuilds
    }

    /// Number of times the overlay group was rebuilt. Test observability.
    #[cfg(test)]
    fn overlay_rebuilds(&self) -> u64 {
        self.overlay_rebuilds
    }

    /// Forgets the cached stream without releasing its capacity.
    fn invalidate(&mut self) {
        self.glyph_key = None;
        self.overlay_key = None;
        self.glyph.clear();
        self.overlay.clear();
        self.counts = [0; LAYER_COUNT];
    }
}

/// Builds the layered vertex stream for one terminal frame.
struct VertexBuilder {
    surface_size: [u32; 2],
    /// Material alpha (`0..=255`) for solid fills and selection tints. Glyph
    /// quads stay opaque so text over a translucent backdrop keeps full contrast.
    alpha: u8,
    layers: [Vec<u8>; LAYER_COUNT],
}

impl VertexBuilder {
    /// Clears every layer. Tests use this to build a whole frame at once.
    #[cfg(test)]
    fn new(surface_size: [u32; 2], material_alpha: u8, layers: [Vec<u8>; LAYER_COUNT]) -> Self {
        Self::for_groups(
            surface_size,
            material_alpha,
            layers,
            Rebuilt {
                glyph: true,
                overlay: true,
            },
        )
    }

    /// Clears only the layers of the groups being rebuilt, so an
    /// overlay-only rebuild keeps the glyph layers intact.
    fn for_groups(
        surface_size: [u32; 2],
        material_alpha: u8,
        mut layers: [Vec<u8>; LAYER_COUNT],
        rebuild: Rebuilt,
    ) -> Self {
        if rebuild.glyph {
            for index in GLYPH_LAYERS {
                layers[index].clear();
            }
        }
        if rebuild.overlay {
            for index in OVERLAY_LAYERS {
                layers[index].clear();
            }
        }
        Self {
            surface_size,
            alpha: material_alpha,
            layers,
        }
    }

    /// Emits one instanced quad for a glyph bitmap at physical pixel `x`,`y`.
    fn push_quad(&mut self, slot: GlyphSlot, x: i32, y: i32, fg: Color32) {
        let layer = if slot.color { LAYER_COLOR } else { LAYER_MASK };
        self.push_quad_to(slot, x, y, fg, layer);
    }

    /// Emits one glyph bitmap instance into an explicit layer. Callers must pick
    /// a mask layer for mask glyphs; color glyphs keep white instance colour.
    fn push_quad_to(&mut self, slot: GlyphSlot, x: i32, y: i32, fg: Color32, layer: usize) {
        let width = self.surface_size[0] as i32;
        let height = self.surface_size[1] as i32;
        if width <= 0 || height <= 0 || slot.width == 0 || slot.height == 0 {
            return;
        }
        let x1 = x + slot.width as i32;
        let y1 = y + slot.height as i32;
        if x1 <= 0 || y1 <= 0 || x >= width || y >= height {
            return;
        }

        let ndc_x0 = x as f32 / width as f32 * 2.0 - 1.0;
        let ndc_x1 = x1 as f32 / width as f32 * 2.0 - 1.0;
        let ndc_y0 = 1.0 - y as f32 / height as f32 * 2.0;
        let ndc_y1 = 1.0 - y1 as f32 / height as f32 * 2.0;

        let uv_px = [
            slot.x as u16,
            slot.y as u16,
            (slot.x + slot.width) as u16,
            (slot.y + slot.height) as u16,
        ];
        let color = if slot.color {
            [255, 255, 255, 255]
        } else {
            [fg.r(), fg.g(), fg.b(), 255]
        };
        push_instance(
            &mut self.layers[layer],
            [ndc_x0, ndc_y0, ndc_x1, ndc_y1],
            uv_px,
            color,
        );
    }

    /// Emits an axis-aligned solid rectangle instance in physical pixels.
    /// `opaque` quads (text cursor, decorations) keep their RGB and fill alpha
    /// but ignore the material; other fills are premultiplied by the material
    /// and fill alpha so Mica/Acrylic stays translucent.
    #[allow(clippy::too_many_arguments)]
    fn push_rect(
        &mut self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: Color32,
        layer: usize,
        opaque: bool,
    ) {
        let width = self.surface_size[0] as i32;
        let height = self.surface_size[1] as i32;
        let x0 = x0.clamp(0, width);
        let x1 = x1.clamp(0, width);
        let y0 = y0.clamp(0, height);
        let y1 = y1.clamp(0, height);
        if width <= 0 || height <= 0 || x1 <= x0 || y1 <= y0 {
            return;
        }

        let ndc_x0 = x0 as f32 / width as f32 * 2.0 - 1.0;
        let ndc_x1 = x1 as f32 / width as f32 * 2.0 - 1.0;
        let ndc_y0 = 1.0 - y0 as f32 / height as f32 * 2.0;
        let ndc_y1 = 1.0 - y1 as f32 / height as f32 * 2.0;

        // `Color32` stores premultiplied channels, so read straight sRGB back
        // before applying fill/material alpha; otherwise translucent fills are
        // premultiplied twice and their tint squares.
        let [red, green, blue, fill_alpha] = color.to_srgba_unmultiplied();
        let eff_alpha = if opaque {
            u32::from(fill_alpha)
        } else {
            (u32::from(fill_alpha) * u32::from(self.alpha) + 127) / 255
        };
        let premul = |c: u8| ((u32::from(c) * eff_alpha + 127) / 255).min(255) as u8;
        let rgba = [premul(red), premul(green), premul(blue), eff_alpha as u8];
        push_instance(
            &mut self.layers[layer],
            [ndc_x0, ndc_y0, ndc_x1, ndc_y1],
            [0, 0, 0, 0],
            rgba,
        );
    }

    /// Emits a caret rectangle whose corners are rounded by the shared
    /// [`soft::caret_bands`] split, so the GPU and software paths cover the
    /// same pixels. A cell too small to round becomes a plain rectangle.
    ///
    /// The two paths differ only in how the last few percent of the fill
    /// composites. Here the quad keeps the caret coverage as its alpha and
    /// blends it over the soft texture, so the uncovered remainder is whatever
    /// that texture holds (material tint or selection). The software path bakes
    /// the same mix into an opaque pixel. Both land 92% toward the cursor
    /// colour, and neither needs extra blend state: the shared premultiplied
    /// pipeline handles both.
    ///
    /// Antialiased edges of a masked glyph under a block caret keep a small
    /// fringe by design: the fill covers them at [`soft::CURSOR_COVERAGE`], so
    /// the residual ink is the uncovered few percent. The CPU compositor has
    /// the same behaviour, since it also paints the caret over the glyph ink.
    #[allow(clippy::too_many_arguments)]
    fn push_caret_rect(
        &mut self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: Color32,
        layer: usize,
        opaque: bool,
    ) {
        for (bx0, by0, bx1, by1) in soft::caret_bands(x0, y0, x1, y1) {
            self.push_rect(bx0, by0, bx1, by1, color, layer, opaque);
        }
    }

    fn finish(self) -> ([u32; LAYER_COUNT], [Vec<u8>; LAYER_COUNT]) {
        let counts = std::array::from_fn(|index| (self.layers[index].len() / INSTANCE_SIZE) as u32);
        (counts, self.layers)
    }
}

fn push_instance(target: &mut Vec<u8>, rect: [f32; 4], uv_px: [u16; 4], color: [u8; 4]) {
    for value in rect {
        target.extend_from_slice(&value.to_le_bytes());
    }
    for value in uv_px {
        target.extend_from_slice(&value.to_le_bytes());
    }
    target.extend_from_slice(&color);
}

#[allow(clippy::too_many_arguments)]
fn push_glyph(
    builder: &mut VertexBuilder,
    cache: &mut GlyphCache,
    atlas: &mut GlyphAtlas,
    ch: char,
    style: GlyphStyle,
    cell_x: i32,
    cell_y: i32,
    baseline: i32,
    fg: Color32,
) {
    let Some(slot) = cache.slot(atlas, ch, style) else {
        return;
    };
    builder.push_quad(slot, cell_x + slot.left, cell_y + baseline - slot.top, fg);
}

/// True when the block caret's cell paints a colour glyph. Such a glyph stays
/// in the colour layer, so the caret fill must be drawn under the glyph group
/// or it would ghost the emoji with a bright ring in the fill's inset.
fn caret_glyph_is_color(
    cache: &mut GlyphCache,
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
) -> bool {
    let Some((col, row)) = soft::cursor_cell(snapshot, spec.cols, spec.rows) else {
        return false;
    };
    let Some(cell) = snapshot.cell(col, row) else {
        return false;
    };
    if cell.flags.intersects(
        CellFlags::HIDDEN | CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER,
    ) || cell.ch == ' '
    {
        return false;
    }
    cache
        .slot(atlas, cell.ch, glyph_style(cell.flags))
        .is_some_and(|slot| slot.color)
}

/// Draws selection, search, and cursor fills as solid quads.
fn build_fills(
    builder: &mut VertexBuilder,
    cache: &mut GlyphCache,
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
    metrics: CellMetrics,
) {
    let cell_width = metrics.width_px as i32;
    let cell_height = metrics.height_px as i32;
    if cell_width <= 0 || cell_height <= 0 || spec.cols == 0 || spec.rows == 0 {
        return;
    }
    let origin = (spec.padding.max(0.0) * spec.ppp).round() as i32;

    for (row, start, end) in selection_ranges(snapshot, spec.cols, spec.rows) {
        if start >= end {
            continue;
        }
        builder.push_rect(
            origin + start as i32 * cell_width,
            origin + row as i32 * cell_height,
            origin + end as i32 * cell_width,
            origin + (row as i32 + 1) * cell_height,
            spec.tokens.selection,
            LAYER_FILLS,
            false,
        );
    }

    if let Some(search) = spec.search {
        let mut push_span = |span: illness_term::CellSpan, alpha| {
            if span.row >= spec.rows {
                return;
            }
            let start = span.start_col.min(spec.cols);
            let end = span.end_col.min(spec.cols);
            if start >= end {
                return;
            }
            let highlight = Color32::from_rgba_unmultiplied(
                spec.tokens.accent.r(),
                spec.tokens.accent.g(),
                spec.tokens.accent.b(),
                alpha,
            );
            builder.push_rect(
                origin + start as i32 * cell_width,
                origin + span.row as i32 * cell_height,
                origin + end as i32 * cell_width,
                origin + (span.row as i32 + 1) * cell_height,
                highlight,
                LAYER_FILLS,
                false,
            );
        };
        for span in search
            .matches
            .iter()
            .copied()
            .filter(|span| !search.active_spans.contains(span))
        {
            push_span(span, soft::SEARCH_ALPHA);
        }
        for active in search.active_spans.iter().copied() {
            push_span(active, soft::ACTIVE_SEARCH_ALPHA);
        }
    }

    if !spec.show_cursor || spec.cols == 0 || spec.rows == 0 {
        return;
    }
    let Some((col, row)) = soft::cursor_cell(snapshot, spec.cols, spec.rows) else {
        return;
    };
    let wide = snapshot
        .cell(col, row)
        .is_some_and(|cell| cell.flags.contains(CellFlags::WIDE_CHAR));
    let x0 = origin + col as i32 * cell_width;
    let y0 = origin + row as i32 * cell_height;
    let x1 = x0 + if wide { cell_width * 2 } else { cell_width };
    let y1 = y0 + cell_height;
    let (cx0, cy0, cx1, cy1) = soft::cursor_bounds(x0, y0, x1, y1);
    let color = design::color(spec.theme.cursor);
    let [red, green, blue, _] = color.to_srgba_unmultiplied();
    let caret = Color32::from_rgba_unmultiplied(red, green, blue, soft::CURSOR_COVERAGE);
    match snapshot.cursor.kind {
        CursorKind::Block => {
            // A colour glyph lives in the glyph group, which always paints above
            // this layer, so the fill goes under it and the emoji stays on top.
            // Masked glyphs keep the fill above their normal ink.
            let layer = if caret_glyph_is_color(cache, atlas, snapshot, spec) {
                LAYER_FILLS
            } else {
                LAYER_CARET_FILL
            };
            builder.push_caret_rect(cx0, cy0, cx1, cy1, caret, layer, true);
        }
        CursorKind::Beam => {
            let width = 2.min(cx1 - cx0).max(1);
            builder.push_rect(cx0, cy0, cx0 + width, cy1, color, LAYER_CURSOR, true);
        }
        CursorKind::Underline => {
            let thickness = 2.min(cy1 - cy0).max(1);
            builder.push_rect(cx0, cy1 - thickness, cx1, cy1, color, LAYER_CURSOR, true);
        }
    }
}

/// Emits non-overlapping background quads covering the entire surface exactly
/// once so Mica/Acrylic material alpha is never double-applied.
fn build_backgrounds(
    builder: &mut VertexBuilder,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
    metrics: CellMetrics,
) {
    let sw = builder.surface_size[0] as i32;
    let sh = builder.surface_size[1] as i32;
    let base = design::color(spec.theme.bg);
    let cell_width = metrics.width_px as i32;
    let cell_height = metrics.height_px as i32;
    if cell_width <= 0 || cell_height <= 0 || spec.cols == 0 || spec.rows == 0 {
        builder.push_rect(0, 0, sw, sh, base, LAYER_BG, false);
        return;
    }

    let origin = (spec.padding.max(0.0) * spec.ppp).round() as i32;
    let grid_x0 = origin.clamp(0, sw);
    let grid_y0 = origin.clamp(0, sh);
    let grid_x1 = (origin + spec.cols as i32 * cell_width).clamp(grid_x0, sw);
    let grid_y1 = (origin + spec.rows as i32 * cell_height).clamp(grid_y0, sh);

    // 4 non-overlapping padding border strips around the grid.
    builder.push_rect(0, 0, sw, grid_y0, base, LAYER_BG, false);
    builder.push_rect(0, grid_y1, sw, sh, base, LAYER_BG, false);
    builder.push_rect(0, grid_y0, grid_x0, grid_y1, base, LAYER_BG, false);
    builder.push_rect(grid_x1, grid_y0, sw, grid_y1, base, LAYER_BG, false);

    // Run-length-merged horizontal spans per row; consecutive all-base rows merge.
    let mut base_run_start: Option<usize> = None;
    for row in 0..spec.rows {
        let mut all_base = true;
        let y0 = origin + row as i32 * cell_height;
        let y1 = y0 + cell_height;
        let mut col = 0;
        let mut row_spans: Vec<(usize, usize, Color32)> = Vec::new();
        while col < spec.cols {
            let bg = snapshot
                .cell(col, row)
                .map(|cell| cell_colors(cell, spec.theme).1)
                .unwrap_or(base);
            if bg != base {
                all_base = false;
            }
            let start = col;
            col += 1;
            while col < spec.cols {
                let next_bg = snapshot
                    .cell(col, row)
                    .map(|cell| cell_colors(cell, spec.theme).1)
                    .unwrap_or(base);
                if next_bg == bg {
                    col += 1;
                } else {
                    break;
                }
            }
            row_spans.push((start, col, bg));
        }

        if all_base {
            base_run_start.get_or_insert(row);
        } else {
            if let Some(start_row) = base_run_start.take() {
                builder.push_rect(
                    origin,
                    origin + start_row as i32 * cell_height,
                    origin + spec.cols as i32 * cell_width,
                    y0,
                    base,
                    LAYER_BG,
                    false,
                );
            }
            for (start, end, bg) in row_spans {
                builder.push_rect(
                    origin + start as i32 * cell_width,
                    y0,
                    origin + end as i32 * cell_width,
                    y1,
                    bg,
                    LAYER_BG,
                    false,
                );
            }
        }
    }
    if let Some(start_row) = base_run_start {
        builder.push_rect(
            origin,
            origin + start_row as i32 * cell_height,
            origin + spec.cols as i32 * cell_width,
            origin + spec.rows as i32 * cell_height,
            base,
            LAYER_BG,
            false,
        );
    }
}

/// Builds backgrounds, glyph quads, and underline/strikeout decorations for
/// the visible grid. Cursor-independent: the block caret's inverted glyph
/// lives in the overlay group.
fn build_vertices(
    builder: &mut VertexBuilder,
    cache: &mut GlyphCache,
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
) {
    let metrics = atlas.metrics();
    build_backgrounds(builder, snapshot, spec, metrics);
    let cell_width = metrics.width_px as i32;
    let cell_height = metrics.height_px as i32;
    if cell_width <= 0 || cell_height <= 0 {
        return;
    }
    let origin = (spec.padding.max(0.0) * spec.ppp).round() as i32;
    let baseline = (metrics.baseline * spec.ppp).round() as i32;

    for row in 0..spec.rows {
        for col in 0..spec.cols {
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
                dim(fg)
            } else {
                fg
            };
            let style = glyph_style(flags);
            let cell_x = origin + col as i32 * cell_width;
            let cell_y = origin + row as i32 * cell_height;

            if cell.ch != ' ' {
                push_glyph(
                    builder, cache, atlas, cell.ch, style, cell_x, cell_y, baseline, fg,
                );
            }
            for &mark in snapshot.zero_width(cell) {
                push_glyph(
                    builder, cache, atlas, mark, style, cell_x, cell_y, baseline, fg,
                );
            }
            if has_decoration {
                let x1 = if flags.contains(CellFlags::WIDE_CHAR) {
                    cell_x + cell_width * 2
                } else {
                    cell_x + cell_width
                };
                let y1 = cell_y + cell_height;
                if flags.intersects(CellFlags::ALL_UNDERLINES) {
                    builder.push_rect(cell_x, y1 - 1, x1, y1, fg, LAYER_DECORATIONS, true);
                }
                if flags.contains(CellFlags::STRIKEOUT) {
                    let y = cell_y + cell_height / 2;
                    builder.push_rect(cell_x, y, x1, y + 1, fg, LAYER_DECORATIONS, true);
                }
            }
        }
    }
}

/// Emits the block caret's inverted glyph into the overlay group. It is drawn
/// after the glyph group so it covers the caret cell's normal ink, and it
/// rebuilds with the cursor instead of the grid.
fn build_caret_glyph(
    builder: &mut VertexBuilder,
    cache: &mut GlyphCache,
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
) {
    if !spec.show_cursor
        || snapshot.cursor.kind != CursorKind::Block
        || spec.cols == 0
        || spec.rows == 0
    {
        return;
    }
    let metrics = atlas.metrics();
    let Some((col, row)) = soft::cursor_cell(snapshot, spec.cols, spec.rows) else {
        return;
    };
    let Some(cell) = snapshot.cell(col, row) else {
        return;
    };
    if cell.flags.intersects(
        CellFlags::HIDDEN | CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER,
    ) || cell.ch == ' '
    {
        return;
    }

    let origin = (spec.padding.max(0.0) * spec.ppp).round() as i32;
    let baseline = (metrics.baseline * spec.ppp).round() as i32;
    // The fill is inset; the inverted glyph stays at the cell origin so a
    // blink never shifts it by a pixel.
    let cell_x = origin + col as i32 * metrics.width_px as i32;
    let cell_y = origin + row as i32 * metrics.height_px as i32;
    let fg = design::color(spec.theme.bg);
    let style = glyph_style(cell.flags);

    if let Some(slot) = cache.slot(atlas, cell.ch, style)
        && !slot.color
    {
        builder.push_quad_to(
            slot,
            cell_x + slot.left,
            cell_y + baseline - slot.top,
            fg,
            LAYER_CARET_MASK,
        );
    }
    for &mark in snapshot.zero_width(cell) {
        if let Some(slot) = cache.slot(atlas, mark, style)
            && !slot.color
        {
            builder.push_quad_to(
                slot,
                cell_x + slot.left,
                cell_y + baseline - slot.top,
                fg,
                LAYER_CARET_MASK,
            );
        }
    }
}

/// Shared GPU state and the CPU atlas that feeds it.
pub struct GpuText {
    target_format: wgpu::TextureFormat,
    max_buffer_size: u64,
    state: Mutex<State>,
    failed: AtomicBool,
}

struct State {
    cache: GlyphCache,
    stream: VertexStream,
    buffers: VertexBuffers,
    /// Slot and key currently present in each group's buffer. Frames that egui
    /// never rendered must not look uploaded.
    uploaded: Uploaded,
    resources: Option<Resources>,
}

/// Grow-only ring slots, one per independently uploaded group.
#[derive(Default)]
struct VertexBuffers {
    glyph: Vec<Option<VertexBuffer>>,
    overlay: Vec<Option<VertexBuffer>>,
}

/// One group's ring slot and the frame key it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GroupUpload {
    slot: usize,
    key: GroupKey,
}

/// What each group's buffer ring currently holds. Groups are tracked apart so
/// a deferred upload never hides a ready one.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Uploaded {
    glyph: Option<GroupUpload>,
    overlay: Option<GroupUpload>,
}

/// What `prepare` does with one group on this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UploadPlan {
    /// The ring slot already holds this frame's vertices.
    Skip,
    /// The CPU stream still matches the frame; copy it into the ring slot.
    Upload,
    /// The stream moved on; leave the GPU buffer and upload state untouched.
    Defer,
}

/// Decides whether one group needs uploading. The CPU stream must still match
/// the frame's key and size, otherwise the copy would draw another frame's
/// vertices.
fn upload_plan(
    previous: Option<GroupUpload>,
    slot: usize,
    key: GroupKey,
    stream_key: Option<GroupKey>,
    stream_len: u64,
    frame_len: u64,
) -> UploadPlan {
    if previous == Some(GroupUpload { slot, key }) {
        return UploadPlan::Skip;
    }
    if stream_key == Some(key) && stream_len == frame_len {
        UploadPlan::Upload
    } else {
        UploadPlan::Defer
    }
}

impl GpuText {
    /// Wraps the device that eframe created for the window.
    pub fn new(render_state: &egui_wgpu::RenderState) -> Self {
        Self {
            target_format: render_state.target_format,
            max_buffer_size: render_state.device.limits().max_buffer_size,
            state: Mutex::new(State {
                cache: GlyphCache::new(),
                stream: VertexStream::default(),
                buffers: VertexBuffers::default(),
                uploaded: Uploaded::default(),
                resources: None,
            }),
            failed: AtomicBool::new(false),
        }
    }

    /// Invalidates every packed glyph. Call after swapping the font face.
    pub fn reset(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.cache.reset();
            state.stream.invalidate();
            state.uploaded = Uploaded::default();
        }
    }

    /// Whether the compositor has permanently disabled itself.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// Packs missing glyphs and produces this frame's callback. `None` means
    /// the caller must keep CPU glyphs instead.
    pub fn build_frame(
        self: &Arc<Self>,
        atlas: &mut GlyphAtlas,
        snapshot: &Snapshot,
        spec: &SurfaceSpec<'_>,
    ) -> Option<GpuFrame> {
        if self.failed() {
            return None;
        }
        let surface_size = soft::surface_size(spec.rect, spec.ppp)?;
        let surface_size = [surface_size[0] as u32, surface_size[1] as u32];
        let metrics = atlas.metrics();
        let Ok(mut state) = self.state.lock() else {
            self.failed.store(true, Ordering::Relaxed);
            log::warn!("GPU text state is poisoned; falling back to the CPU compositor");
            return None;
        };

        state.cache.begin_frame(metrics, spec.ppp);
        let forced_overflow = {
            #[cfg(debug_assertions)]
            {
                std::env::var_os("ILLNESS_FORCE_GPU_ATLAS_OVERFLOW").is_some()
            }
            #[cfg(not(debug_assertions))]
            {
                false
            }
        };
        if forced_overflow {
            state.cache.shelf.y = ATLAS_SIZE;
        }
        // Clear any overflow from a previous frame unless fault injection is on
        // so future frames can recover once content fits again.
        if state.cache.overflowed && !forced_overflow {
            state.cache.reset_for_repack();
            state.stream.invalidate();
        }

        let (glyph_fingerprint, overlay_fingerprint) = soft::group_fingerprints(snapshot, spec);
        let material_alpha = design::material_alpha(spec.material);
        let started = Instant::now();
        let mut generation = state.cache.generation;
        let mut repacked = false;

        loop {
            let rebuilt = {
                let State { cache, stream, .. } = &mut *state;
                stream.update(
                    glyph_fingerprint,
                    overlay_fingerprint,
                    generation,
                    surface_size,
                    material_alpha,
                    |builder, rebuild| {
                        if rebuild.glyph {
                            build_vertices(builder, cache, atlas, snapshot, spec);
                        }
                        if rebuild.overlay {
                            build_fills(builder, cache, atlas, snapshot, spec, metrics);
                            build_caret_glyph(builder, cache, atlas, snapshot, spec);
                        }
                    },
                )
            };
            if rebuilt.any() && log::log_enabled!(log::Level::Debug) {
                log::debug!(
                    "gpu frame rebuild glyphs={} ({}) overlay={} ({}) in {:?}",
                    rebuilt.glyph,
                    state.stream.glyph.len(),
                    rebuilt.overlay,
                    state.stream.overlay.len(),
                    started.elapsed()
                );
            }

            if state.cache.overflowed {
                if !repacked && !forced_overflow {
                    repacked = true;
                    state.cache.reset_for_repack();
                    state.stream.invalidate();
                    generation = state.cache.generation;
                    log::info!("GPU glyph atlas full; repacking active frame");
                    continue;
                }
                state.stream.invalidate();
                return None;
            }
            break;
        }

        let glyph_bytes = state.stream.glyph.len() as u64;
        let overlay_bytes = state.stream.overlay.len() as u64;
        if !buffer_size_allowed(glyph_bytes, self.max_buffer_size)
            || !buffer_size_allowed(overlay_bytes, self.max_buffer_size)
        {
            log::warn!(
                "GPU vertex stream exceeds device max_buffer_size ({}); using CPU text for this frame",
                self.max_buffer_size
            );
            state.stream.invalidate();
            return None;
        }

        Some(GpuFrame {
            shared: Arc::clone(self),
            glyph_slot: state.stream.glyph_slot,
            glyph_fingerprint,
            glyph_bytes,
            overlay_slot: state.stream.overlay_slot,
            overlay_fingerprint,
            overlay_bytes,
            generation,
            counts: state.stream.counts,
        })
    }
}

struct VertexBuffer {
    buffer: wgpu::Buffer,
    size: u64,
}

/// One frame's quads. The paint callback owns it until egui renders.
pub struct GpuFrame {
    shared: Arc<GpuText>,
    glyph_slot: usize,
    glyph_fingerprint: u64,
    glyph_bytes: u64,
    overlay_slot: usize,
    overlay_fingerprint: u64,
    overlay_bytes: u64,
    generation: u64,
    counts: [u32; LAYER_COUNT],
}

impl GpuFrame {
    /// True when there is nothing to draw (blank grid, or every glyph failed
    /// to pack).
    pub fn is_empty(&self) -> bool {
        self.counts.iter().all(|&count| count == 0)
    }

    /// Converts the frame into an egui paint callback over `rect`.
    pub fn into_shape(self, rect: Rect) -> egui::Shape {
        egui::Shape::Callback(egui_wgpu::Callback::new_paint_callback(rect, self))
    }
}

impl CallbackTrait for GpuFrame {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        _callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if self.is_empty() || self.shared.failed() {
            return Vec::new();
        }
        let Ok(mut state) = self.shared.state.lock() else {
            self.shared.failed.store(true, Ordering::Relaxed);
            return Vec::new();
        };
        if state.cache.generation != self.generation {
            return Vec::new();
        }

        if state.resources.is_none() {
            state.resources = Some(Resources::new(
                device,
                self.shared.target_format,
                self.generation,
            ));
            log::info!("GPU text atlas and pipelines created");
        }
        let uploads = std::mem::take(&mut state.cache.uploads);
        if let Some(resources) = state.resources.as_mut() {
            if resources.generation != self.generation {
                resources.rebuild_atlas(device, self.generation);
            }
            for upload in &uploads {
                resources.upload(queue, upload);
            }
        }

        let glyph_key = GroupKey {
            fingerprint: self.glyph_fingerprint,
            generation: self.generation,
        };
        let overlay_key = GroupKey {
            fingerprint: self.overlay_fingerprint,
            generation: self.generation,
        };
        let (glyph_plan, overlay_plan) = {
            let stream = &state.stream;
            (
                upload_plan(
                    state.uploaded.glyph,
                    self.glyph_slot,
                    glyph_key,
                    stream.glyph_key,
                    stream.glyph.len() as u64,
                    self.glyph_bytes,
                ),
                upload_plan(
                    state.uploaded.overlay,
                    self.overlay_slot,
                    overlay_key,
                    stream.overlay_key,
                    stream.overlay.len() as u64,
                    self.overlay_bytes,
                ),
            )
        };
        // Each group uploads on its own: a deferred overlay must not block a
        // ready glyph upload, and each keeps its own `uploaded` slot.
        let (glyph_uploaded, overlay_uploaded) = {
            let State {
                stream, buffers, ..
            } = &mut *state;
            let glyph_uploaded = glyph_plan == UploadPlan::Upload
                && upload_vertices(
                    device,
                    queue,
                    &mut buffers.glyph,
                    self.glyph_slot,
                    &stream.glyph,
                );
            let overlay_uploaded = overlay_plan == UploadPlan::Upload
                && upload_vertices(
                    device,
                    queue,
                    &mut buffers.overlay,
                    self.overlay_slot,
                    &stream.overlay,
                );
            (glyph_uploaded, overlay_uploaded)
        };
        if glyph_uploaded {
            state.uploaded.glyph = Some(GroupUpload {
                slot: self.glyph_slot,
                key: glyph_key,
            });
        }
        if overlay_uploaded {
            state.uploaded.overlay = Some(GroupUpload {
                slot: self.overlay_slot,
                key: overlay_key,
            });
        }
        Vec::new()
    }

    fn paint(
        &self,
        info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        _callback_resources: &egui_wgpu::CallbackResources,
    ) {
        if self.is_empty() || self.shared.failed() {
            return;
        }
        let Ok(state) = self.shared.state.lock() else {
            return;
        };
        let Some(resources) = state.resources.as_ref() else {
            return;
        };
        if state.cache.generation != self.generation || resources.generation != self.generation {
            return;
        }
        let glyph_key = GroupKey {
            fingerprint: self.glyph_fingerprint,
            generation: self.generation,
        };
        let overlay_key = GroupKey {
            fingerprint: self.overlay_fingerprint,
            generation: self.generation,
        };
        // A group whose stream slot moved on is not on the GPU; skip it rather
        // than drawing whatever a previous frame left in that ring slot.
        let glyph_ready = state.uploaded.glyph
            == Some(GroupUpload {
                slot: self.glyph_slot,
                key: glyph_key,
            });
        let overlay_ready = state.uploaded.overlay
            == Some(GroupUpload {
                slot: self.overlay_slot,
                key: overlay_key,
            });
        let glyph_buffer = glyph_ready
            .then(|| {
                state
                    .buffers
                    .glyph
                    .get(self.glyph_slot)
                    .and_then(Option::as_ref)
            })
            .flatten();
        let overlay_buffer = overlay_ready
            .then(|| {
                state
                    .buffers
                    .overlay
                    .get(self.overlay_slot)
                    .and_then(Option::as_ref)
            })
            .flatten();

        // egui already set the viewport to the callback rect. Restrict the
        // draw to the widget's clip rect; the next egui primitive resets both.
        let clip = info.clip_rect_in_pixels();
        let screen = info.screen_size_px;
        let left = clip.left_px.clamp(0, screen[0] as i32) as u32;
        let top = clip.top_px.clamp(0, screen[1] as i32) as u32;
        let right = (clip.left_px + clip.width_px).clamp(0, screen[0] as i32) as u32;
        let bottom = (clip.top_px + clip.height_px).clamp(0, screen[1] as i32) as u32;
        if right <= left || bottom <= top {
            return;
        }
        render_pass.set_scissor_rect(left, top, right - left, bottom - top);
        render_pass.set_bind_group(0, &resources.bind_group, &[]);

        // Draw order decides stacking, not buffer order. The overlay stream
        // holds its layers in ascending layer index, which is exactly their
        // position in `STACK_ORDER`.
        let mut overlay_offset = 0;
        let mut glyph_offset = 0;
        for &layer in &STACK_ORDER {
            let count = self.counts[layer];
            let (buffer, start) = if OVERLAY_LAYERS.contains(&layer) {
                let start = overlay_offset;
                overlay_offset += count;
                (overlay_buffer.as_ref(), start)
            } else {
                let start = glyph_offset;
                glyph_offset += count;
                (glyph_buffer.as_ref(), start)
            };
            let Some(buffer) = buffer else {
                continue;
            };
            if count == 0 {
                continue;
            }
            render_pass.set_vertex_buffer(0, buffer.buffer.slice(..));
            match layer {
                LAYER_MASK | LAYER_CARET_MASK => {
                    render_pass.set_pipeline(&resources.mask_pipeline);
                }
                LAYER_COLOR => {
                    render_pass.set_pipeline(&resources.color_pipeline);
                }
                _ => {
                    render_pass.set_pipeline(&resources.solid_pipeline);
                }
            }
            render_pass.draw(0..6, start..start + count);
        }
    }
}

fn buffer_size_allowed(needed: u64, max_buffer_size: u64) -> bool {
    needed <= max_buffer_size
}

fn allocated_vertex_buffer_size(needed: u64, max_buffer_size: u64) -> Option<u64> {
    if !buffer_size_allowed(needed, max_buffer_size) {
        return None;
    }
    Some(
        needed
            .max(MIN_VERTEX_BYTES)
            .checked_next_power_of_two()
            .unwrap_or(max_buffer_size)
            .min(max_buffer_size),
    )
}

/// Creates or grows one ring slot and uploads `data` into it.
/// Returns `false` if `needed` exceeds the device's `max_buffer_size`.
fn upload_vertices(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    buffers: &mut Vec<Option<VertexBuffer>>,
    slot: usize,
    data: &[u8],
) -> bool {
    let needed = data.len() as u64;
    let max_buffer_size = device.limits().max_buffer_size;
    let Some(size) = allocated_vertex_buffer_size(needed, max_buffer_size) else {
        log::warn!("GPU vertex upload ({needed} B) exceeds max_buffer_size ({max_buffer_size} B)");
        return false;
    };
    if buffers.len() <= slot {
        buffers.resize_with(slot + 1, || None);
    }
    let needs_buffer = buffers[slot]
        .as_ref()
        .is_none_or(|buffer| buffer.size < needed);
    if needs_buffer {
        buffers[slot] = Some(VertexBuffer {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("illness-gpu-text-vertices"),
                size,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            size,
        });
    }
    if let Some(Some(buffer)) = buffers.get(slot)
        && !data.is_empty()
    {
        queue.write_buffer(&buffer.buffer, 0, data);
    }
    true
}

/// Mask blending: premultiplied `fg * coverage` over the destination.
fn mask_blend_state() -> wgpu::BlendState {
    wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING
}

struct Resources {
    bind_group: wgpu::BindGroup,
    bind_group_layout: wgpu::BindGroupLayout,
    mask_pipeline: wgpu::RenderPipeline,
    solid_pipeline: wgpu::RenderPipeline,
    color_pipeline: wgpu::RenderPipeline,
    texture: wgpu::Texture,
    generation: u64,
}

impl Resources {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat, generation: u64) -> Self {
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("illness-gpu-text-bind-group-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("illness-gpu-text-pipeline-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("illness-gpu-text-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let vertex_buffers = [Some(wgpu::VertexBufferLayout {
            array_stride: INSTANCE_SIZE as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x4,
                    offset: 0,
                    shader_location: 0,
                },
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Uint16x4,
                    offset: 16,
                    shader_location: 1,
                },
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Unorm8x4,
                    offset: 24,
                    shader_location: 2,
                },
            ],
        })];

        let mask_pipeline = create_pipeline(
            device,
            format,
            &pipeline_layout,
            &shader,
            &vertex_buffers,
            "fs_mask",
            mask_blend_state(),
            "illness-gpu-text-mask-pipeline",
        );
        let color_pipeline = create_pipeline(
            device,
            format,
            &pipeline_layout,
            &shader,
            &vertex_buffers,
            "fs_color",
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "illness-gpu-text-color-pipeline",
        );
        let solid_pipeline = create_pipeline(
            device,
            format,
            &pipeline_layout,
            &shader,
            &vertex_buffers,
            "fs_solid",
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "illness-gpu-text-solid-pipeline",
        );

        let texture = create_atlas_texture(device);
        let sampler = create_sampler(device);
        let bind_group = create_bind_group(device, &bind_group_layout, &texture, &sampler);

        Self {
            bind_group,
            bind_group_layout,
            mask_pipeline,
            solid_pipeline,
            color_pipeline,
            texture,
            generation,
        }
    }

    /// Replaces the atlas with a zeroed texture after the cache was reset.
    fn rebuild_atlas(&mut self, device: &wgpu::Device, generation: u64) {
        let texture = create_atlas_texture(device);
        let sampler = create_sampler(device);
        self.bind_group = create_bind_group(device, &self.bind_group_layout, &texture, &sampler);
        self.texture = texture;
        self.generation = generation;
    }

    fn upload(&self, queue: &wgpu::Queue, upload: &Upload) {
        if upload.width == 0 || upload.height == 0 || upload.data.is_empty() {
            return;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: upload.x,
                    y: upload.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &upload.data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(upload.width * 4),
                rows_per_image: Some(upload.height),
            },
            wgpu::Extent3d {
                width: upload.width,
                height: upload.height,
                depth_or_array_layers: 1,
            },
        );
    }
}

fn create_atlas_texture(device: &wgpu::Device) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("illness-gpu-text-atlas"),
        size: wgpu::Extent3d {
            width: ATLAS_SIZE,
            height: ATLAS_SIZE,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn create_sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("illness-gpu-text-sampler"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        ..Default::default()
    })
}

fn create_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    texture: &wgpu::Texture,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("illness-gpu-text-bind-group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

#[allow(clippy::too_many_arguments)]
fn create_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    vertex_buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
    fragment_entry: &str,
    blend: wgpu::BlendState,
    label: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: vertex_buffers,
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// Rasterized glyph quads for a small snapshot, without a wgpu device. Used by
/// the vertex/atlas tests.
#[cfg(test)]
pub(crate) fn test_vertices(
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
) -> (Vec<u8>, u32, u32) {
    let surface_size = soft::surface_size(spec.rect, spec.ppp).expect("surface size");
    let surface_size = [surface_size[0] as u32, surface_size[1] as u32];
    let mut cache = GlyphCache::new();
    cache.begin_frame(atlas.metrics(), spec.ppp);
    let mut builder = VertexBuilder::new(surface_size, 255, std::array::from_fn(|_| Vec::new()));
    build_vertices(&mut builder, &mut cache, atlas, snapshot, spec);
    let (counts, layers) = builder.finish();
    let mut vertices = Vec::new();
    vertices.extend_from_slice(&layers[LAYER_MASK]);
    vertices.extend_from_slice(&layers[LAYER_COLOR]);
    (vertices, counts[LAYER_MASK], counts[LAYER_COLOR])
}

#[cfg(test)]
fn test_layers(
    atlas: &mut GlyphAtlas,
    snapshot: &Snapshot,
    spec: &SurfaceSpec<'_>,
    fills: bool,
) -> (Vec<u8>, [u32; LAYER_COUNT]) {
    let surface_size = soft::surface_size(spec.rect, spec.ppp).expect("surface size");
    let surface_size = [surface_size[0] as u32, surface_size[1] as u32];
    let mut cache = GlyphCache::new();
    cache.begin_frame(atlas.metrics(), spec.ppp);
    let metrics = atlas.metrics();
    let mut builder = VertexBuilder::new(surface_size, 255, std::array::from_fn(|_| Vec::new()));
    if fills {
        build_fills(&mut builder, &mut cache, atlas, snapshot, spec, metrics);
    }
    build_vertices(&mut builder, &mut cache, atlas, snapshot, spec);
    if fills {
        build_caret_glyph(&mut builder, &mut cache, atlas, snapshot, spec);
    }
    let (counts, layers) = builder.finish();
    let mut vertices = Vec::new();
    for layer in &layers {
        vertices.extend_from_slice(layer);
    }
    (vertices, counts)
}

#[cfg(test)]
mod tests {
    use egui::{pos2, vec2};
    use illness_core::Theme;
    use illness_term::Snapshot;

    use super::*;
    use crate::design::Tokens;
    use crate::fonts::CASCADIA_MONO;

    fn spec<'a>(rect: Rect, theme: &'a Theme, tokens: &'a Tokens) -> SurfaceSpec<'a> {
        SurfaceSpec {
            cols: 4,
            rows: 2,
            rect,
            ppp: 1.0,
            padding: 0.0,
            material: illness_core::Material::Solid,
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

    fn read_f32(instance: &[u8], offset: usize) -> f32 {
        f32::from_le_bytes(instance[offset..offset + 4].try_into().expect("float"))
    }

    fn read_u16(instance: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(instance[offset..offset + 2].try_into().expect("u16"))
    }

    fn read_rgba(instance: &[u8]) -> [u8; 4] {
        [instance[24], instance[25], instance[26], instance[27]]
    }

    fn read_color_f32(instance: &[u8]) -> [f32; 4] {
        read_rgba(instance).map(|c| f32::from(c) / 255.0)
    }

    fn quad_positions(vertices: &[u8]) -> Vec<[f32; 2]> {
        vertices
            .as_chunks::<INSTANCE_SIZE>()
            .0
            .iter()
            .map(|inst| [read_f32(inst, 0), read_f32(inst, 4)])
            .collect()
    }

    #[derive(Debug, Clone, PartialEq)]
    struct FillQuad {
        bounds: [i32; 4],
        color: [f32; 4],
    }

    fn decode_layer_quads(layer: &[u8], size: [usize; 2]) -> Vec<FillQuad> {
        let x = |ndc: f32| ((ndc + 1.0) * size[0] as f32 / 2.0).round() as i32;
        let y = |ndc: f32| ((1.0 - ndc) * size[1] as f32 / 2.0).round() as i32;
        layer
            .as_chunks::<INSTANCE_SIZE>()
            .0
            .iter()
            .map(|inst| FillQuad {
                bounds: [
                    x(read_f32(inst, 0)),
                    y(read_f32(inst, 4)),
                    x(read_f32(inst, 8)),
                    y(read_f32(inst, 12)),
                ],
                color: read_color_f32(inst),
            })
            .collect()
    }

    fn fill_quads(
        atlas: &mut GlyphAtlas,
        snapshot: &Snapshot,
        spec: &SurfaceSpec<'_>,
    ) -> Vec<FillQuad> {
        let size = soft::surface_size(spec.rect, spec.ppp).expect("fill surface size");
        let mut cache = GlyphCache::new();
        cache.begin_frame(atlas.metrics(), spec.ppp);
        let metrics = atlas.metrics();
        let mut builder = VertexBuilder::new(
            [size[0] as u32, size[1] as u32],
            design::material_alpha(spec.material),
            std::array::from_fn(|_| Vec::new()),
        );
        build_fills(&mut builder, &mut cache, atlas, snapshot, spec, metrics);
        let (_, layers) = builder.finish();
        decode_layer_quads(&layers[LAYER_FILLS], size)
    }

    #[test]
    fn glyph_alpha_stays_opaque_over_translucent_materials() {
        let mut builder = VertexBuilder::new([32, 32], 185, std::array::from_fn(|_| Vec::new()));
        let slot = GlyphSlot {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
            left: 0,
            top: 0,
            color: false,
        };
        builder.push_quad(slot, 8, 8, Color32::from_rgb(0x7e, 0xe7, 0x87));
        let (counts, layers) = builder.finish();
        assert_eq!(counts[LAYER_MASK], 1, "one glyph is one instance");
        let inst = &layers[LAYER_MASK][..INSTANCE_SIZE];
        assert_eq!(read_rgba(inst), [0x7e, 0xe7, 0x87, 255]);
    }

    #[test]
    fn fills_fade_with_material_but_cursor_fills_stay_opaque() {
        let mut builder = VertexBuilder::new([32, 32], 185, std::array::from_fn(|_| Vec::new()));
        let selection = Color32::from_rgb(0x88, 0xc0, 0xd0);
        let cursor = Color32::from_rgba_unmultiplied(0xe5, 0x53, 0x4b, soft::CURSOR_COVERAGE);
        builder.push_rect(0, 0, 8, 8, selection, LAYER_FILLS, false);
        builder.push_rect(8, 0, 16, 8, cursor, LAYER_FILLS, true);
        let (counts, layers) = builder.finish();
        assert_eq!(counts[LAYER_FILLS], 2);

        let sel = &layers[LAYER_FILLS][..INSTANCE_SIZE];
        let cur = &layers[LAYER_FILLS][INSTANCE_SIZE..INSTANCE_SIZE * 2];

        let material = 185.0 / 255.0;
        assert!(
            (read_color_f32(sel)[3] - material).abs() < 1e-6,
            "selection fill alpha must follow the material alpha"
        );
        assert!(
            (read_color_f32(sel)[0] - 0x88 as f32 / 255.0 * material).abs() < 0.01,
            "selection fill RGB must be premultiplied by the material alpha"
        );

        let cov = f32::from(soft::CURSOR_COVERAGE) / 255.0;
        assert!(
            (read_color_f32(cur)[3] - cov).abs() < 1e-6,
            "cursor fill alpha must keep caret coverage"
        );
        assert!(
            (read_color_f32(cur)[0] - 0xe5 as f32 / 255.0 * cov).abs() < 0.01,
            "cursor fill RGB must be premultiplied by the caret coverage"
        );
    }

    #[test]
    fn translucent_fills_are_not_double_premultiplied() {
        let mut builder = VertexBuilder::new([32, 32], 185, std::array::from_fn(|_| Vec::new()));
        let highlight = Color32::from_rgba_unmultiplied(0x88, 0xc0, 0xd0, 96);
        let cursor = Color32::from_rgb(0xe5, 0x53, 0x4b);
        builder.push_rect(0, 0, 8, 8, highlight, LAYER_FILLS, false);
        builder.push_rect(8, 0, 16, 8, cursor, LAYER_FILLS, true);
        let (_, layers) = builder.finish();

        let sel = &layers[LAYER_FILLS][..INSTANCE_SIZE];
        let cur = &layers[LAYER_FILLS][INSTANCE_SIZE..INSTANCE_SIZE * 2];

        let material = 185.0 / 255.0;
        let fill = 96.0 / 255.0;
        let expected_alpha = fill * material;
        assert!(
            (read_color_f32(sel)[3] - expected_alpha).abs() < 0.01,
            "translucent fill alpha must be fill * material once"
        );
        assert!(
            (read_color_f32(sel)[0] - 0x88 as f32 / 255.0 * expected_alpha).abs() < 0.01,
            "translucent fill RGB must not be premultiplied twice"
        );
        assert!(
            (read_color_f32(sel)[1] - 0xc0 as f32 / 255.0 * expected_alpha).abs() < 0.01,
            "translucent fill green must not be premultiplied twice"
        );
        assert_eq!(read_rgba(cur), [0xe5, 0x53, 0x4b, 255]);
    }

    #[test]
    fn vertex_buffer_allocation_respects_max_buffer_size() {
        let limit = 256 * 1024 * 1024;
        assert_eq!(allocated_vertex_buffer_size(0, limit), Some(MIN_VERTEX_BYTES));
        assert_eq!(allocated_vertex_buffer_size(limit, limit), Some(limit));
        assert_eq!(allocated_vertex_buffer_size(limit - 1, limit), Some(limit));
        assert_eq!(allocated_vertex_buffer_size(limit + 1, limit), None);
        assert_eq!(allocated_vertex_buffer_size(u64::MAX, limit), None);
        let non_pow2 = 100 * 1024 * 1024;
        assert_eq!(
            allocated_vertex_buffer_size(non_pow2 - 10, non_pow2),
            Some(non_pow2)
        );
    }

    #[test]
    fn mask_pipeline_uses_grayscale_premultiplied_alpha() {
        let blend = mask_blend_state();
        assert_eq!(blend, wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING);
        assert_eq!(blend.color.src_factor, wgpu::BlendFactor::One);
        assert_eq!(blend.color.dst_factor, wgpu::BlendFactor::OneMinusSrcAlpha);
        assert!(SHADER.contains("textureSample(atlas, atlas_sampler, in.uv).r"));
        assert!(!SHADER.contains("dual_source_blending"));
        assert!(!SHADER.contains("@blend_src"));
        assert!(!SHADER.contains("Src1"));
    }

    /// Mask tiles must hit the atlas as neutral coverage with an opaque alpha:
    /// equal RGB channels for every texel, so the shader's `.r` sample cannot
    /// reintroduce chroma fringing.
    #[test]
    fn mask_uploads_store_equal_channels() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 18.0, 1.0);
        let mut cache = GlyphCache::new();
        cache.begin_frame(atlas.metrics(), 1.0);
        let slot = cache
            .slot(&mut atlas, 'i', GlyphStyle::Regular)
            .expect("packed i");
        assert!(!slot.color);
        let upload = cache.uploads.last().expect("mask upload");
        assert_eq!(
            upload.data.len(),
            slot.width as usize * slot.height as usize * 4
        );
        for pixel in upload.data.as_chunks::<4>().0 {
            assert_eq!(pixel[1], pixel[0], "mask green differs from red");
            assert_eq!(pixel[2], pixel[0], "mask blue differs from red");
            assert_eq!(pixel[3], 255, "mask texel alpha must be opaque");
        }
    }

    /// Bold and regular must occupy separate atlas slots, and the GPU upload
    /// must match the CPU mask byte for byte. A regular `i` reused for bold
    /// would silently drop the bold face.
    #[test]
    fn bold_glyph_has_its_own_slot_and_cpu_matching_upload() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 18.0, 1.0);
        let mut cache = GlyphCache::new();
        cache.begin_frame(atlas.metrics(), 1.0);

        let regular = cache
            .slot(&mut atlas, 'i', GlyphStyle::Regular)
            .expect("packed regular i");
        let regular_upload = cache.uploads.last().expect("regular upload").data.clone();
        let bold = cache
            .slot(&mut atlas, 'i', GlyphStyle::Bold)
            .expect("packed bold i");
        let bold_upload = cache.uploads.last().expect("bold upload").data.clone();

        assert_eq!(cache.uploads.len(), 2, "bold reused the regular glyph slot");
        assert!(
            regular.x != bold.x || regular.y != bold.y,
            "bold and regular share an atlas position"
        );
        assert_ne!(
            regular_upload, bold_upload,
            "bold uploaded the regular mask"
        );

        for (slot, upload, style) in [
            (regular, regular_upload, GlyphStyle::Regular),
            (bold, bold_upload, GlyphStyle::Bold),
        ] {
            let soft = atlas.soft_glyph('i', style).expect("soft glyph");
            assert_eq!(upload.len(), soft.data.len() * 4);
            for (&coverage, pixel) in soft.data.iter().zip(upload.as_chunks::<4>().0) {
                assert_eq!(pixel, &[coverage, coverage, coverage, 255]);
            }
            assert_eq!(slot.width as usize * slot.height as usize, soft.data.len());
        }
    }

    /// The 1-texel gutter between shelf tiles keeps nearest sampling from
    /// reading a neighbor when a quad is drawn at a rounded edge.
    #[test]
    fn shelf_leaves_a_gutter_between_tiles() {
        let mut shelf = Shelf::default();
        let (ax, ay) = shelf.allocate(9, 12).expect("first tile");
        let (bx, by) = shelf.allocate(7, 12).expect("second tile");
        assert_eq!(ay, 0);
        assert_eq!(by, 0);
        assert!(bx > ax + 9, "tiles at {ax} and {bx} touch");

        let mut rows = Shelf::default();
        let (_, first_y) = rows.allocate(ATLAS_SIZE - 2, 12).expect("wide tile");
        let (_, second_y) = rows.allocate(8, 9).expect("wrapped tile");
        assert!(
            second_y > first_y + 12,
            "rows at {first_y} and {second_y} touch"
        );
    }

    /// Drives [`VertexStream`] exactly like `GpuText::build_frame`, without a
    /// wgpu device, so the two group keys can be tested.
    struct GroupHarness {
        stream: VertexStream,
        cache: GlyphCache,
    }

    impl GroupHarness {
        fn new() -> Self {
            Self {
                stream: VertexStream::default(),
                cache: GlyphCache::new(),
            }
        }

        fn step(
            &mut self,
            atlas: &mut GlyphAtlas,
            snapshot: &Snapshot,
            spec: &SurfaceSpec<'_>,
        ) -> Rebuilt {
            self.cache.begin_frame(atlas.metrics(), spec.ppp);
            let generation = self.cache.generation;
            let surface_size = soft::surface_size(spec.rect, spec.ppp).expect("surface size");
            let surface_size = [surface_size[0] as u32, surface_size[1] as u32];
            let metrics = atlas.metrics();
            let (glyph_fingerprint, overlay_fingerprint) = soft::group_fingerprints(snapshot, spec);
            let Self { stream, cache } = self;
            stream.update(
                glyph_fingerprint,
                overlay_fingerprint,
                generation,
                surface_size,
                255,
                |builder, rebuild| {
                    if rebuild.glyph {
                        build_vertices(builder, cache, atlas, snapshot, spec);
                    }
                    if rebuild.overlay {
                        build_fills(builder, cache, atlas, snapshot, spec, metrics);
                        build_caret_glyph(builder, cache, atlas, snapshot, spec);
                    }
                },
            )
        }
    }

    fn harness_snapshot() -> Snapshot {
        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'A';
        snapshot.cells[2].ch = 'b';
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.cursor.col = 0;
        snapshot.cursor.row = 0;
        snapshot
    }

    fn harness_atlas() -> (egui::Context, GlyphAtlas) {
        let ctx = egui::Context::default();
        let atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        (ctx, atlas)
    }

    fn harness_spec<'a>(
        atlas: &GlyphAtlas,
        theme: &'a Theme,
        tokens: &'a Tokens,
    ) -> SurfaceSpec<'a> {
        let metrics = atlas.metrics();
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let mut spec = spec(rect, theme, tokens);
        spec.show_cursor = true;
        spec
    }

    #[test]
    fn blink_rebuilds_only_the_overlay_group() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let mut spec = harness_spec(&atlas, theme, &tokens);
        let snapshot = harness_snapshot();
        let mut harness = GroupHarness::new();

        let first = harness.step(&mut atlas, &snapshot, &spec);
        assert!(first.glyph && first.overlay);
        let glyph_bytes = harness.stream.glyph.clone();
        let glyph_slot = harness.stream.glyph_slot;
        let glyph_count = harness.stream.glyph_rebuilds();
        assert!(
            harness.stream.counts[LAYER_CARET_MASK] > 0,
            "block caret must emit an inverted glyph"
        );

        // Blink off: only the caret disappears.
        spec.show_cursor = false;
        let rebuilt = harness.step(&mut atlas, &snapshot, &spec);
        assert!(!rebuilt.glyph, "a blink must not rebuild the glyph group");
        assert!(rebuilt.overlay, "a blink must rebuild the overlay group");
        assert_eq!(harness.stream.glyph_rebuilds(), glyph_count);
        assert_eq!(harness.stream.overlay_rebuilds(), 2);
        assert_eq!(harness.stream.glyph, glyph_bytes, "glyph bytes changed");
        assert_eq!(harness.stream.glyph_slot, glyph_slot, "glyph ring rotated");
        assert_eq!(harness.stream.counts[LAYER_CARET_MASK], 0);
    }

    #[test]
    fn typing_rebuilds_the_glyph_group() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let spec = harness_spec(&atlas, theme, &tokens);
        let mut snapshot = harness_snapshot();
        let mut harness = GroupHarness::new();

        harness.step(&mut atlas, &snapshot, &spec);
        let glyph_count = harness.stream.glyph_rebuilds();

        snapshot.cells[2].ch = 'c';
        let rebuilt = harness.step(&mut atlas, &snapshot, &spec);
        assert!(rebuilt.glyph, "typing must rebuild the glyph group");
        assert_eq!(harness.stream.glyph_rebuilds(), glyph_count + 1);
    }

    #[test]
    fn moving_the_caret_rebuilds_only_the_overlay_group() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let spec = harness_spec(&atlas, theme, &tokens);
        let mut snapshot = harness_snapshot();
        let mut harness = GroupHarness::new();

        harness.step(&mut atlas, &snapshot, &spec);
        let glyph_bytes = harness.stream.glyph.clone();
        let glyph_count = harness.stream.glyph_rebuilds();
        let overlay_count = harness.stream.overlay_rebuilds();

        snapshot.cursor.col = 1;
        let rebuilt = harness.step(&mut atlas, &snapshot, &spec);
        assert!(!rebuilt.glyph, "moving the caret must not rebuild glyphs");
        assert!(rebuilt.overlay);
        assert_eq!(harness.stream.glyph_rebuilds(), glyph_count);
        assert_eq!(harness.stream.overlay_rebuilds(), overlay_count + 1);
        assert_eq!(harness.stream.glyph, glyph_bytes);
    }

    #[test]
    fn atlas_generation_change_rebuilds_the_glyph_group() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let spec = harness_spec(&atlas, theme, &tokens);
        let snapshot = harness_snapshot();
        let mut harness = GroupHarness::new();

        harness.step(&mut atlas, &snapshot, &spec);
        let glyph_count = harness.stream.glyph_rebuilds();
        let overlay_count = harness.stream.overlay_rebuilds();

        harness.cache.generation += 1;
        let rebuilt = harness.step(&mut atlas, &snapshot, &spec);
        assert!(rebuilt.glyph, "new atlas slots must rebuild glyphs");
        assert_eq!(harness.stream.glyph_rebuilds(), glyph_count + 1);
        assert_eq!(harness.stream.overlay_rebuilds(), overlay_count + 1);
    }

    #[test]
    fn beam_and_hidden_caret_only_touch_the_overlay_group() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let mut spec = harness_spec(&atlas, theme, &tokens);
        let mut snapshot = harness_snapshot();
        snapshot.cursor.kind = CursorKind::Beam;
        let mut harness = GroupHarness::new();

        harness.step(&mut atlas, &snapshot, &spec);
        let glyph_count = harness.stream.glyph_rebuilds();
        assert_eq!(harness.stream.counts[LAYER_CURSOR], 1);
        assert_eq!(harness.stream.counts[LAYER_CARET_MASK], 0);

        snapshot.cursor.kind = CursorKind::Underline;
        assert!(!harness.step(&mut atlas, &snapshot, &spec).glyph);
        assert_eq!(harness.stream.glyph_rebuilds(), glyph_count);

        spec.show_cursor = false;
        assert!(!harness.step(&mut atlas, &snapshot, &spec).glyph);
        assert_eq!(harness.stream.counts[LAYER_CURSOR], 0);
        assert_eq!(harness.stream.glyph_rebuilds(), glyph_count);
    }

    #[test]
    fn vertex_stream_reuses_unchanged_frames() {
        let mut stream = VertexStream::default();
        let mut glyph_builds = 0;
        let mut overlay_builds = 0;
        let rebuilt = stream.update(7, 7, 1, [64, 64], 255, |builder, rebuild| {
            glyph_builds += u32::from(rebuild.glyph);
            overlay_builds += u32::from(rebuild.overlay);
            if rebuild.glyph {
                builder.push_rect(0, 0, 8, 8, Color32::WHITE, LAYER_MASK, false);
            }
            if rebuild.overlay {
                builder.push_rect(0, 0, 8, 8, Color32::WHITE, LAYER_FILLS, false);
            }
        });
        assert!(rebuilt.glyph && rebuilt.overlay);
        assert_eq!((glyph_builds, overlay_builds), (1, 1));
        let first_glyph_len = stream.glyph.len();
        let first_glyph = stream.glyph.clone();
        let first_glyph_slot = stream.glyph_slot;

        let rebuilt = stream.update(7, 7, 1, [64, 64], 255, |_, _| {
            glyph_builds += 1;
            overlay_builds += 1;
        });
        assert!(!rebuilt.any(), "same fingerprints must reuse the stream");
        assert_eq!((glyph_builds, overlay_builds), (1, 1));
        assert_eq!(stream.glyph.len(), first_glyph_len);
        assert_eq!(stream.glyph_slot, first_glyph_slot);

        // A cursor-only change rebuilds the overlay alone.
        let rebuilt = stream.update(7, 8, 1, [64, 64], 255, |builder, rebuild| {
            glyph_builds += u32::from(rebuild.glyph);
            overlay_builds += u32::from(rebuild.overlay);
            if rebuild.overlay {
                builder.push_rect(0, 0, 16, 8, Color32::WHITE, LAYER_FILLS, false);
            }
        });
        assert!(
            rebuilt.overlay && !rebuilt.glyph,
            "blink must not rebuild glyphs"
        );
        assert_eq!((glyph_builds, overlay_builds), (1, 2));
        assert_eq!(stream.glyph, first_glyph, "glyph bytes must be untouched");
        assert_eq!(stream.glyph_slot, first_glyph_slot);

        let rebuilt = stream.update(9, 8, 1, [64, 64], 255, |_, _| {
            glyph_builds += 1;
            overlay_builds += 1;
        });
        assert!(rebuilt.glyph && rebuilt.overlay);
        assert_eq!((glyph_builds, overlay_builds), (2, 3));
        assert_ne!(
            stream.glyph_slot, first_glyph_slot,
            "rebuilds rotate the buffer ring"
        );

        // An atlas generation change invalidates both groups even when the
        // snapshot is identical.
        assert!(
            stream
                .update(9, 8, 2, [64, 64], 255, |_, rebuild| {
                    glyph_builds += u32::from(rebuild.glyph);
                })
                .glyph
        );
        assert_eq!(glyph_builds, 3);
    }

    #[test]
    fn atlas_overflow_falls_back_until_metrics_change() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let mut cache = GlyphCache::new();
        cache.begin_frame(atlas.metrics(), 1.0);
        cache.shelf.y = ATLAS_SIZE;

        assert!(cache.slot(&mut atlas, 'A', GlyphStyle::Regular).is_none());
        assert!(cache.overflowed);
        assert!(
            cache.slot(&mut atlas, 'B', GlyphStyle::Regular).is_none(),
            "an overflowed cache must not pretend later glyphs fit"
        );

        // Same metrics: stay overflowed instead of resetting/logging per frame.
        cache.begin_frame(atlas.metrics(), 1.0);
        assert!(cache.overflowed);
        assert!(cache.slot(&mut atlas, 'C', GlyphStyle::Regular).is_none());

        // New metrics clear the overflow and repack from scratch.
        let mut metrics = atlas.metrics();
        metrics.height_px += 1;
        cache.begin_frame(metrics, 1.0);
        assert!(!cache.overflowed);
        assert!(cache.slot(&mut atlas, 'A', GlyphStyle::Regular).is_some());
    }

    #[test]
    fn reset_for_repack_preserves_metrics_and_clears_overflow() {
        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let mut cache = GlyphCache::new();
        let metrics = atlas.metrics();
        cache.begin_frame(metrics, 1.0);
        let gen_before = cache.generation;
        cache.shelf.y = ATLAS_SIZE;
        assert!(cache.slot(&mut atlas, 'A', GlyphStyle::Regular).is_none());
        assert!(cache.overflowed);

        cache.reset_for_repack();
        assert!(!cache.overflowed);
        assert_eq!(cache.metrics, Some(MetricsKey::new(metrics, 1.0)));
        assert_eq!(cache.generation, gen_before.wrapping_add(1));
        assert!(cache.slot(&mut atlas, 'A', GlyphStyle::Regular).is_some());
    }

    #[test]
    fn background_quads_cover_acrylic_surface_once_without_overlap() {
        let ctx = egui::Context::default();
        let atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let pad = 4.0;
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32 + pad * 2.0,
                (metrics.height_px * 2) as f32 + pad * 2.0,
            ),
        );
        let mut s = spec(rect, theme, &tokens);
        s.padding = pad;
        s.material = illness_core::Material::Acrylic;
        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[1].bg = illness_term::Color::Indexed(3);
        let size = soft::surface_size(s.rect, s.ppp).expect("surface size");
        let mut builder = VertexBuilder::new(
            [size[0] as u32, size[1] as u32],
            design::material_alpha(illness_core::Material::Acrylic),
            std::array::from_fn(|_| Vec::new()),
        );
        build_backgrounds(&mut builder, &snapshot, &s, metrics);
        let (_, layers) = builder.finish();
        let quads = decode_layer_quads(&layers[LAYER_BG], size);
        let expected_area = (size[0] * size[1]) as i64;
        let total_area: i64 = quads
            .iter()
            .map(|q| i64::from(q.bounds[2] - q.bounds[0]) * i64::from(q.bounds[3] - q.bounds[1]))
            .sum();
        assert_eq!(total_area, expected_area, "background must cover surface once");
        for i in 0..quads.len() {
            for j in (i + 1)..quads.len() {
                let a = quads[i].bounds;
                let b = quads[j].bounds;
                let overlap = a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1];
                assert!(!overlap, "background quads {a:?} and {b:?} overlap");
            }
        }
    }

    #[test]
    fn text_produces_one_quad_per_glyph_with_pixel_uvs() {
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
        let spec = spec(rect, theme, &tokens);

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'A';
        snapshot.cells[1].ch = 'A';

        let (vertices, mask, color) = test_vertices(&mut atlas, &snapshot, &spec);
        assert_eq!(mask, 2, "two glyphs should produce two instances");
        assert_eq!(color, 0);
        assert_eq!(vertices.len(), 2 * INSTANCE_SIZE);

        let positions = quad_positions(&vertices);
        for position in &positions {
            assert!((-1.0..=1.0).contains(&position[0]));
            assert!((-1.0..=1.0).contains(&position[1]));
        }

        // The second glyph starts exactly one cell to the right of the first.
        let cell_px = 2.0 * metrics.width_px as f32 / surface_width(&spec);
        let first = positions[0];
        let second = positions[1];
        assert!((second[0] - first[0] - cell_px).abs() < 0.01);

        let first_inst = &vertices[..INSTANCE_SIZE];
        let u0 = read_u16(first_inst, 16);
        let u1 = read_u16(first_inst, 20);
        assert!(u1 > u0, "glyph UVs must advance left to right");
    }

    fn surface_width(spec: &SurfaceSpec<'_>) -> f32 {
        soft::surface_size(spec.rect, spec.ppp).expect("size")[0] as f32
    }

    #[test]
    fn empty_cells_emit_no_geometry() {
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
        let spec = spec(rect, theme, &tokens);
        let (vertices, mask, color) = test_vertices(&mut atlas, &Snapshot::empty(4, 2), &spec);
        assert!(vertices.is_empty());
        assert_eq!(mask, 0);
        assert_eq!(color, 0);
    }

    #[test]
    fn gpu_active_hit_change_repaints_without_duplicate_fills() {
        const SEARCH_ALPHA: u8 = 96;
        const ACTIVE_ALPHA: u8 = 160;

        let ctx = egui::Context::default();
        let mut atlas = GlyphAtlas::new(&ctx, CASCADIA_MONO, 14.0, 1.0);
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let metrics = atlas.metrics();
        let width = metrics.width_px as i32;
        let height = metrics.height_px as i32;
        let rect = Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(
                (metrics.width_px * 4) as f32,
                (metrics.height_px * 2) as f32,
            ),
        );
        let mut spec = spec(rect, theme, &tokens);
        spec.text = false;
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
        let search = crate::terminal::SearchState {
            query: "AAAA".to_string(),
            case_sensitive: true,
            matches: Arc::from(spans),
            active_spans: Arc::from([spans[0]]),
            ..crate::terminal::SearchState::default()
        };
        let mut snapshot = Snapshot::empty(4, 2);
        for cell in &mut snapshot.cells[0..4] {
            cell.ch = 'A';
        }
        spec.search = Some(&search);
        let first = fill_quads(&mut atlas, &snapshot, &spec);
        let second_search = crate::terminal::SearchState {
            active_spans: Arc::from([spans[1]]),
            ..search.clone()
        };
        spec.search = Some(&second_search);
        let second = fill_quads(&mut atlas, &snapshot, &spec);

        assert_eq!(
            first.len(),
            2,
            "the active match must replace its ordinary fill"
        );
        assert_eq!(
            second.len(),
            2,
            "active navigation must not add duplicate quads"
        );
        fn quad(quads: &[FillQuad], bounds: [i32; 4]) -> &FillQuad {
            quads
                .iter()
                .find(|quad| quad.bounds == bounds)
                .expect("expected fill quad")
        }
        let left = [0, 0, 2 * width, height];
        let right = [2 * width, 0, 4 * width, height];
        assert!(
            (quad(&first, left).color[3] - f32::from(ACTIVE_ALPHA) / 255.0).abs() < 0.01
        );
        assert!(
            (quad(&first, right).color[3] - f32::from(SEARCH_ALPHA) / 255.0).abs() < 0.01
        );
        assert!(
            (quad(&second, left).color[3] - f32::from(SEARCH_ALPHA) / 255.0).abs() < 0.01
        );
        assert!(
            (quad(&second, right).color[3] - f32::from(ACTIVE_ALPHA) / 255.0).abs() < 0.01
        );
    }

    #[test]
    fn gpu_matches_soft() {
        const SEARCH_ALPHA: u8 = 96;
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
        let mut spec = spec(rect, theme, &tokens);
        spec.text = false;
        let wide = illness_term::CellSpan {
            row: 0,
            start_col: 0,
            end_col: 3,
        };
        let narrow = illness_term::CellSpan {
            row: 0,
            start_col: 3,
            end_col: 4,
        };
        let search = crate::terminal::SearchState {
            query: "a界a".to_string(),
            case_sensitive: true,
            matches: Arc::from([
                wide,
                narrow,
                // Both compositors must apply the same row/column clipping.
                illness_term::CellSpan {
                    row: 2,
                    start_col: 0,
                    end_col: 2,
                },
                illness_term::CellSpan {
                    row: 0,
                    start_col: 4,
                    end_col: 6,
                },
            ]),
            active_spans: Arc::from([narrow]),
            ..crate::terminal::SearchState::default()
        };
        spec.search = Some(&search);
        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'a';
        snapshot.cells[1].ch = '界';
        snapshot.cells[1].flags = CellFlags::WIDE_CHAR;
        snapshot.cells[2].flags = CellFlags::WIDE_CHAR_SPACER;
        snapshot.cells[3].ch = 'a';

        let image = soft::render_surface(&mut atlas, &snapshot, &spec).expect("software surface");
        let quads = fill_quads(&mut atlas, &snapshot, &spec);
        assert_eq!(
            quads.len(),
            2,
            "off-screen and empty clipped spans emit no fill"
        );
        let base_color = design::color(theme.bg);
        let base = [base_color.r(), base_color.g(), base_color.b()];
        for (span, alpha) in [(wide, SEARCH_ALPHA), (narrow, ACTIVE_ALPHA)] {
            let bounds = [
                (span.start_col * width) as i32,
                0,
                (span.end_col * width) as i32,
                height as i32,
            ];
            let quad = quads
                .iter()
                .find(|quad| quad.bounds == bounds)
                .expect("matching soft quad");
            assert!((quad.color[3] - f32::from(alpha) / 255.0).abs() < 0.01);
            for col in span.start_col..span.end_col {
                let pixel = image.pixels[(height / 2) * image.size[0] + col * width + width / 2];
                for channel in 0..3 {
                    let expected = quad.color[channel] * 255.0
                        + f32::from(base[channel]) * (1.0 - quad.color[3]);
                    let actual = [pixel.r(), pixel.g(), pixel.b()][channel];
                    assert!(
                        (f32::from(actual) - expected).abs() <= 2.0,
                        "soft and GPU span {span:?} disagree at column {col}, channel {channel}"
                    );
                }
            }
        }
    }

    #[test]
    fn selection_search_and_cursor_are_gpu_fills() {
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
        let mut spec = spec(rect, theme, &tokens);
        spec.show_cursor = true;
        let search = crate::terminal::SearchState {
            query: "AA".to_string(),
            case_sensitive: true,
            matches: Arc::from([illness_term::CellSpan {
                row: 0,
                start_col: 0,
                end_col: 2,
            }]),
            ..crate::terminal::SearchState::default()
        };
        spec.search = Some(&search);

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'A';
        snapshot.cells[1].ch = 'A';
        snapshot.cursor.visible = true;
        snapshot.cursor.kind = CursorKind::Block;
        snapshot.selection = vec![illness_term::SelectionSpan {
            start: (0, 0),
            end: (0, 1),
        }];

        let (vertices, counts) = test_layers(&mut atlas, &snapshot, &spec, true);
        assert_eq!(
            counts[LAYER_FILLS], 2,
            "selection and search fills stay under the glyphs"
        );
        assert_eq!(
            counts[LAYER_CARET_FILL], 3,
            "the rounded block caret fill is its own overlay layer"
        );
        assert_eq!(
            counts[LAYER_MASK], 2,
            "both grid glyphs stay in the cursor-independent glyph group"
        );
        assert_eq!(
            counts[LAYER_CARET_MASK], 1,
            "the inverted caret glyph is its own overlay instance"
        );
        assert_eq!(counts[LAYER_CURSOR], 0);
        assert_eq!(
            vertices.len(),
            counts.iter().sum::<u32>() as usize * INSTANCE_SIZE
        );
    }

    #[test]
    fn color_glyphs_use_the_color_pipeline() {
        if !emoji_font_present() {
            eprintln!("skipping GPU color-glyph assertion: no emoji system font");
            return;
        }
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
        let spec = spec(rect, theme, &tokens);
        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = '\u{1f600}';

        let (vertices, mask, color) = test_vertices(&mut atlas, &snapshot, &spec);
        assert_eq!(mask, 0, "emoji must not enter the mask pipeline");
        assert_eq!(color, 1, "emoji must be one instance in the color pipeline");
        assert_eq!(vertices.len(), INSTANCE_SIZE);
    }

    #[test]
    fn cursor_block_uses_background_foreground() {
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
        let mut spec = spec(rect, theme, &tokens);
        spec.show_cursor = true;

        let mut snapshot = Snapshot::empty(4, 2);
        snapshot.cells[0].ch = 'A';
        snapshot.cursor.visible = true;
        snapshot.cursor.col = 0;
        snapshot.cursor.row = 0;

        let (vertices, counts) = test_layers(&mut atlas, &snapshot, &spec, true);
        assert_eq!(
            counts[LAYER_MASK], 1,
            "the cell glyph stays in the glyph group"
        );
        assert_eq!(
            counts[LAYER_CARET_MASK], 1,
            "the inverted caret glyph is one overlay instance"
        );
        let bg = design::color(theme.bg);
        let expected = [bg.r(), bg.g(), bg.b(), 255];
        let last = vertices.len() - INSTANCE_SIZE;
        assert_eq!(read_rgba(&vertices[last..]), expected);
    }

    /// The solid pipeline blends with `One`/`OneMinusSrcAlpha`, so an opaque
    /// caret's RGB must already be premultiplied by its fill coverage.
    #[test]
    fn caret_fill_vertex_is_premultiplied_by_its_coverage() {
        let mut builder = VertexBuilder::new([32, 32], 185, std::array::from_fn(|_| Vec::new()));
        let caret = Color32::from_rgba_unmultiplied(0xe5, 0x53, 0x4b, soft::CURSOR_COVERAGE);
        builder.push_rect(0, 0, 8, 8, caret, LAYER_FILLS, true);
        let (_, layers) = builder.finish();
        let inst = &layers[LAYER_FILLS][..INSTANCE_SIZE];
        let color = read_color_f32(inst);
        let fill = f32::from(soft::CURSOR_COVERAGE) / 255.0;
        assert!((color[3] - fill).abs() < 1e-6, "caret alpha changed");
        assert!(
            (color[0] - 0xe5 as f32 / 255.0 * fill).abs() < 0.01,
            "caret red must be premultiplied by the fill alpha"
        );
        assert!(
            (color[1] - 0x53 as f32 / 255.0 * fill).abs() < 0.01,
            "caret green must be premultiplied by the fill alpha"
        );
    }

    /// Every GPU caret quad must cover exactly the shared soft/painter bands,
    /// including the plain-rectangle fallback on cells too small to round.
    #[test]
    fn caret_quads_match_shared_bands_for_small_cells() {
        for ppp in [1.0f32, 1.25, 1.5, 2.0] {
            for width_px in [2, 4, 6, 8] {
                let height = (18.0 * ppp).round() as i32;
                let surface = [64u32, 64u32];
                let mut builder =
                    VertexBuilder::new(surface, 255, std::array::from_fn(|_| Vec::new()));
                let caret =
                    Color32::from_rgba_unmultiplied(0xe5, 0x53, 0x4b, soft::CURSOR_COVERAGE);
                builder.push_caret_rect(0, 0, width_px, height, caret, LAYER_FILLS, true);
                let (_, layers) = builder.finish();

                let emitted: Vec<(i32, i32, i32, i32)> =
                    decode_layer_quads(&layers[LAYER_FILLS], [64, 64])
                        .into_iter()
                        .map(|q| (q.bounds[0], q.bounds[1], q.bounds[2], q.bounds[3]))
                        .collect();

                let expected: Vec<(i32, i32, i32, i32)> = soft::caret_bands(0, 0, width_px, height)
                    .into_iter()
                    .filter(|(x0, y0, x1, y1)| x1 > x0 && y1 > y0)
                    .collect();
                assert_eq!(
                    emitted, expected,
                    "ppp {ppp}, {width_px}px cell: GPU caret bands differ"
                );
                if width_px == 2 {
                    assert_eq!(
                        emitted,
                        vec![(0, 0, 2, height)],
                        "tiny cells must stay square and whole"
                    );
                }
            }
        }
    }

    /// Stacking is decided by `STACK_ORDER`, not by layer index or buffer
    /// order: selection and search stay under the glyphs, the block-caret fill
    /// covers the caret cell's ink, and the inverted glyph lands on top of it.
    #[test]
    fn caret_fill_stacks_above_the_glyphs_and_below_the_inverted_glyph() {
        let position = |layer: usize| {
            STACK_ORDER
                .iter()
                .position(|&stacked| stacked == layer)
                .expect("every layer is in the stack order")
        };
        assert_eq!(STACK_ORDER.len(), LAYER_COUNT);
        assert!(position(LAYER_BG) < position(LAYER_FILLS));
        assert!(position(LAYER_FILLS) < position(LAYER_MASK));
        assert!(position(LAYER_FILLS) < position(LAYER_COLOR));
        assert!(position(LAYER_COLOR) < position(LAYER_DECORATIONS));
        assert!(position(LAYER_DECORATIONS) < position(LAYER_CARET_FILL));
        assert!(position(LAYER_MASK) < position(LAYER_CARET_FILL));
        assert!(position(LAYER_COLOR) < position(LAYER_CARET_FILL));
        assert!(position(LAYER_CARET_FILL) < position(LAYER_CARET_MASK));
        assert!(position(LAYER_CARET_MASK) < position(LAYER_CURSOR));
        // The overlay stream holds its layers in ascending index order, which
        // is what `paint` relies on to find each layer's vertices.
        let overlay: Vec<usize> = STACK_ORDER
            .iter()
            .copied()
            .filter(|layer| OVERLAY_LAYERS.contains(layer))
            .collect();
        assert_eq!(overlay, OVERLAY_LAYERS.collect::<Vec<_>>());
    }

    /// The caret cell keeps its normal ink in the cursor-independent glyph
    /// group, but that ink is covered by the caret fill drawn afterwards. A
    /// selection over the same cell stays in the under-glyph fill layer.
    #[test]
    fn block_caret_fill_covers_the_caret_cell_ink() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let spec = harness_spec(&atlas, theme, &tokens);
        let mut snapshot = harness_snapshot();
        snapshot.selection = vec![illness_term::SelectionSpan {
            start: (0, 0),
            end: (0, 1),
        }];

        let (_, counts) = test_layers(&mut atlas, &snapshot, &spec, true);
        assert_eq!(counts[LAYER_MASK], 2, "the caret cell keeps its glyph");
        assert_eq!(
            counts[LAYER_FILLS], 1,
            "the selection must stay under the glyphs"
        );
        assert_eq!(
            counts[LAYER_CARET_FILL], 3,
            "the block caret fill is emitted above the glyphs"
        );
        assert_eq!(counts[LAYER_CARET_MASK], 1);

        // A wide character widens the fill but never moves it out of its layer.
        snapshot.cells[0].flags = snapshot.cells[0].flags | CellFlags::WIDE_CHAR;
        let (_, wide) = test_layers(&mut atlas, &snapshot, &spec, true);
        assert_eq!(wide[LAYER_CARET_FILL], 3);
        assert_eq!(wide[LAYER_CARET_MASK], 1);
    }

    /// A colour glyph must stay above the block caret. The caret fill therefore
    /// moves under the glyph group, and no inverted mask is emitted for the
    /// emoji (the colour layer paints it instead).
    #[test]
    fn block_caret_over_a_color_glyph_stays_under_the_glyphs() {
        if !emoji_font_present() {
            eprintln!("skipping block-caret colour-glyph assertion: no emoji system font");
            return;
        }
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let mut spec = harness_spec(&atlas, theme, &tokens);
        spec.show_cursor = true;
        let mut snapshot = harness_snapshot();
        snapshot.cells[0].ch = '\u{1f600}';

        let (_, counts) = test_layers(&mut atlas, &snapshot, &spec, true);
        assert_eq!(
            counts[LAYER_COLOR], 1,
            "the emoji stays in the colour layer"
        );
        assert_eq!(
            counts[LAYER_CARET_FILL], 0,
            "the caret fill must not cover a colour glyph"
        );
        assert_eq!(
            counts[LAYER_FILLS], 3,
            "the caret fill moves under the glyph group"
        );
        assert_eq!(
            counts[LAYER_CARET_MASK], 0,
            "a colour glyph must not get an inverted mask"
        );
    }

    /// Beam and underline carets must not cover the glyph group.
    #[test]
    fn beam_and_underline_carets_emit_nothing_above_the_glyphs() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let spec = harness_spec(&atlas, theme, &tokens);
        let mut snapshot = harness_snapshot();

        for kind in [CursorKind::Beam, CursorKind::Underline] {
            snapshot.cursor.kind = kind;
            let (_, counts) = test_layers(&mut atlas, &snapshot, &spec, true);
            assert_eq!(counts[LAYER_MASK], 2, "{kind:?} hid the glyphs");
            assert_eq!(counts[LAYER_CARET_FILL], 0, "{kind:?} drew a block fill");
            assert_eq!(
                counts[LAYER_CARET_MASK], 0,
                "{kind:?} drew an inverted glyph"
            );
            assert_eq!(counts[LAYER_CURSOR], 1, "{kind:?} cursor quad missing");
        }
    }

    /// Models the shader's blend at a glyph edge. Drawing the caret fill before
    /// the glyphs leaves a residual fringe of `coverage * (1 - coverage)`;
    /// drawing it afterwards leaves only the fill's own remainder.
    #[test]
    fn block_caret_fill_leaves_no_coverage_weighted_fringe() {
        let fill = f32::from(soft::CURSOR_COVERAGE) / 255.0;
        let (bg, fg, cursor) = (0.0f32, 1.0f32, 0.5f32);
        let coverage = 0.5f32;
        // The picture with no normal ink under the caret.
        let ideal = (1.0 - coverage) * (fill * cursor + (1.0 - fill) * bg);

        let filled = fill * cursor + (1.0 - fill) * (coverage * fg + (1.0 - coverage) * bg);
        let above = (1.0 - coverage) * filled + coverage * bg;

        let under_filled = fill * cursor + (1.0 - fill) * bg;
        let under_glyph = coverage * fg + (1.0 - coverage) * under_filled;
        let below = (1.0 - coverage) * under_glyph + coverage * bg;

        let fringe_above = (above - ideal).abs();
        let fringe_below = (below - ideal).abs();
        assert!(
            fringe_above * 5.0 < fringe_below,
            "fill above the glyphs leaves {fringe_above} of fringe, fill below {fringe_below}"
        );
    }

    /// A cursor-colour or accent change only repaints the overlay quads.
    #[test]
    fn cursor_and_accent_colours_do_not_rebuild_glyphs() {
        let (_ctx, mut atlas) = harness_atlas();
        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let snapshot = harness_snapshot();
        let mut spec = harness_spec(&atlas, theme, &tokens);
        let mut harness = GroupHarness::new();

        harness.step(&mut atlas, &snapshot, &spec);
        let glyph_count = harness.stream.glyph_rebuilds();
        let overlay_count = harness.stream.overlay_rebuilds();
        let glyph_bytes = harness.stream.glyph.clone();

        let mut recoloured = *theme;
        recoloured.cursor = illness_core::Rgb::new(0xff, 0x00, 0x00);
        recoloured.accent = illness_core::Rgb::new(0x00, 0xff, 0x00);
        spec.theme = &recoloured;

        let rebuilt = harness.step(&mut atlas, &snapshot, &spec);
        assert!(!rebuilt.glyph, "a cursor colour must not rebuild glyphs");
        assert!(rebuilt.overlay, "a cursor colour must repaint the caret");
        assert_eq!(harness.stream.glyph_rebuilds(), glyph_count);
        assert_eq!(harness.stream.overlay_rebuilds(), overlay_count + 1);
        assert_eq!(harness.stream.glyph, glyph_bytes);
    }

    /// One deferred group must not block the other group's upload, and each
    /// group tracks its own ring slot.
    #[test]
    fn a_deferred_group_does_not_block_the_other_upload() {
        let key = |fingerprint| GroupKey {
            fingerprint,
            generation: 1,
        };
        let glyph = key(7);
        let overlay = key(8);

        assert_eq!(
            upload_plan(None, 0, glyph, Some(glyph), 96, 96),
            UploadPlan::Upload,
            "a ready glyph group uploads"
        );
        assert_eq!(
            upload_plan(None, 0, overlay, Some(key(9)), 96, 96),
            UploadPlan::Defer,
            "a stream that moved on cannot feed this frame"
        );
        assert_eq!(
            upload_plan(None, 0, overlay, Some(overlay), 48, 96),
            UploadPlan::Defer,
            "a size change defers the copy"
        );
        assert_eq!(
            upload_plan(
                Some(GroupUpload {
                    slot: 0,
                    key: glyph
                }),
                0,
                glyph,
                Some(glyph),
                96,
                96
            ),
            UploadPlan::Skip
        );
        assert_eq!(
            upload_plan(
                Some(GroupUpload {
                    slot: 0,
                    key: glyph
                }),
                1,
                glyph,
                Some(glyph),
                96,
                96
            ),
            UploadPlan::Upload,
            "a rotated ring slot needs the copy again"
        );

        // Per-group state: the deferred overlay leaves the glyph slot intact.
        let mut uploaded = Uploaded::default();
        let glyph_plan = upload_plan(uploaded.glyph, 2, glyph, Some(glyph), 96, 96);
        let overlay_plan = upload_plan(uploaded.overlay, 1, overlay, Some(key(9)), 96, 96);
        if glyph_plan == UploadPlan::Upload {
            uploaded.glyph = Some(GroupUpload {
                slot: 2,
                key: glyph,
            });
        }
        if overlay_plan == UploadPlan::Upload {
            uploaded.overlay = Some(GroupUpload {
                slot: 1,
                key: overlay,
            });
        }
        assert_eq!(
            uploaded.glyph,
            Some(GroupUpload {
                slot: 2,
                key: glyph
            })
        );
        assert_eq!(
            uploaded.overlay, None,
            "the deferred overlay is not uploaded"
        );
    }

    /// True when Windows' color emoji font is installed.
    fn emoji_font_present() -> bool {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let families = [fontdb::Family::Name("Segoe UI Emoji")];
        let query = fontdb::Query {
            families: &families,
            ..fontdb::Query::default()
        };
        db.query(&query).is_some()
    }
}
