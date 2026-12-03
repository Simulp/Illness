use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Vec2, Visuals};
use illness_core::{Material, Rgb, Theme};

use crate::fonts::{self, FAMILY_UI_SEMIBOLD};

/// Convert a terminal theme colour into an egui colour.
pub fn color(rgb: Rgb) -> Color32 {
    Color32::from_rgb(rgb.r, rgb.g, rgb.b)
}

/// Snap a logical UI size so it rasterizes at a whole physical pixel.
///
/// egui lays text out in logical points and then scales by the display's
/// pixels-per-point. A fractional product (`14 × 1.25 = 17.5 px`) makes glyph
/// bitmaps snap to integer rows while advances stay fractional, which shows up
/// as uneven letter spacing. Snapping here keeps both integral.
///
/// Invalid or non-positive scales are treated as 1.0, and the result never
/// drops below one logical point so text stays legible.
pub fn snap_ui_size(size: f32, ppp: f32) -> f32 {
    let ppp = if ppp.is_finite() && ppp > 0.0 {
        ppp
    } else {
        1.0
    };
    ((size * ppp).round() / ppp).max(1.0)
}

/// Proportional UI [`FontId`] at `size` logical points, scaled to land on a
/// whole physical pixel at `ppp` (see [`snap_ui_size`]).
pub fn ui_font(size: f32, ppp: f32) -> FontId {
    FontId::proportional(snap_ui_size(size, ppp))
}

/// Monospace UI [`FontId`] at `size` logical points, scaled to land on a whole
/// physical pixel at `ppp` (see [`snap_ui_size`]).
pub fn ui_mono_font(size: f32, ppp: f32) -> FontId {
    FontId::monospace(snap_ui_size(size, ppp))
}

/// [`ui_font`] at the scale of `ui`'s context.
pub fn snapped_font(ui: &egui::Ui, size: f32) -> FontId {
    ui_font(size, ui.ctx().pixels_per_point())
}

/// [`ui_mono_font`] at the scale of `ui`'s context.
pub fn snapped_mono_font(ui: &egui::Ui, size: f32) -> FontId {
    ui_mono_font(size, ui.ctx().pixels_per_point())
}

/// A [`egui::TextFormat`] for a single line that pins the row to the font's own
/// line height.
///
/// Without an explicit `line_height` epaint recomputes the row from whatever
/// faces happened to serve the glyphs, so a row that mixes Latin with a
/// fallback drifts vertically between frames. Pinning it keeps single-line
/// chrome (tabs, captions, list rows) on a stable baseline.
pub fn single_line_format(
    ui: &egui::Ui,
    font: egui::FontId,
    color: egui::Color32,
) -> egui::TextFormat {
    let line_height = ui.ctx().fonts_mut(|fonts| fonts.row_height(&font));
    egui::TextFormat {
        line_height: Some(line_height),
        ..egui::TextFormat::simple(font, color)
    }
}

/// Distance from the middle of `font`'s line box to the middle of a capital
/// `"H"` in the same font.
///
/// egui centres text in the line box, but faces with asymmetric metrics (a
/// large descender or line gap) put the cap centre off the box centre, so
/// vertically centred labels look low. Add this offset to the text position to
/// centre on cap height instead:
///
/// ```ignore
/// let y = rect.center().y + design::cap_center_offset(ui, &font);
/// ```
///
/// Returns `0.0` when the glyph has no renderable bounds.
pub fn cap_center_offset(ui: &egui::Ui, font: &egui::FontId) -> f32 {
    let color = ui.visuals().text_color();
    let galley = ui
        .painter()
        .layout_no_wrap("H".to_owned(), font.clone(), color);
    let Some(row) = galley.rows.first() else {
        return 0.0;
    };
    let bounds = row.visuals.mesh_bounds;
    if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return 0.0;
    }
    let line_middle = row.pos.y + row.size.y * 0.5;
    line_middle - bounds.center().y
}

/// Semibold UI text at `size` logical points.
///
/// Uses the named [`FAMILY_UI_SEMIBOLD`] family, which `fonts::install`
/// registers from the system UI face at weight 600 and falls back to bundled
/// Inter at `wght` 600.
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FAMILY_UI_SEMIBOLD.into()))
}

