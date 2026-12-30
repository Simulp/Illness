use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use egui::{FontData, FontDefinitions, FontFamily, FontTweak};

use crate::glyph::FontFace;

pub const CASCADIA_MONO: &[u8] = include_bytes!("../../../assets/fonts/CascadiaMono.ttf");
pub const INTER: &[u8] = include_bytes!("../../../assets/fonts/InterVariable.ttf");
pub const INTER_ITALIC: &[u8] = include_bytes!("../../../assets/fonts/InterVariable-Italic.ttf");

/// Named font family for oblique UI text.
pub const FAMILY_INTER_ITALIC: &str = "inter-italic";
/// Named font family for Inter at weight 700.
pub const FAMILY_INTER_BOLD: &str = "inter-bold";
/// Named font family for semibold UI text (wght 600).
pub const FAMILY_UI_SEMIBOLD: &str = "ui-semibold";

const INTER_KEY: &str = "illness-inter";
const INTER_BOLD_KEY: &str = "illness-inter-bold";
const INTER_ITALIC_KEY: &str = "illness-inter-italic";
const INTER_SEMIBOLD_KEY: &str = "illness-inter-semibold";
const CASCADIA_KEY: &str = "illness-cascadia-mono";
const UI_REGULAR_KEY: &str = "illness-ui-regular";
const UI_BOLD_KEY: &str = "illness-ui-bold";
const UI_ITALIC_KEY: &str = "illness-ui-italic";
const UI_SEMIBOLD_KEY: &str = "illness-ui-semibold";
const NERD_FONT_KEY: &str = "illness-nerd-font";
const UI_CJK_KEY: &str = "illness-ui-cjk";
const INSTALLED_ID: &str = "illness-fonts-installed";

/// Standard Windows faces for CJK text that Segoe UI and Inter do not cover.
/// Only the first installed face is loaded, without bundling font files.
const CJK_UI_FACE_CANDIDATES: [&str; 5] = [
    "Microsoft YaHei UI",
    "Microsoft JhengHei UI",
    "Yu Gothic UI",
    "Malgun Gothic",
    "Meiryo UI",
];

/// Installed UI families to use for chrome text, most preferred first.
///
/// Windows Terminal uses Segoe UI Variable Text. Older Windows installs only
/// ship the static Segoe UI family, and the variable Display optical size is a
/// last resort before the bundled Inter face.
const UI_FACE_CANDIDATES: [&str; 3] = [
    "Segoe UI Variable Text",
    "Segoe UI",
    "Segoe UI Variable Display",
];

/// Inter at weight 700, used when no static bold face is available.
fn bold_tweak() -> FontTweak {
    FontTweak {
        coords: egui::epaint::text::VariationCoords::new([("wght", 700.0)]),
        ..Default::default()
    }
}

/// Weight 600 instance for faces that only ship a `wght` axis.
fn semibold_tweak() -> FontTweak {
    FontTweak {
        coords: egui::epaint::text::VariationCoords::new([("wght", 600.0)]),
        ..Default::default()
    }
}

/// Vertical metrics of one face, normalised to em units.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FaceMetrics {
    ascent: f32,
    descent: f32,
    line_gap: f32,
}

impl FaceMetrics {
    /// Total distance between two consecutive baselines, in em units.
    fn height(self) -> f32 {
        self.ascent + self.descent + self.line_gap
    }
}

/// Reads a face's vertical metrics with `swash`, or `None` if unreadable.
fn read_metrics(data: &[u8], index: u32) -> Option<FaceMetrics> {
    let font = swash::FontRef::from_index(data, index as usize)?;
    let metrics = font.metrics(&[]);
    let em = f32::from(metrics.units_per_em);
    if em <= 0.0 {
        return None;
    }
    Some(FaceMetrics {
        ascent: metrics.ascent / em,
        descent: metrics.descent / em,
        line_gap: metrics.leading / em,
    })
}

/// `y_offset_factor` that puts `face`'s baseline on `primary`'s baseline.
///
/// egui places a fallback face's row at
/// `face.ascent + 0.5 * (primary.height - face.height)`, so a face whose
/// ascent or line gap differs from the primary rides high or low. The
/// correction is that placement minus the primary ascent, divided by the em
/// size (already done by [`FaceMetrics`]) and clamped so one bad face cannot
/// throw a row off.
fn baseline_offset_factor(primary: FaceMetrics, face: FaceMetrics) -> f32 {
    let offset = primary.ascent - face.ascent - 0.5 * (primary.height() - face.height());
    offset.clamp(-0.5, 0.5)
}