/// Alpha for chrome surfaces painted over the window material. Opaque for
/// Solid, and progressively more translucent for Mica and Acrylic so the
/// compositor backdrop actually shows through.
pub fn material_alpha(material: Material) -> u8 {
    match material {
        Material::Solid => 255,
        Material::Mica => 210,
        Material::Acrylic => 185,
    }
}

/// Mix `amount` of `other` into `base` (sRGB-space interpolation).
pub fn mix(base: Color32, other: Color32, amount: f32) -> Color32 {
    let channel =
        |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * amount).round() as u8;
    Color32::from_rgb(
        channel(base.r(), other.r()),
        channel(base.g(), other.g()),
        channel(base.b(), other.b()),
    )
}

/// Fade a colour for an animation by scaling only its alpha. Unlike
/// [`Color32::gamma_multiply`] this keeps the RGB channels intact, so a dark
/// hover does not flash darker while it fades in.
pub fn fade(color: Color32, opacity: f32) -> Color32 {
    let alpha = (255.0 * opacity.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tokens {
    pub gap_xs: f32,
    pub gap_sm: f32,
    pub gap_md: f32,
    pub gap_lg: f32,

    pub radius_xs: f32,
    pub radius_sm: f32,
    pub radius_md: f32,
    pub radius_lg: f32,

    pub titlebar_h: f32,
    pub tabbar_h: f32,
    pub caption_w: f32,

    pub font_small: f32,
    pub font_body: f32,
    pub font_title: f32,
    pub font_header: f32,

    pub bg: Color32,
    pub bg_elev: Color32,
    pub bg_sunken: Color32,
    /// Filled surface for editable controls, distinct from the page and card.
    pub control_bg: Color32,
    /// Resting border for editable controls and inactive switches.
    pub control_border: Color32,
    pub card_bg: Color32,
    pub card_border: Color32,
    pub border: Color32,
    pub text: Color32,
    pub text_dim: Color32,
    pub accent: Color32,
    pub hover: Color32,
    pub danger: Color32,
    pub selection: Color32,

    // Aliases kept for the other UI modules and existing callers.
    pub bg_elevated: Color32,
    pub bg_hover: Color32,
    pub bg_active: Color32,
    pub fg: Color32,
    pub fg_muted: Color32,
    pub accent_hover: Color32,
    pub warning: Color32,
    pub success: Color32,
    pub titlebar_height: f32,
    pub tab_height: f32,
    pub caption_width: f32,
    pub caption_height: f32,
}

impl Default for Tokens {
    fn default() -> Self {
        Self::from_theme(Theme::by_name("Illness Dark"))
    }
}

impl Tokens {
    pub fn from_theme(theme: &Theme) -> Self {
        let light = theme.is_light();
        let bg = color(theme.bg);
        let text = color(theme.fg);
        let accent = color(theme.accent);

        let bg_elev = mix(bg, Color32::WHITE, 0.06);
        let bg_sunken = mix(bg, Color32::BLACK, 0.05);

        // Fluent controls sit on a quiet filled surface with a visible but
        // restrained border. Keep the polarity correct in both theme families.
        let control_bg = if light {
            mix(bg, Color32::BLACK, 0.04)
        } else {
            bg_sunken
        };
        let control_border = if light {
            mix(bg, Color32::BLACK, 0.18)
        } else {
            mix(bg, Color32::WHITE, 0.16)
        };

        let card_bg = if light {
            mix(bg, Color32::BLACK, 0.025)
        } else {
            mix(bg, Color32::WHITE, 0.035)
        };

        let card_border = if light {
            mix(bg, Color32::BLACK, 0.08)
        } else {
            mix(bg, Color32::WHITE, 0.07)
        };

        let border = if light {
            mix(bg, Color32::BLACK, 0.10)
        } else {
            mix(bg, Color32::WHITE, 0.08)
        };

        let hover = if light {
            mix(bg, Color32::BLACK, 0.08)
        } else {
            mix(bg, Color32::WHITE, 0.10)
        };

        let text_dim = mix(bg, text, if light { 0.65 } else { 0.60 });
        let danger = Color32::from_rgb(0xE5, 0x53, 0x4B);

        Self {
            gap_xs: 4.0,
            gap_sm: 8.0,
            gap_md: 12.0,
            gap_lg: 20.0,

            // Windows Fluent controls use a compact corner; larger surfaces
            // retain the softer 8/12 point radii below.
            radius_xs: 2.0,
            radius_sm: 4.0,
            radius_md: 8.0,
            radius_lg: 12.0,

            titlebar_h: 40.0,
            tabbar_h: 34.0,
            caption_w: 48.0,

            font_small: 12.0,
            font_body: 14.0,
            font_title: 16.0,
            font_header: 22.0,

            bg,
            bg_elev,
            bg_sunken,
            control_bg,
            control_border,
            card_bg,
            card_border,
            border,
            text,
            text_dim,
            accent,
            hover,
            danger,
            selection: mix(bg, accent, 0.30),

            bg_elevated: bg_elev,
            bg_hover: hover,
            bg_active: if light {
                mix(bg, Color32::BLACK, 0.12)
            } else {
                mix(bg, Color32::WHITE, 0.12)
            },
            fg: text,
            fg_muted: text_dim,
            accent_hover: mix(accent, Color32::WHITE, 0.15),
            warning: Color32::from_rgb(0xF0, 0xB2, 0x32),
            success: Color32::from_rgb(0x6C, 0xCB, 0x5F),
            titlebar_height: 40.0,
            tab_height: 34.0,
            caption_width: 48.0,
            caption_height: 40.0,
        }
    }

    /// WCAG contrast of primary text on the base background.
    pub fn contrast_ok(&self) -> bool {
        contrast_ratio(self.text, self.bg) >= 4.5
    }

    /// The same tokens with every font size snapped to a whole physical pixel
    /// at `ppp` (see [`snap_ui_size`]).
    pub fn snapped(mut self, ppp: f32) -> Self {
        self.font_small = snap_ui_size(self.font_small, ppp);
        self.font_body = snap_ui_size(self.font_body, ppp);
        self.font_title = snap_ui_size(self.font_title, ppp);
        self.font_header = snap_ui_size(self.font_header, ppp);
        self
    }
}

/// WCAG 2.x relative luminance.
fn luminance(color: Color32) -> f32 {
    fn linear(channel: u8) -> f32 {
        let channel = f32::from(channel) / 255.0;
        if channel <= 0.040_45 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    }
    0.212_6 * linear(color.r()) + 0.715_2 * linear(color.g()) + 0.072_2 * linear(color.b())
}

fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let (lighter, darker) = {
        let (la, lb) = (luminance(a), luminance(b));
        if la >= lb { (la, lb) } else { (lb, la) }
    };
    (lighter + 0.05) / (darker + 0.05)
}

/// A small status/accent dot, e.g. the profile colour on a tab.
pub fn dot(painter: &egui::Painter, center: egui::Pos2, radius: f32, color: Color32) {
    painter.circle_filled(center, radius, color);
}

/// Compact rounded label used for badges and hints.
pub fn pill(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let padding = Vec2::new(8.0, 4.0);
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        FontId::new(11.0, FontFamily::Proportional),
        color,
    );
    let (rect, response) =
        ui.allocate_exact_size(galley.size() + padding * 2.0, egui::Sense::hover());
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(255),
        Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 35),
    );
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, color);
    response
}

fn style_widget(widget: &mut egui::style::WidgetVisuals, fill: Color32, tokens: &Tokens) {
    widget.bg_fill = fill;
    widget.weak_bg_fill = fill;
    widget.bg_stroke = Stroke::new(1.0, tokens.border);
    widget.fg_stroke = Stroke::new(1.0, tokens.text);
    widget.corner_radius = CornerRadius::same(tokens.radius_sm as u8);
    widget.expansion = 0.0;
}

/// Track colour for a themed slider: a mid-tone between the sunken surface and
/// the text colour, so the rail stays visible on dark and light cards without
/// competing with the accent fill.
pub fn slider_rail(tokens: &Tokens) -> Color32 {
    mix(tokens.bg_sunken, tokens.text, 0.28)
}

/// Scoped style for an [`egui::Slider`]: a visible rail, an accent fill from the
/// start of the range to the handle, and a handle that reads against the rail at
/// rest, while hovered and while dragged.
///
/// Disabled sliders inherit the same style; egui mutes them with the UI's
/// disabled alpha, so the rail stays discernible but dimmed.
pub fn slider_style(tokens: &Tokens) -> egui::style::StyleModifier {
    let tokens = *tokens;
    egui::style::StyleModifier::new(move |style| {
        let rail = slider_rail(&tokens);
        let visuals = &mut style.visuals;

        // Draw the filled portion from the start of the range to the handle.
        visuals.slider_trailing_fill = true;
        visuals.selection.bg_fill = tokens.accent;

        // At rest the rail and the handle share `bg_fill` (egui paints the rail
        // from `widgets.inactive` and the handle from the same state), so the
        // handle is separated by a bright ring instead of a separate fill.
        visuals.widgets.inactive.bg_fill = rail;
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.5, tokens.text);

        // Hovered and dragged: the handle turns accent with a contrasting ring
        // and grows slightly, so it still reads on top of the accent fill.
        visuals.widgets.hovered.bg_fill = tokens.accent;
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, tokens.bg);
        visuals.widgets.hovered.expansion = 1.0;

        visuals.widgets.active.bg_fill = tokens.accent;
        visuals.widgets.active.fg_stroke = Stroke::new(2.0, tokens.bg);
        visuals.widgets.active.expansion = 2.0;

        visuals.widgets.open.bg_fill = tokens.accent;
        visuals.widgets.open.fg_stroke = Stroke::new(1.5, tokens.bg);
    })
}