/// Applies a baseline-alignment tweak to `font` when both metric sets are
/// readable. Unreadable faces keep egui's default placement.
fn align_baseline(
    font: FontData,
    data: &[u8],
    index: u32,
    primary: Option<FaceMetrics>,
) -> FontData {
    let (Some(primary), Some(face)) = (primary, read_metrics(data, index)) else {
        return font;
    };
    let mut tweak = font.tweak.clone();
    tweak.y_offset_factor = baseline_offset_factor(primary, face);
    font.tweak(tweak)
}

/// Register bundled UI and terminal fonts.
///
/// The system UI face (Segoe UI Variable Text, then Segoe UI) becomes the
/// primary proportional family when installed; bundled Inter follows as the
/// glyph fallback. egui has no italic family, so styled faces live in the
/// named families [`FAMILY_INTER_ITALIC`], [`FAMILY_INTER_BOLD`] and
/// [`FAMILY_UI_SEMIBOLD`].
///
/// The guard only covers the font data itself: callers that depend on the
/// display scale re-apply their sizes in [`crate::design::install`].
pub fn install(ctx: &egui::Context) {
    let installed = ctx.data(|data| data.get_temp::<bool>(egui::Id::unique(INSTALLED_ID)));
    if installed == Some(true) {
        return;
    }

    let fonts = build_font_definitions();

    ctx.set_fonts(fonts);
    ctx.all_styles_mut(|style| {
        style.visuals.text_options.font_hinting = true;
        // Hinting snaps advances to the pixel grid, so subpixel binning cannot
        // correct spacing and only adds atlas entries and blur. UI text is
        // hinted at whole-pixel positions. The terminal grid does not use egui
        // text; it renders through `GlyphAtlas` and keeps its own settings.
        style.visuals.text_options.subpixel_binning = false;
    });
    // No manual origin snapping is needed: epaint rounds every text shape's
    // origin to whole physical pixels (`TessellationOptions::round_text_to_pixels`,
    // default true in egui 0.37). Our style must leave that option alone.
    debug_assert!(
        ctx.tessellation_options(|options| options.round_text_to_pixels),
        "UI text relies on epaint rounding text origins to physical pixels"
    );
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(INSTALLED_ID), true));
}

/// Builds the full font definition set, including the named styled families.
fn build_font_definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let ui = load_system_ui_font();
    let primary = primary_metrics(ui.as_ref());

    fonts.font_data.insert(
        INTER_KEY.to_owned(),
        Arc::new(align_baseline(
            FontData::from_static(INTER),
            INTER,
            0,
            primary,
        )),
    );
    fonts.font_data.insert(
        CASCADIA_KEY.to_owned(),
        Arc::new(FontData::from_static(CASCADIA_MONO)),
    );
    fonts.font_data.insert(
        INTER_ITALIC_KEY.to_owned(),
        Arc::new(align_baseline(
            FontData::from_static(INTER_ITALIC),
            INTER_ITALIC,
            0,
            primary,
        )),
    );
    fonts.font_data.insert(
        INTER_BOLD_KEY.to_owned(),
        Arc::new(align_baseline(
            FontData::from_static(INTER).tweak(bold_tweak()),
            INTER,
            0,
            primary,
        )),
    );
    fonts.font_data.insert(
        INTER_SEMIBOLD_KEY.to_owned(),
        Arc::new(align_baseline(
            FontData::from_static(INTER).tweak(semibold_tweak()),
            INTER,
            0,
            primary,
        )),
    );

    // A real bold face wins; a variable face with a `wght` axis is asked for
    // weight 700 directly; otherwise the Inter bold definition stays in place.
    let ui_bold = ui.as_ref().and_then(|font| match &font.bold {
        Some(face) => Some(face_font_data(face, None, primary)),
        None if has_weight_axis(&font.regular) => {
            Some(face_font_data(&font.regular, Some(bold_tweak()), primary))
        }
        None => None,
    });
    let ui_italic = ui
        .as_ref()
        .and_then(|font| font.italic.as_ref())
        .map(|face| face_font_data(face, None, primary));
    let ui_semibold = ui.as_ref().and_then(|font| semibold_face(font, primary));

    if let Some(font) = &ui {
        log::info!("using system UI font {}", font.family);
        fonts.font_data.insert(
            UI_REGULAR_KEY.to_owned(),
            Arc::new(face_font_data(&font.regular, None, primary)),
        );
    }
    if let Some(data) = ui_bold {
        fonts
            .font_data
            .insert(UI_BOLD_KEY.to_owned(), Arc::new(data));
    }
    if let Some(data) = ui_italic {
        fonts
            .font_data
            .insert(UI_ITALIC_KEY.to_owned(), Arc::new(data));
    }
    let has_ui_semibold = ui_semibold.is_some();
    if let Some(data) = ui_semibold {
        fonts
            .font_data
            .insert(UI_SEMIBOLD_KEY.to_owned(), Arc::new(data));
    }
    if let Some(face) = load_nerd_font() {
        fonts.font_data.insert(
            NERD_FONT_KEY.to_owned(),
            Arc::new(face_font_data(&face, None, primary)),
        );
    }
    if let Some(face) = load_system_cjk_font() {
        fonts.font_data.insert(
            UI_CJK_KEY.to_owned(),
            Arc::new(face_font_data(&face, None, primary)),
        );
    }

    {
        let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
        let inter_index = if ui.is_some() {
            proportional.insert(0, UI_REGULAR_KEY.to_owned());
            1
        } else {
            0
        };
        proportional.insert(inter_index, INTER_KEY.to_owned());
        if fonts.font_data.contains_key(NERD_FONT_KEY) {
            proportional.push(NERD_FONT_KEY.to_owned());
        }
        if fonts.font_data.contains_key(UI_CJK_KEY) {
            proportional.push(UI_CJK_KEY.to_owned());
        }
    }
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, CASCADIA_KEY.to_owned());
    let italic_key = if fonts.font_data.contains_key(UI_ITALIC_KEY) {
        UI_ITALIC_KEY
    } else {
        INTER_ITALIC_KEY
    };
    let bold_key = if fonts.font_data.contains_key(UI_BOLD_KEY) {
        UI_BOLD_KEY
    } else {
        INTER_BOLD_KEY
    };
    let semibold_key = semibold_primary(has_ui_semibold);
    let styled = |primary: &str, fallback: &str| {
        if primary == fallback {
            vec![fallback.to_owned()]
        } else {
            vec![primary.to_owned(), fallback.to_owned()]
        }
    };
    let proportional = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    fonts.families.insert(
        FontFamily::Name(FAMILY_INTER_ITALIC.into()),
        styled(italic_key, INTER_ITALIC_KEY),
    );
    fonts.families.insert(
        FontFamily::Name(FAMILY_INTER_BOLD.into()),
        styled(bold_key, INTER_BOLD_KEY),
    );
    fonts.families.insert(
        FontFamily::Name(FAMILY_UI_SEMIBOLD.into()),
        seed_fallback_chain(styled(semibold_key, INTER_SEMIBOLD_KEY), &proportional),
    );

    fonts
}

/// Appends the proportional chain to a named family's own list.
///
/// A [`FontFamily::Name`] chain does not inherit egui's default families, so a
/// glyph its primary faces lack (emoji, CJK, the egui icon glyphs) would render
/// as tofu. Every proportional key is appended in order, skipping keys the
/// styled list already has.
fn seed_fallback_chain(styled: Vec<String>, proportional: &[String]) -> Vec<String> {
    let mut chain = styled;
    for key in proportional {
        if !chain.contains(key) {
            chain.push(key.clone());
        }
    }
    chain
}

/// The data key backing [`FAMILY_UI_SEMIBOLD`] first in its family list.
fn semibold_primary(has_system_face: bool) -> &'static str {
    if has_system_face {
        UI_SEMIBOLD_KEY
    } else {
        INTER_SEMIBOLD_KEY
    }
}

/// The system UI family and the styles installed for it.
struct SystemUiFont {
    family: String,
    regular: FontFace,
    bold: Option<FontFace>,
    italic: Option<FontFace>,
}

/// Picks the first candidate family the font database actually has.
fn select_ui_family<'a>(
    candidates: &[&'a str],
    available: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    candidates.iter().copied().find(|family| available(family))
}

/// The typographic family behind a named optical-size instance.
///
/// `fontdb` reports the Windows variable UI font as `Segoe UI Variable`, not as
/// its `Text`/`Display` named instances, so those spellings resolve through the
/// shared variable family first.
fn ui_family_alias(candidate: &str) -> Option<&str> {
    let (base, instance) = candidate.rsplit_once(' ')?;
    matches!(instance, "Text" | "Display").then_some(base)
}

/// Resolves a UI candidate to an installed family, trying the named-instance
/// alias before giving up.
fn resolve_ui_family(db: &fontdb::Database, candidate: &str) -> Option<String> {
    resolve_family(db, candidate)
        .or_else(|| ui_family_alias(candidate).and_then(|base| resolve_family(db, base)))
}