/// Install theme colours, spacing and text styles.
///
/// `ppp` is the display's pixels-per-point (`ctx.pixels_per_point()`); every
/// token font size is snapped with it so UI text lands on whole physical
/// pixels. This must be re-run whenever `ppp` changes: the font-data guard in
/// [`fonts::install`] is independent of the display scale, but the sizes and
/// styles set here are not cached, so a later call at a new `ppp` rebuilds
/// them.
pub fn install(ctx: &egui::Context, theme: &Theme, material: Material, ppp: f32) {
    fonts::install(ctx);

    let tokens = Tokens::from_theme(theme).snapped(ppp);
    let egui_theme = if theme.is_light() {
        egui::Theme::Light
    } else {
        egui::Theme::Dark
    };
    ctx.set_theme(egui_theme);

    let mut visuals = if theme.is_light() {
        Visuals::light()
    } else {
        Visuals::dark()
    };

    visuals.dark_mode = !theme.is_light();
    visuals.text_options.font_hinting = true;
    // Hinting snaps glyph advances to the pixel grid, so subpixel binning has
    // nothing left to correct: it only costs atlas space and blurs the glyphs.
    // UI text therefore uses hinted, whole-pixel positioning. The terminal grid
    // renders through its own glyph atlas and is unaffected by this option.
    visuals.text_options.subpixel_binning = false;
    // Text origins need no manual snapping: epaint rounds every text shape's
    // origin to whole physical pixels via `TessellationOptions::round_text_to_pixels`
    // (on by default in egui 0.37). Keep that invariant instead of moving shapes.
    debug_assert!(
        ctx.tessellation_options(|options| options.round_text_to_pixels),
        "UI text relies on epaint rounding text origins to physical pixels"
    );
    visuals.override_text_color = Some(tokens.text);
    visuals.panel_fill = if material == Material::Solid {
        tokens.bg
    } else {
        Color32::TRANSPARENT
    };
    visuals.window_fill = Color32::TRANSPARENT;
    visuals.window_stroke = Stroke::new(1.0, tokens.border);
    visuals.window_corner_radius = CornerRadius::same(tokens.radius_md as u8);
    visuals.menu_corner_radius = CornerRadius::same(tokens.radius_md as u8);
    visuals.extreme_bg_color = tokens.bg;
    visuals.faint_bg_color = tokens.bg_elev;
    visuals.code_bg_color = tokens.bg_sunken;
    visuals.text_edit_bg_color = Some(tokens.control_bg);
    visuals.selection.bg_fill = tokens.selection;
    visuals.selection.stroke = Stroke::new(1.0, tokens.text);
    visuals.hyperlink_color = tokens.accent;
    visuals.warn_fg_color = Color32::from_rgb(0xF0, 0xB2, 0x32);
    visuals.error_fg_color = tokens.danger;

    style_widget(&mut visuals.widgets.noninteractive, tokens.bg_elev, &tokens);
    style_widget(&mut visuals.widgets.inactive, tokens.bg_elev, &tokens);
    style_widget(&mut visuals.widgets.hovered, tokens.hover, &tokens);
    style_widget(&mut visuals.widgets.active, tokens.bg_sunken, &tokens);
    style_widget(&mut visuals.widgets.open, tokens.hover, &tokens);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, tokens.border);

    ctx.set_visuals(visuals);

    ctx.style_mut_of(egui_theme, |style| {
        style.spacing.item_spacing = Vec2::new(tokens.gap_sm, 6.0);
        style.spacing.button_padding = Vec2::new(tokens.gap_sm, 5.0);
        style.spacing.interact_size = Vec2::new(28.0, 26.0);
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.handle_min_length = 32.0;
        style.text_styles.insert(
            TextStyle::Body,
            FontId::new(tokens.font_body, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(tokens.font_body, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(tokens.font_small, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(tokens.font_title, FontFamily::Proportional),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dark_contrast() {
        let tokens = Tokens::from_theme(Theme::by_name("illness-dark"));
        assert!(
            contrast_ratio(tokens.text, tokens.bg) >= 7.0,
            "dark contrast: {}",
            contrast_ratio(tokens.text, tokens.bg)
        );
        assert!(tokens.contrast_ok());
    }

    #[test]
    fn test_light_contrast() {
        let tokens = Tokens::from_theme(Theme::by_name("light"));
        assert!(
            contrast_ratio(tokens.text, tokens.bg) >= 7.0,
            "light contrast: {}",
            contrast_ratio(tokens.text, tokens.bg)
        );
        assert!(tokens.contrast_ok());
    }

    #[test]
    fn light_muted_aa() {
        for theme in Theme::all().iter().filter(|theme| theme.is_light()) {
            let tokens = Tokens::from_theme(theme);
            assert_ne!(
                tokens.text_dim, tokens.text,
                "{} inactive text must remain muted",
                theme.name
            );
            for (surface, bg) in [
                ("bg", tokens.bg),
                ("card_bg", tokens.card_bg),
                ("bg_sunken", tokens.bg_sunken),
                ("control_bg", tokens.control_bg),
            ] {
                let ratio = contrast_ratio(tokens.text_dim, bg);
                assert!(
                    ratio >= 4.5,
                    "{} text_dim on {surface}: {ratio:.4}",
                    theme.name
                );
            }
        }

        for (name, [r, g, b]) in [
            ("Illness Dark", [0x85, 0x85, 0x8b]),
            ("Campbell", [0x7f, 0x7f, 0x7f]),
            ("One Half Dark", [0x94, 0x97, 0x9e]),
            ("Nord", [0x94, 0x9a, 0xa5]),
            ("Gruvbox Dark", [0x9d, 0x93, 0x7b]),
            ("Solarized Dark", [0x4f, 0x6a, 0x70]),
        ] {
            let tokens = Tokens::from_theme(Theme::by_name(name));
            assert_eq!(
                tokens.text_dim,
                Color32::from_rgb(r, g, b),
                "{name} dark muted token changed"
            );
        }
    }

    #[test]
    fn test_tokens_radius() {
        let tokens = Tokens::from_theme(Theme::by_name("illness-dark"));
        assert_eq!(tokens.radius_sm, 4.0);
        assert_eq!(tokens.radius_md, 8.0);
        assert_eq!(tokens.radius_xs, 2.0);
        assert_eq!(tokens.gap_xs, 4.0);
        assert_eq!(tokens.titlebar_h, 40.0);
        assert_eq!(tokens.tabbar_h, 34.0);
        assert_eq!(tokens.caption_w, 48.0);
    }

    #[test]
    fn fluent_control_surfaces_are_distinct_and_legible() {
        for theme in Theme::all() {
            let tokens = Tokens::from_theme(theme);
            assert_ne!(tokens.control_bg, tokens.bg, "{} control fill", theme.name);
            assert_ne!(
                tokens.control_bg, tokens.card_bg,
                "{} control should read above a card",
                theme.name
            );
            assert_ne!(
                tokens.control_border, tokens.card_border,
                "{} control edge should differ from card edge",
                theme.name
            );
            assert!(
                contrast_ratio(tokens.text, tokens.control_bg) >= 4.5,
                "{} control text contrast",
                theme.name
            );
        }
    }

    #[test]
    fn test_tokens_accent_and_danger() {
        let tokens = Tokens::from_theme(Theme::by_name("nord"));
        assert_eq!(tokens.accent, Color32::from_rgb(0x88, 0xC0, 0xD0));
        assert_eq!(tokens.danger, Color32::from_rgb(0xE5, 0x53, 0x4B));
    }

    #[test]
    fn test_slider_rail_reads_against_cards() {
        for name in ["illness-dark", "light", "nord"] {
            let tokens = Tokens::from_theme(Theme::by_name(name));
            let rail = slider_rail(&tokens);
            let rail_contrast = contrast_ratio(rail, tokens.bg_elev);
            assert!(
                rail_contrast >= 1.4,
                "{name} rail {rail:?} on card: {rail_contrast}"
            );
            let handle_contrast = contrast_ratio(tokens.text, rail);
            assert!(
                handle_contrast >= 3.0,
                "{name} handle ring on rail: {handle_contrast}"
            );
            let fill_contrast = contrast_ratio(tokens.accent, rail);
            assert!(
                fill_contrast >= 1.4,
                "{name} accent fill {fill_contrast} on rail"
            );
        }
    }

    #[test]
    fn test_slider_style_sets_rail_fill_and_trailing_fill() {
        let tokens = Tokens::from_theme(Theme::by_name("illness-dark"));
        let mut style = egui::Style::default();
        slider_style(&tokens).apply(&mut style);
        assert!(style.visuals.slider_trailing_fill);
        assert_eq!(style.visuals.widgets.inactive.bg_fill, slider_rail(&tokens));
        assert_eq!(style.visuals.selection.bg_fill, tokens.accent);
        assert_eq!(style.visuals.widgets.hovered.bg_fill, tokens.accent);
        assert_eq!(style.visuals.widgets.active.bg_fill, tokens.accent);
    }

    #[test]
    fn material_alpha_gets_more_translucent() {
        assert_eq!(material_alpha(Material::Solid), 255);
        assert_eq!(material_alpha(Material::Mica), 210);
        assert_eq!(material_alpha(Material::Acrylic), 185);
    }

    #[test]
    fn hover_is_distinct_from_the_elevated_surface() {
        for theme in Theme::all() {
            let tokens = Tokens::from_theme(theme);
            assert_ne!(
                tokens.hover, tokens.bg_elev,
                "hover must not equal the elevated surface for {}",
                theme.name
            );
            assert_ne!(
                tokens.hover, tokens.bg,
                "hover must not equal the base surface for {}",
                theme.name
            );
        }
    }

    #[test]
    fn snap_ui_size_lands_on_whole_physical_pixels() {
        for ppp in [1.0_f32, 1.25, 1.5, 1.75] {
            let snapped = snap_ui_size(14.0, ppp);
            let physical = snapped * ppp;
            assert!(
                (physical - physical.round()).abs() < 1e-3,
                "ppp {ppp} -> {physical} px"
            );
            assert!((snapped - 14.0).abs() <= 0.5);
        }
    }

    #[test]
    fn snap_ui_size_never_below_one() {
        for ppp in [0.0_f32, -1.0, f32::NAN, f32::INFINITY] {
            assert!(
                snap_ui_size(0.0, ppp) >= 1.0,
                "ppp {ppp} must not return a sub-pixel size"
            );
        }
        assert_eq!(snap_ui_size(0.4, 1.0), 1.0);
        assert_eq!(snap_ui_size(14.0, 1.0), 14.0);
        assert!((snap_ui_size(14.0, 1.25) - 14.4).abs() < 1e-3);
    }

    #[test]
    fn ui_font_lands_on_whole_physical_pixels() {
        for ppp in [1.0_f32, 1.25, 1.5] {
            for size in [10.5_f32, 11.0, 11.5, 12.0, 12.5, 13.5, 14.5, 15.0] {
                let proportional = ui_font(size, ppp);
                let mono = ui_mono_font(size, ppp);
                for font in [&proportional, &mono] {
                    let physical = font.size * ppp;
                    assert!(
                        (physical - physical.round()).abs() < 1e-3,
                        "ppp {ppp} size {size} -> {physical} px"
                    );
                }
                assert_eq!(proportional.family, FontFamily::Proportional);
                assert_eq!(mono.family, FontFamily::Monospace);
            }
        }

        let ctx = egui::Context::default();
        let mut probed = None;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                probed = Some((
                    snapped_font(ui, 12.5).size,
                    snapped_mono_font(ui, 12.5).size,
                ));
            });
        });
        output.textures_delta.clear();
        let (proportional, mono) = probed.expect("ui ran");
        let expected = snap_ui_size(12.5, ctx.pixels_per_point());
        assert!((proportional - expected).abs() < 1e-3);
        assert!((mono - expected).abs() < 1e-3);
    }

    #[test]
    fn semibold_uses_the_named_family() {
        let id = semibold(15.0);
        assert_eq!(id.family, FontFamily::Name(FAMILY_UI_SEMIBOLD.into()));
        assert_eq!(id.size, 15.0);
    }

    #[test]
    fn install_does_not_register_an_unused_header_text_style() {
        let ctx = egui::Context::default();
        install(&ctx, Theme::by_name("illness-dark"), Material::Solid, 1.0);
        let styles = &ctx.global_style().text_styles;
        assert!(
            !styles.contains_key(&TextStyle::Name("header".into())),
            "nothing selects the header style; sizes come from semibold()/ui_font()"
        );
        assert!(styles.contains_key(&TextStyle::Heading));
    }

    #[test]
    fn install_disables_ui_subpixel_binning() {
        let ctx = egui::Context::default();
        install(&ctx, Theme::by_name("illness-dark"), Material::Solid, 1.25);
        let options = ctx.global_style().visuals.text_options;
        assert!(
            !options.subpixel_binning,
            "hinted UI text must not also be subpixel-binned"
        );
        assert!(options.font_hinting, "UI text keeps hinting");
        assert!(
            ctx.tessellation_options(|options| options.round_text_to_pixels),
            "our style must keep epaint's text-origin rounding enabled"
        );
    }

    #[test]
    fn single_line_format_pins_the_font_row_height() {
        let ctx = egui::Context::default();
        let mut probed = None;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let font = snapped_font(ui, 14.0);
                let format = single_line_format(ui, font.clone(), Color32::WHITE);
                let row_height = ui.ctx().fonts_mut(|fonts| fonts.row_height(&font));
                let cap_offset = cap_center_offset(ui, &font);
                probed = Some((format.line_height, row_height, cap_offset));
            });
        });
        output.textures_delta.clear();
        let (line_height, row_height, cap_offset) = probed.expect("ui ran");
        let line_height = line_height.expect("single-line format sets line_height");
        assert!(line_height > 0.0);
        assert!((line_height - row_height).abs() < 1e-3);
        assert!(
            cap_offset.is_finite(),
            "cap offset must be finite, got {cap_offset}"
        );
        assert!(
            cap_offset.abs() < row_height * 0.5,
            "cap offset {cap_offset} should be smaller than half a row ({row_height})"
        );
    }

    #[test]
    fn second_install_at_a_new_ppp_rebuilds_sizes() {
        let ctx = egui::Context::default();
        let theme = Theme::by_name("illness-dark");
        install(&ctx, theme, Material::Solid, 1.0);
        let one = ctx.global_style().text_styles[&TextStyle::Body].size;
        install(&ctx, theme, Material::Solid, 1.25);
        let two = ctx.global_style().text_styles[&TextStyle::Body].size;
        assert!((one - 14.0).abs() < 1e-3, "1.0 ppp body {one}");
        assert!((two - 14.4).abs() < 1e-3, "1.25 ppp body {two}");
    }

    #[test]
    fn fade_scales_only_alpha() {
        let color = Color32::from_rgb(0x7e, 0xe7, 0x87);
        let faded = fade(color, 0.5);
        let [r, g, b, a] = faded.to_srgba_unmultiplied();
        assert_eq!((r, g, b), (0x7e, 0xe7, 0x87));
        assert_eq!(a, 128);
        assert_eq!(fade(color, 0.0).a(), 0);
        assert_eq!(fade(color, 1.0).a(), 255);
        assert_eq!(fade(color, 2.0).a(), 255);
    }
}