/// Loads the Windows UI face, or `None` when the platform has no such face.
///
/// Other platforms keep the bundled Inter UI font, so the lookup is compiled
/// to a no-op there.
fn load_system_ui_font() -> Option<SystemUiFont> {
    if !cfg!(windows) {
        return None;
    }
    let db = database();
    let family = select_ui_family(&UI_FACE_CANDIDATES, |candidate| {
        resolve_ui_family(db, candidate).is_some()
    })?;
    let resolved = resolve_ui_family(db, family)?;
    let regular = load_face(
        db,
        &resolved,
        fontdb::Weight::NORMAL,
        fontdb::Style::Normal,
        false,
        false,
    )?;

    Some(SystemUiFont {
        family: resolved.clone(),
        regular,
        bold: load_face(
            db,
            &resolved,
            fontdb::Weight::BOLD,
            fontdb::Style::Normal,
            true,
            false,
        ),
        italic: load_face(
            db,
            &resolved,
            fontdb::Weight::NORMAL,
            fontdb::Style::Italic,
            false,
            true,
        ),
    })
}

/// The weight-600 data for the system UI family, if it can be produced.
///
/// A real weight-600 face wins; a variable face is asked for `wght` 600.
/// A static face has no axis to bend, so synthesising a weight would just
/// re-use the regular outlines: return `None` and let the bundled Inter
/// semibold definition (a real 600 instance) stand instead.
fn semibold_face(font: &SystemUiFont, primary: Option<FaceMetrics>) -> Option<FontData> {
    if let Some(face) = load_semibold_face(database(), &font.family) {
        return Some(face_font_data(&face, None, primary));
    }
    has_weight_axis(&font.regular)
        .then(|| face_font_data(&font.regular, Some(semibold_tweak()), primary))
}

/// The primary UI face's metrics, used as the baseline every fallback aligns to.
fn primary_metrics(ui: Option<&SystemUiFont>) -> Option<FaceMetrics> {
    match ui {
        Some(font) => read_metrics(&font.regular.data, font.regular.index),
        None => read_metrics(INTER, 0),
    }
}

/// Wraps system face bytes for egui, keeping the file index and any variation
/// coordinates so a variable face can stand in for bold.
fn face_font_data(
    face: &FontFace,
    tweak: Option<FontTweak>,
    primary: Option<FaceMetrics>,
) -> FontData {
    let mut font = FontData::from_owned((*face.data).clone());
    font.index = face.index;
    let font = match tweak {
        Some(tweak) => font.tweak(tweak),
        None => font,
    };
    align_baseline(font, &face.data, face.index, primary)
}

/// Whether the face exposes a `wght` variation axis.
fn has_weight_axis(face: &FontFace) -> bool {
    swash::FontRef::from_index(&face.data, face.index as usize).is_some_and(|font| {
        font.variations()
            .any(|var| var.tag() == swash::tag_from_bytes(b"wght"))
    })
}

/// Installed font families, deduplicated and sorted case-insensitively.
///
/// Monospace families come first (they are the useful terminal choices) but
/// proportional families are still listed. The list is loaded once per process
/// because enumerating system fonts is comparatively expensive, and the cached
/// slice is shared so per-frame callers never clone it.
pub fn installed_families() -> &'static [String] {
    static FAMILIES: OnceLock<Vec<String>> = OnceLock::new();
    FAMILIES.get_or_init(load_installed_families).as_slice()
}

/// One system font database shared by enumeration and face loading.
///
/// Loading system fonts costs ~250 ms, so it must happen at most once per
/// process even when Settings enumerates families and then loads a face.
pub(crate) fn database() -> &'static fontdb::Database {
    static DATABASE: OnceLock<fontdb::Database> = OnceLock::new();
    DATABASE.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        db
    })
}

/// Loads one installed Nerd Font regular face for private-use UI glyphs.
fn load_nerd_font() -> Option<FontFace> {
    let db = database();
    let family = db
        .faces()
        .flat_map(|face| face.families.iter())
        .map(|(name, _)| name.as_str())
        .find(|name| {
            let marker = b"Nerd Font";
            name.as_bytes()
                .windows(marker.len())
                .any(|window| window.eq_ignore_ascii_case(marker))
        })?;

    load_face(
        db,
        family,
        fontdb::Weight::NORMAL,
        fontdb::Style::Normal,
        false,
        false,
    )
}

/// Loads one regular CJK face for UI text, preferring the standard Windows UI
/// families. Other platforms retain the existing proportional fallback chain.
fn load_system_cjk_font() -> Option<FontFace> {
    if !cfg!(windows) {
        return None;
    }
    let db = database();
    CJK_UI_FACE_CANDIDATES.iter().find_map(|family| {
        load_face(
            db,
            family,
            fontdb::Weight::NORMAL,
            fontdb::Style::Normal,
            false,
            false,
        )
    })
}

fn load_installed_families() -> Vec<String> {
    let db = database();

    // Some families appear on several faces; treat a family as monospace when
    // any of its faces is, so grouping and the settings list agree.
    let monospace_names: HashSet<String> = db
        .faces()
        .filter(|face| face.monospaced)
        .flat_map(|face| face.families.iter().map(|(name, _)| name.to_lowercase()))
        .collect();

    let mut families: Vec<(bool, String)> = Vec::new();
    let mut seen = HashSet::new();
    for face in db.faces() {
        for (name, _) in &face.families {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let key = name.to_lowercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            families.push((monospace_names.contains(&key), name.to_owned()));
        }
    }

    // Stable grouping: monospace faces first, then case-insensitive names.
    families.sort_by_cached_key(|(monospaced, name)| (!*monospaced, name.to_lowercase()));
    families.into_iter().map(|(_, name)| name).collect()
}

/// Loads a font family for the terminal grid.
///
/// Returns the regular font file bytes plus the face index within that file,
/// or `None` when no installed face matches `family`. Typographic and legacy
/// family names are both considered by `fontdb`; matching here is
/// case-insensitive.
pub fn load_terminal_font(family: &str) -> Option<(Vec<u8>, u32)> {
    let font = load_terminal_font_faces(family)?;
    Some(((*font.regular.data).clone(), font.regular.index))
}

/// The regular and real styled faces of one terminal font family.
#[derive(Clone)]
pub struct TerminalFont {
    pub regular: FontFace,
    pub bold: Option<FontFace>,
    pub italic: Option<FontFace>,
    pub bold_italic: Option<FontFace>,
}

/// Loads a terminal family together with any real bold and italic faces.
///
/// A family that only ships one face (or a variable font whose bold comes from
/// the `wght` axis) returns `None` for the styles it does not install; the
/// atlas synthesizes those styles instead.
pub fn load_terminal_font_faces(family: &str) -> Option<TerminalFont> {
    let requested = family.trim();
    if requested.is_empty() {
        return None;
    }

    let db = database();
    let resolved = resolve_family(db, requested)?;
    let regular = load_face(
        db,
        &resolved,
        fontdb::Weight::NORMAL,
        fontdb::Style::Normal,
        false,
        false,
    )?;

    Some(TerminalFont {
        regular,
        bold: load_face(
            db,
            &resolved,
            fontdb::Weight::BOLD,
            fontdb::Style::Normal,
            true,
            false,
        ),
        italic: load_face(
            db,
            &resolved,
            fontdb::Weight::NORMAL,
            fontdb::Style::Italic,
            false,
            true,
        ),
        bold_italic: load_face(
            db,
            &resolved,
            fontdb::Weight::BOLD,
            fontdb::Style::Italic,
            true,
            true,
        ),
    })
}

/// Resolves a user-supplied family spelling to the installed family name.
fn resolve_family(db: &fontdb::Database, requested: &str) -> Option<String> {
    db.faces()
        .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str()))
        .find(|name| *name == requested)
        .or_else(|| {
            db.faces()
                .flat_map(|face| face.families.iter().map(|(name, _)| name.as_str()))
                .find(|name| name.eq_ignore_ascii_case(requested))
        })
        .map(str::to_owned)
}

/// Loads one face and rejects a closest-weight fallback that is not actually
/// the requested style (for example a regular face when bold was asked for).
fn load_face(
    db: &fontdb::Database,
    family: &str,
    weight: fontdb::Weight,
    style: fontdb::Style,
    bold: bool,
    italic: bool,
) -> Option<FontFace> {
    let families = [fontdb::Family::Name(family)];
    let query = fontdb::Query {
        families: &families,
        weight,
        stretch: fontdb::Stretch::Normal,
        style,
    };
    let id = db.query(&query)?;
    let face = db.face(id)?;

    if !face
        .families
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(family))
    {
        return None;
    }
    let is_italic = matches!(face.style, fontdb::Style::Italic | fontdb::Style::Oblique);
    if italic != is_italic {
        return None;
    }
    if bold && face.weight < fontdb::Weight(600) {
        return None;
    }
    if italic && !bold && face.weight >= fontdb::Weight(600) {
        return None;
    }

    db.with_face_data(id, |data, index| FontFace::new(data.to_vec(), index))
}

/// Loads a real weight-600 face for `family`, if the family ships one.
///
/// A variable face reports its default weight, so it returns `None` here and
/// the caller asks the `wght` axis for 600 instead.
fn load_semibold_face(db: &fontdb::Database, family: &str) -> Option<FontFace> {
    let families = [fontdb::Family::Name(family)];
    let query = fontdb::Query {
        families: &families,
        weight: fontdb::Weight(600),
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    let id = db.query(&query)?;
    let face = db.face(id)?;

    if !face
        .families
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(family))
    {
        return None;
    }
    if !matches!(face.style, fontdb::Style::Normal)
        || face.weight < fontdb::Weight(550)
        || face.weight > fontdb::Weight(650)
    {
        return None;
    }

    db.with_face_data(id, |data, index| FontFace::new(data.to_vec(), index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_font_bytes() {
        assert!(!INTER.is_empty());
        assert!(!INTER_ITALIC.is_empty());
        assert!(!CASCADIA_MONO.is_empty());
    }

    #[test]
    fn ui_family_selection_prefers_variable_text_then_segoe_ui() {
        let available = |names: &[&str]| -> HashSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };

        let all = available(&["Segoe UI Variable Text", "Segoe UI"]);
        assert_eq!(
            select_ui_family(&UI_FACE_CANDIDATES, |family| all.contains(family)),
            Some("Segoe UI Variable Text")
        );

        let static_only = available(&["Segoe UI", "Segoe UI Variable Display"]);
        assert_eq!(
            select_ui_family(&UI_FACE_CANDIDATES, |family| static_only.contains(family)),
            Some("Segoe UI")
        );

        let display_only = available(&["Segoe UI Variable Display"]);
        assert_eq!(
            select_ui_family(&UI_FACE_CANDIDATES, |family| display_only.contains(family)),
            Some("Segoe UI Variable Display")
        );

        assert_eq!(
            select_ui_family(&UI_FACE_CANDIDATES, |_| false),
            None,
            "no installed candidate must fall back to the Inter-only setup"
        );
    }

    #[test]
    fn variable_instance_alias_maps_to_typographic_family() {
        assert_eq!(
            ui_family_alias("Segoe UI Variable Text"),
            Some("Segoe UI Variable")
        );
        assert_eq!(
            ui_family_alias("Segoe UI Variable Display"),
            Some("Segoe UI Variable")
        );
        assert_eq!(ui_family_alias("Segoe UI"), None);
    }

    #[test]
    fn test_system_ui_font_loads_or_falls_back() {
        let found = load_system_ui_font();
        if !cfg!(windows) {
            assert!(found.is_none(), "only Windows supplies the UI face");
            return;
        }
        let Some(font) = found else {
            eprintln!("no Segoe UI face installed; Inter remains the UI font");
            return;
        };
        eprintln!("system UI font: {}", font.family);
        assert!(
            swash::FontRef::from_index(&font.regular.data, font.regular.index as usize).is_some(),
            "{} regular face is not readable",
            font.family
        );
    }

    #[test]
    fn system_font_database_is_shared() {
        assert!(std::ptr::eq(database(), database()));
        let first = installed_families();
        let second = installed_families();
        assert_eq!(first, second);
    }

    #[test]
    fn installed_families_reuses_cached_storage() {
        let first = installed_families();
        let second = installed_families();
        assert!(
            std::ptr::eq(first, second),
            "installed_families must return the cached slice, not a clone"
        );
        assert_eq!(first.len(), second.len());
    }

    #[test]
    fn test_install_text_options() {
        let ctx = egui::Context::default();
        install(&ctx);
        let options = ctx.global_style().visuals.text_options;
        assert!(options.font_hinting, "UI text keeps hinting");
        assert!(
            !options.subpixel_binning,
            "hinting already grid-fits advances; binning only blurs UI text"
        );
        assert!(
            ctx.tessellation_options(|options| options.round_text_to_pixels),
            "text origins are rounded by epaint; our style must not flip this"
        );
    }

    #[test]
    fn identical_metrics_need_no_baseline_offset() {
        let metrics = FaceMetrics {
            ascent: 0.8,
            descent: 0.2,
            line_gap: 0.1,
        };
        assert_eq!(baseline_offset_factor(metrics, metrics), 0.0);
    }

    #[test]
    fn fallback_with_a_large_line_gap_shifts_onto_the_primary_baseline() {
        // A fallback whose ascent and line gap dwarf the primary's is placed
        // with its baseline below the Latin baseline; the negative factor
        // lifts it back onto the primary baseline.
        let primary = FaceMetrics {
            ascent: 0.8,
            descent: 0.2,
            line_gap: 0.0,
        };
        let face = FaceMetrics {
            ascent: 2.2,
            descent: 0.2,
            line_gap: 1.0,
        };
        let offset = baseline_offset_factor(primary, face);
        assert!(
            offset < 0.0,
            "a fallback with a large line gap must shift up, got {offset}"
        );
    }

    #[test]
    fn baseline_offset_is_clamped() {
        let primary = FaceMetrics {
            ascent: 0.8,
            descent: 0.2,
            line_gap: 0.0,
        };
        let huge = FaceMetrics {
            ascent: 4.0,
            descent: 4.0,
            line_gap: 4.0,
        };
        assert_eq!(baseline_offset_factor(primary, huge), 0.5);
        assert_eq!(baseline_offset_factor(huge, primary), -0.5);
    }

    #[test]
    fn registered_faces_carry_a_bounded_baseline_offset() {
        let fonts = build_font_definitions();
        let primary = primary_metrics(load_system_ui_font().as_ref());
        for key in [
            INTER_KEY,
            INTER_ITALIC_KEY,
            INTER_BOLD_KEY,
            INTER_SEMIBOLD_KEY,
        ] {
            let font = &fonts.font_data[key];
            assert!(font.tweak.y_offset_factor.is_finite(), "{key}");
            assert!(
                font.tweak.y_offset_factor.abs() <= 0.5,
                "{key} offset {} escaped the clamp",
                font.tweak.y_offset_factor
            );
        }
        if let Some(primary) = primary {
            assert!(primary.height() > 0.0, "primary metrics must be positive");
        }
    }

    #[test]
    fn semibold_family_resolves_to_a_registered_face() {
        assert_eq!(
            semibold_primary(false),
            INTER_SEMIBOLD_KEY,
            "without a system face the semibold family is Inter at wght 600"
        );

        let fonts = build_font_definitions();
        let family = fonts
            .families
            .get(&FontFamily::Name(FAMILY_UI_SEMIBOLD.into()))
            .expect("semibold family must be registered");
        assert!(!family.is_empty());
        for key in family {
            assert!(
                fonts.font_data.contains_key(key),
                "{key} is in the semibold family but has no font data"
            );
        }
        // Invariant: the semibold family starts with the system semibold face when
        // one exists, otherwise with the bundled Inter semibold, and always ends
        // with the proportional fallback chain. The primary therefore follows the
        // same `semibold_face` predicate the builder uses, not the mere presence
        // of a system UI family (a static face has no `wght` axis to reweight).
        let has_system_semibold = load_system_ui_font()
            .as_ref()
            .and_then(|font| semibold_face(font, None))
            .is_some();
        let expected = semibold_primary(has_system_semibold);
        assert_eq!(family.first().map(String::as_str), Some(expected));
    }

    #[test]
    fn semibold_family_ends_with_the_proportional_chain() {
        let fonts = build_font_definitions();
        let proportional = fonts
            .families
            .get(&FontFamily::Proportional)
            .expect("proportional family is always registered")
            .clone();
        assert!(
            !proportional.is_empty(),
            "the proportional chain must not be empty"
        );

        let family = fonts
            .families
            .get(&FontFamily::Name(FAMILY_UI_SEMIBOLD.into()))
            .expect("semibold family must be registered");
        assert!(
            family.len() >= proportional.len(),
            "semibold chain is shorter than the proportional fallbacks: {family:?}"
        );
        assert_eq!(
            &family[family.len() - proportional.len()..],
            proportional.as_slice(),
            "the proportional chain must be the tail of the semibold chain, so \
             emoji, CJK and egui icon glyphs still resolve"
        );

        let unique: HashSet<&String> = family.iter().collect();
        assert_eq!(
            unique.len(),
            family.len(),
            "duplicate key in the semibold chain: {family:?}"
        );
    }

    #[test]
    fn proportional_text_resolves_cjk_glyphs() {
        let ctx = egui::Context::default();
        ctx.set_fonts(build_font_definitions());
        let font = egui::FontId::proportional(crate::design::Tokens::default().font_body);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.ctx().fonts_mut(|fonts| {
                for character in "你好".chars() {
                    assert!(
                        fonts.has_glyph(&font, character),
                        "UI text must resolve {character} for the search editor"
                    );
                }
            });
        });
        output.textures_delta.clear();
    }

    #[test]
    fn tab_title_semibold_resolves_nerd_font_glyph() {
        if load_terminal_font_faces("CaskaydiaCove Nerd Font").is_none() {
            eprintln!("skipping tab-title glyph assertion: Nerd Font is not installed");
            return;
        }

        let ctx = egui::Context::default();
        ctx.set_fonts(build_font_definitions());
        let title_font = crate::chrome::tab_title_font(crate::design::Tokens::default().font_body);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(
                ui.ctx()
                    .fonts_mut(|fonts| fonts.has_glyph(&title_font, '\u{f00e4}')),
                "tab-title UI semibold must resolve U+F00E4 through the installed Nerd Font"
            );
        });
        output.textures_delta.clear();
    }

    #[test]
    fn semibold_tweak_requires_a_weight_axis() {
        assert!(
            has_weight_axis(&FontFace::new(INTER.to_vec(), 0)),
            "bundled Inter carries a wght axis"
        );

        // An unreadable face has no axis: the guard must refuse to synthesise a
        // weight and leave the bundled Inter semibold definition in place.
        let static_face = FontFace::new(vec![0u8; 64], 0);
        assert!(
            !has_weight_axis(&static_face),
            "a face without a wght axis must not be treated as variable"
        );
        let font = SystemUiFont {
            family: "illness-not-installed".to_owned(),
            regular: static_face,
            bold: None,
            italic: None,
        };
        assert!(
            semibold_face(&font, None).is_none(),
            "a static face must fall back to bundled Inter at wght 600"
        );
    }

    #[test]
    fn test_installed_families_sorted_and_monospace_first() {
        let families = installed_families();
        if families.is_empty() {
            eprintln!("skipping installed-family assertions: no system fonts");
            return;
        }

        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let is_monospace = |family: &str| {
            db.faces().any(|face| {
                face.monospaced
                    && face
                        .families
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case(family))
            })
        };

        let mut previous: Option<(bool, String)> = None;
        let mut seen_proportional = false;
        for family in families {
            let monospace = is_monospace(family);
            assert!(
                !monospace || !seen_proportional,
                "monospace family {family:?} ranked after a proportional family"
            );
            seen_proportional |= !monospace;

            if let Some((previous_monospace, previous_name)) = &previous
                && *previous_monospace == monospace
            {
                assert!(
                    previous_name.to_lowercase() <= family.to_lowercase(),
                    "{family:?} sorts before {previous_name:?} in the same group"
                );
            }
            previous = Some((monospace, family.clone()));
        }
    }

    #[test]
    fn test_per_user_nerd_font_is_listed() {
        let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
            return;
        };
        let user_fonts = std::path::PathBuf::from(local_app_data)
            .join("Microsoft")
            .join("Windows")
            .join("Fonts");
        let installed = user_fonts.join("CaskaydiaCoveNerdFont-Regular.ttf");
        if !installed.is_file() {
            eprintln!("skipping per-user font assertion: Nerd Font is not installed");
            return;
        }

        let families = installed_families();
        assert!(
            families
                .iter()
                .any(|family| family == "CaskaydiaCove Nerd Font"),
            "per-user CaskaydiaCove Nerd Font missing from installed families"
        );
    }

    #[test]
    fn test_load_terminal_font() {
        let family = installed_families()
            .iter()
            .find(|family| family.as_str() == "Cascadia Mono")
            .or_else(|| installed_families().first())
            .cloned();
        let Some(family) = family else {
            eprintln!("skipping load assertion: no system fonts");
            return;
        };

        let (data, index) =
            load_terminal_font(&family).unwrap_or_else(|| panic!("{family:?} should load"));
        assert!(!data.is_empty(), "{family:?} returned empty font data");
        assert!(
            swash::FontRef::from_index(&data, index as usize).is_some(),
            "{family:?} face index {index} is not readable"
        );
    }

    #[test]
    fn test_load_terminal_font_faces_nerd_font_styles() {
        let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
            return;
        };
        let user_fonts = std::path::PathBuf::from(local_app_data)
            .join("Microsoft")
            .join("Windows")
            .join("Fonts");
        let installed = user_fonts.join("CaskaydiaCoveNerdFont-Regular.ttf");
        if !installed.is_file() {
            eprintln!("skipping styled-face assertion: Nerd Font is not installed");
            return;
        }

        let font =
            load_terminal_font_faces("CaskaydiaCove Nerd Font").expect("Nerd Font should load");
        let bold = font.bold.expect("Nerd Font should load its Bold face");
        let italic = font.italic.expect("Nerd Font should load its Italic face");
        let bold_italic = font
            .bold_italic
            .expect("Nerd Font should load its BoldItalic face");

        for (label, face) in [
            ("regular", &font.regular),
            ("bold", &bold),
            ("italic", &italic),
            ("bold italic", &bold_italic),
        ] {
            assert!(
                swash::FontRef::from_index(&face.data, face.index as usize).is_some(),
                "{label} face index {} is not readable",
                face.index
            );
        }
        assert!(
            !Arc::ptr_eq(&font.regular.data, &bold.data),
            "Bold should be a separate static font file"
        );
    }

    #[test]
    fn test_load_missing_font_returns_none() {
        assert!(load_terminal_font("definitely-not-a-font").is_none());
        assert!(load_terminal_font("").is_none());
    }
}
