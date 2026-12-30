use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use egui::{
    Align, Align2, Area, Color32, ComboBox, Context, CornerRadius, FontId, Frame, Id, Key, Label,
    Layout, Margin, Modifiers, Order, Pos2, Rect, Response, RichText, ScrollArea, Sense, Slider,
    Stroke, StrokeKind, TextEdit, Ui, Vec2,
};
use illness_core::config::BackgroundMode;
use illness_core::keybindings::{binding_actions, parse_chord};
use illness_core::{Config, CursorKind, Material, Profile, Rgb, Theme};

use crate::chrome::{Action, TabInfo};
use crate::design::{self, Tokens};
use crate::fonts;
use crate::icons::{self, Icon};

pub const PALETTE_WIDTH: f32 = 680.0;
pub const SEARCH_WIDTH: f32 = 400.0;
pub const SEARCH_HEIGHT: f32 = 44.0;

/// How long a toast stays on screen.
const TOAST_SECS: f64 = 3.0;
/// 0.47 of opaque black, used only for modal backdrops.
const BACKDROP_ALPHA: u8 = 160;
/// Height of one command row. Roomier than a menu row so the palette breathes.
const PALETTE_ROW_HEIGHT: f32 = 40.0;
const PALETTE_SEARCH_HEIGHT: f32 = 46.0;
const PALETTE_VISIBLE_ROWS: usize = 8;
/// Everything except the scrollable list: margins, search field, gaps,
/// divider and footer. Kept as an explicit sum so the row math stays obvious:
/// top margin 12 + search 46 + gap 10 + gap 10 + divider 1 + gap 8 +
/// footer 20 + gap 4 + bottom margin 12 = 123. The painted outer rect is
/// exactly this tall plus the list, so the 12px insets are included.
const PALETTE_CHROME_HEIGHT: f32 =
    12.0 + PALETTE_SEARCH_HEIGHT + 10.0 + 10.0 + 1.0 + 8.0 + 20.0 + 4.0 + 12.0;
/// Entry animation for overlay surfaces. Short enough to feel instant.
const ENTRY_SECS: f32 = 0.16;
const HOVER_SECS: f32 = 0.12;
const TOGGLE_SECS: f32 = 0.14;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPaste {
    pub tab_id: u64,
    pub text: String,
    pub line_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum OverlayKind {
    #[default]
    None,
    Palette,
    Search,
    /// Ask before closing the window while more than one tab is open.
    ConfirmClose,
    /// Ask before closing the live terminal tab with this stable id.
    ConfirmCloseTab(u64),
    /// Ask before pasting multi-line or control-character text without
    /// bracketed paste.
    ConfirmPaste,
}

#[derive(Debug, Clone)]
pub struct OverlayState {
    pub kind: OverlayKind,
    pub query: String,
    pub selected: usize,
    pub search: String,
    pub case_sensitive: bool,
    pub regex: bool,
    /// Whether a keyboard-focusable control in the search bar owns focus.
    pub search_keyboard_focused: bool,
    /// Requests focus on the query field on the next search-overlay pass.
    pub search_focus_requested: bool,
    /// `(current, total)` placeholder for the search bar's match count.
    pub search_index: Option<(usize, usize)>,
    pub toast: Option<String>,
    /// Absolute egui time at which the current toast expires.
    pub toast_deadline: Option<f64>,
    /// Overlay kind observed on the previous frame; used to restart entry animations.
    pub anim_kind: OverlayKind,
    /// Absolute egui time at which the current overlay appeared.
    pub opened_at: f64,
    /// `(profile index, name at the start of the active name edit)`.
    pub profile_name_edit: Option<(usize, String)>,
    /// `(stable action id, in-progress text)` for the focused keybinding row.
    pub binding_edit: Option<(String, String)>,
    /// Bumped every time an overlay closes. Used as a scroll-id salt so the
    /// palette reopens at the top instead of restoring the old scroll offset.
    pub palette_generation: u64,
    /// Clipboard text awaiting user confirmation for [`OverlayKind::ConfirmPaste`].
    pub pending_paste: Option<PendingPaste>,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            kind: OverlayKind::None,
            query: String::new(),
            selected: 0,
            search: String::new(),
            case_sensitive: false,
            regex: false,
            search_keyboard_focused: false,
            search_focus_requested: false,
            search_index: None,
            toast: None,
            toast_deadline: None,
            anim_kind: OverlayKind::None,
            opened_at: 0.0,
            profile_name_edit: None,
            binding_edit: None,
            palette_generation: 0,
            pending_paste: None,
        }
    }
}

impl OverlayState {
    pub fn close(&mut self) {
        self.kind = OverlayKind::None;
        self.query.clear();
        self.selected = 0;
        self.search_keyboard_focused = false;
        self.search_focus_requested = false;
        self.pending_paste = None;
        self.palette_generation = self.palette_generation.wrapping_add(1);
    }

    /// Open the Windows Terminal-style paste confirmation card for `tab_id`.
    pub fn open_paste_confirmation(&mut self, tab_id: u64, text: String) {
        let line_count = text.lines().count().max(1);
        self.close();
        self.pending_paste = Some(PendingPaste {
            tab_id,
            text,
            line_count,
        });
        self.kind = OverlayKind::ConfirmPaste;
    }

    /// Open or refocus the search bar, including when it is already visible.
    pub fn open_search(&mut self) {
        self.kind = OverlayKind::Search;
        self.search_focus_requested = true;
        self.search_keyboard_focused = false;
    }

    /// Show `message` and restart its lifetime. Replacing a toast must clear the
    /// old deadline; otherwise the new message can expire on its first frame.
    pub fn set_toast(&mut self, message: impl Into<String>) {
        self.toast = Some(message.into());
        self.toast_deadline = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRequest {
    pub query: String,
    pub forward: bool,
    pub case_sensitive: bool,
    pub regex: bool,
}

/// What one Settings pass changed. `retry_material` asks the app to re-apply
/// the requested native material after the user re-selected it while the
/// session was showing its Solid fallback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettingsOutcome {
    pub changed: bool,
    pub retry_material: bool,
    pub return_to_terminal: bool,
}

/// Show whichever overlay is active. At most one overlay is drawn, so only it captures the keyboard.
///
/// `terminal_tabs` is the number of tabs that own a shell; the Settings tab is
/// not counted. It is passed on every frame so the confirmation card's message
/// and its guard still agree when a background shell exits.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ctx: &Context,
    state: &mut OverlayState,
    tokens: &Tokens,
    config: &mut Config,
    profiles: &[Profile],
    tabs: &[TabInfo],
    terminal_tabs: usize,
) -> Vec<Action> {
    show_toast(ctx, state, tokens);

    let now = ctx.input(|input| input.time);
    let just_opened = state.anim_kind != state.kind;
    if just_opened {
        state.anim_kind = state.kind;
        state.opened_at = now;
    }

    let mut actions = Vec::new();
    if matches!(state.kind, OverlayKind::None) {
        return actions;
    }

    // Escape cancels every overlay. The confirmation card also accepts Enter
    // as an explicit confirm; Escape is consumed first, so it wins when both
    // keys arrive in the same frame.
    let escape = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape));
    if matches!(
        state.kind,
        OverlayKind::ConfirmClose | OverlayKind::ConfirmCloseTab(_)
    ) {
        // Enter confirms only while the card itself owns the keyboard. A
        // stray Enter that reached the terminal must not close the window.
        let card_focused = ctx.memory(|memory| memory.has_focus(confirm_close_primary_id()));
        if card_focused {
            // `Response::clicked` includes keyboard and native accessibility
            // activation. Space was historically inert on this destructive
            // button, so consume it while retaining Enter and AccessKit clicks.
            ctx.input_mut(consume_space_activation);
        }
        let enter = card_focused && ctx.input_mut(consume_plain_enter);
        if card_focused {
            ctx.input_mut(consume_modified_enter_activation);
        }
        if let Some(confirm) = close_confirmation_choice(escape, enter, card_focused) {
            let kind = state.kind;
            // Tab confirmation is consumed by the app after its exact-id
            // guard validates this pending ownership.
            if matches!(kind, OverlayKind::ConfirmClose) {
                state.close();
            }
            return vec![close_confirmation_action_for(kind, confirm)];
        }
    } else if matches!(state.kind, OverlayKind::ConfirmPaste) {
        let card_focused = ctx.memory(|memory| memory.has_focus(confirm_paste_primary_id()));
        if card_focused {
            ctx.input_mut(consume_space_activation);
        }
        let enter = card_focused && ctx.input_mut(consume_plain_enter);
        if card_focused {
            ctx.input_mut(consume_modified_enter_activation);
        }
        if escape {
            state.close();
            return actions;
        }
        if enter {
            return vec![Action::ConfirmPaste];
        }
    } else if handle_escape(state, escape) {
        return actions;
    }

    actions = match state.kind {
        OverlayKind::None => Vec::new(),
        OverlayKind::Palette => show_palette(ctx, state, tokens, config, profiles, tabs),
        OverlayKind::Search => {
            let request_focus = just_opened || state.search_focus_requested;
            state.search_focus_requested = false;
            show_search(ctx, state, tokens, request_focus)
        }
        OverlayKind::ConfirmClose | OverlayKind::ConfirmCloseTab(_) => {
            show_confirm_close(ctx, state, tokens, terminal_tabs, just_opened)
        }
        OverlayKind::ConfirmPaste => show_confirm_paste(ctx, state, tokens, just_opened),
    };
    actions
}

/// Close the overlay when Escape was pressed. Returns `true` if the state changed.
pub fn handle_escape(state: &mut OverlayState, pressed: bool) -> bool {
    if pressed {
        state.close();
        true
    } else {
        false
    }
}

/// Case-insensitive subsequence score. Word starts and consecutive matches are rewarded.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let needle: Vec<char> = query
        .chars()
        .map(|character| character.to_ascii_lowercase())
        .collect();
    if needle.is_empty() {
        return Some(0);
    }

    let haystack: Vec<char> = candidate.chars().collect();
    let mut matched = 0;
    let mut score = 0;
    let mut last: Option<usize> = None;

    for (index, character) in haystack.iter().enumerate() {
        if matched == needle.len() {
            break;
        }
        if character.to_ascii_lowercase() != needle[matched] {
            continue;
        }

        score += 10;
        if index == 0 {
            score += 30;
        }
        if is_word_start(&haystack, index) {
            score += 20;
        }
        if let Some(previous) = last {
            if index == previous + 1 {
                score += 15;
            } else {
                score -= ((index - previous - 1).min(6) as i32) * 2;
            }
        }

        last = Some(index);
        matched += 1;
    }

    (matched == needle.len()).then_some(score)
}

fn is_word_start(characters: &[char], index: usize) -> bool {
    if index == 0 {
        return true;
    }
    let previous = characters[index - 1];
    matches!(
        previous,
        ' ' | '-' | '_' | '/' | '\\' | '.' | ':' | '(' | '['
    ) || (previous.is_lowercase() && characters[index].is_uppercase())
}

/// Move the palette selection, wrapping at both ends.
pub fn move_selection(selected: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let index = selected.min(len - 1) as isize + delta;
    index.rem_euclid(len as isize) as usize
}

pub fn clamp_font_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(8.0, 40.0)
    } else {
        18.0
    }
}

pub fn clamp_line_height(height: f32) -> f32 {
    if height.is_finite() {
        height.clamp(1.0, 2.0)
    } else {
        1.2
    }
}

pub fn clamp_padding(padding: f32) -> f32 {
    if padding.is_finite() {
        padding.clamp(0.0, 32.0)
    } else {
        8.0
    }
}

pub fn clamp_scrollback(lines: usize) -> usize {
    lines.clamp(1_000, 200_000)
}

/// Apply a theme name chosen in Settings. Returns whether the theme changed.
pub fn select_theme(config: &mut Config, chosen: &str) -> bool {
    let name = Theme::by_name(chosen).name;
    if config.theme == name {
        return false;
    }
    config.theme = name.to_string();
    true
}

/// Shorten a path for a one-line label while keeping both its start (drive or
/// root) and its tail (file name), so long shell paths do not overflow a row.
pub fn elide_path(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars {
        return path.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    if max_chars == 1 {
        return "…".to_string();
    }

    let keep = max_chars - 1;
    let head_len = keep.div_ceil(2);
    let tail_len = keep - head_len;
    let head: String = path.chars().take(head_len).collect();
    let tail: String = path
        .chars()
        .rev()
        .take(tail_len)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}…{tail}")
}

fn unique_profile_name(profiles: &[Profile]) -> String {
    let base = "New Profile";
    if !profiles
        .iter()
        .any(|profile| profile.name.eq_ignore_ascii_case(base))
    {
        return base.to_string();
    }
    for index in 2..=999 {
        let candidate = format!("{base} {index}");
        if !profiles
            .iter()
            .any(|profile| profile.name.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    format!("{base} {}", profiles.len() + 1)
}

pub fn search_request(state: &OverlayState, forward: bool) -> SearchRequest {
    SearchRequest {
        query: state.search.clone(),
        forward,
        case_sensitive: state.case_sensitive,
        regex: state.regex,
    }
}

/// Translate the search bar's Enter/Shift+Enter keys into a request.
pub fn search_on_enter(state: &OverlayState, enter: bool, shift: bool) -> Option<SearchRequest> {
    enter.then(|| search_request(state, !shift))
}

#[derive(Debug, Clone)]
enum Command {
    NewTab(Option<String>),
    Copy,
    Paste,
    Find,
    ResetTerminal,
    Settings,
    ToggleMaterial,
    SetTheme(String),
    ActivateTab(usize),
}

#[derive(Debug, Clone)]
struct PaletteItem {
    label: String,
    shortcut: Option<String>,
    detail: Option<String>,
    icon: Icon,
    command: Command,
}

fn shortcut_hint(
    bindings: &std::collections::BTreeMap<String, String>,
    action_id: &str,
) -> Option<String> {
    let chord = parse_chord(bindings.get(action_id)?.trim()).ok()?;
    let mut parts = Vec::with_capacity(4);
    if chord.ctrl {
        parts.push("Ctrl".to_string());
    }
    if chord.alt {
        parts.push("Alt".to_string());
    }
    if chord.shift {
        parts.push("Shift".to_string());
    }
    let key = match chord.key.as_str() {
        "escape" => "Esc".to_string(),
        "page-up" => "Page Up".to_string(),
        "page-down" => "Page Down".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "space" => "Space".to_string(),
        "plus" => "Plus".to_string(),
        key => key.to_ascii_uppercase(),
    };
    parts.push(key);
    Some(parts.join("+"))
}

fn palette_items(
    query: &str,
    profiles: &[Profile],
    tabs: &[TabInfo],
    bindings: &std::collections::BTreeMap<String, String>,
) -> Vec<PaletteItem> {
    let mut items = vec![
        PaletteItem {
            label: "New Tab".to_string(),
            shortcut: shortcut_hint(bindings, "new-tab"),
            detail: None,
            icon: Icon::Plus,
            command: Command::NewTab(None),
        },
        PaletteItem {
            label: "Copy".to_string(),
            shortcut: shortcut_hint(bindings, "copy"),
            detail: None,
            icon: Icon::Copy,
            command: Command::Copy,
        },
        PaletteItem {
            label: "Paste".to_string(),
            shortcut: shortcut_hint(bindings, "paste"),
            detail: None,
            icon: Icon::Paste,
            command: Command::Paste,
        },
        PaletteItem {
            label: "Find".to_string(),
            shortcut: shortcut_hint(bindings, "search"),
            detail: None,
            icon: Icon::Search,
            command: Command::Find,
        },
        PaletteItem {
            label: "Reset Terminal".to_string(),
            shortcut: None,
            detail: Some(
                "Clears leftover keyboard and mouse/focus reports; restart a running app"
                    .to_string(),
            ),
            icon: Icon::Restore,
            command: Command::ResetTerminal,
        },
        PaletteItem {
            label: "Settings".to_string(),
            shortcut: shortcut_hint(bindings, "settings"),
            detail: None,
            icon: Icon::Settings,
            command: Command::Settings,
        },
        PaletteItem {
            label: "Toggle Material".to_string(),
            shortcut: None,
            detail: None,
            icon: Icon::Palette,
            command: Command::ToggleMaterial,
        },
    ];

    for theme in Theme::all() {
        items.push(PaletteItem {
            label: format!("Theme: {}", theme.name),
            shortcut: None,
            detail: Some(theme.accent.hex()),
            icon: Icon::Palette,
            command: Command::SetTheme(theme.name.to_string()),
        });
    }

    for profile in profiles {
        items.push(PaletteItem {
            label: format!("New {} tab", profile.name),
            shortcut: None,
            detail: (!profile.program.is_empty()).then(|| profile.program.clone()),
            icon: Icon::Terminal,
            command: Command::NewTab(Some(profile.name.clone())),
        });
    }

    for (index, tab) in tabs.iter().enumerate() {
        if !tab.title.is_empty() {
            items.push(PaletteItem {
                label: format!("Switch: {}", tab.title),
                shortcut: None,
                detail: Some("Tab".to_string()),
                icon: Icon::Terminal,
                command: Command::ActivateTab(index),
            });
        }
    }

    if query.trim().is_empty() {
        return items;
    }

    let mut scored: Vec<(i32, PaletteItem)> = items
        .into_iter()
        .filter_map(|item| fuzzy_score(query, &item.label).map(|score| (score, item)))
        .collect();
    scored.sort_by_key(|left| std::cmp::Reverse(left.0));
    scored.into_iter().map(|(_, item)| item).collect()
}

fn execute_command(command: Command, config: &mut Config, actions: &mut Vec<Action>) {
    match command {
        Command::NewTab(profile) => actions.push(Action::NewTab(profile)),
        Command::Copy => actions.push(Action::Copy),
        Command::Paste => actions.push(Action::Paste),
        Command::Find => actions.push(Action::OpenSearch),
        Command::ResetTerminal => actions.push(Action::ResetTerminal),
        Command::Settings => actions.push(Action::OpenSettings),
        Command::ToggleMaterial => actions.push(Action::ToggleMaterial),
        Command::SetTheme(name) => {
            config.theme = name;
            actions.push(Action::ConfigChanged);
        }
        Command::ActivateTab(index) => actions.push(Action::ActivateTab(index)),
    }
}

/// Draws only the palette rows inside the scroll viewport.
///
/// The row pitch matches [`palette_metrics`] (row height plus the 3px gap), so
/// `show_rows` can virtualize the full list while keeping the reserved height
/// and row clip identical. Returns the clicked command, if any, plus the
/// resulting vertical scroll offset (used by tests).
fn palette_list(
    ui: &mut Ui,
    items: &[PaletteItem],
    tokens: &Tokens,
    state: &mut OverlayState,
    list_height: f32,
    moved: bool,
) -> (Option<Command>, f32, Option<Id>) {
    let row_gap = 3.0;
    let row_pitch = PALETTE_ROW_HEIGHT + row_gap;
    // `show_rows` reads the real spacing to compute the row pitch. The palette
    // chrome keeps implicit spacing at zero, so restore it for the footer.
    let previous_gap = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = row_gap;
    let output = ScrollArea::vertical()
        .id_salt(("illness_palette_scroll", state.palette_generation))
        .max_height(list_height)
        .auto_shrink([false, false])
        .show_rows(ui, PALETTE_ROW_HEIGHT, items.len(), |ui, range| {
            if moved {
                // `show_rows` scopes the viewport to the rendered range, so the
                // absolute row rect can be derived even when the selected row
                // lies outside that range. Centering matches the old
                // `Response::scroll_to_me` behavior.
                let top =
                    ui.max_rect().top() + (state.selected as f32 - range.start as f32) * row_pitch;
                let target = Rect::from_min_size(
                    Pos2::new(ui.max_rect().left(), top),
                    Vec2::new(ui.max_rect().width(), PALETTE_ROW_HEIGHT),
                );
                ui.scroll_to_rect(target, Some(Align::Center));
            }

            let mut chosen = None;
            let mut rendered_rows = Vec::new();
            for index in range {
                let item = &items[index];
                let response = menu_row(
                    ui,
                    tokens,
                    item,
                    Id::unique(("illness_palette_row", index)),
                    index == state.selected,
                );
                rendered_rows.push((index, response.id));
                if response.clicked() {
                    chosen = Some(item.command.clone());
                }
                if response.hovered() && ui.ctx().input(|input| input.pointer.delta() != Vec2::ZERO)
                {
                    state.selected = index;
                }
            }
            let mut active_option = None;
            for (index, id) in rendered_rows {
                let selected = index == state.selected;
                ui.ctx().accesskit_node_builder(id, |node| {
                    node.set_selected(selected);
                    node.set_position_in_set(index);
                });
                if selected {
                    active_option = Some(id);
                }
            }
            (chosen, active_option)
        });
    ui.spacing_mut().item_spacing.y = previous_gap;
    (
        output.inner.0,
        output.state.clamped_offset().y,
        output.inner.1,
    )
}

fn show_palette(
    ctx: &Context,
    state: &mut OverlayState,
    tokens: &Tokens,
    config: &mut Config,
    profiles: &[Profile],
    tabs: &[TabInfo],
) -> Vec<Action> {
    let screen = ctx.content_rect();
    let (entry, slide) = entry_progress(ctx, state);
    let width = PALETTE_WIDTH.min((screen.width() - 32.0).max(320.0));
    // Resolve the list before sizing so the surface height and the visible
    // rows agree. `items` is only rebuilt below if the TextEdit actually
    // changed the query, avoiding a second full palette build every frame.
    let mut items = palette_items(&state.query, profiles, tabs, &config.keybindings);
    let sizing_count = items.len();
    let settled_y = (screen.top() + screen.height() * 0.14).max(screen.top() + 12.0);
    let palette_pos = Pos2::new(screen.center().x - width * 0.5, settled_y - slide);
    let available_height = (screen.bottom() - settled_y - 8.0).max(160.0);
    let (list_height, palette_height) = palette_metrics(sizing_count, available_height);
    let palette_rect = Rect::from_min_size(palette_pos, Vec2::new(width, palette_height));

    let mut chosen = None;
    let mut bg_clicked = false;
    let mut query_id = None;
    let mut active_option_id = None;

    // Single unified modal area: fixes the backdrop z-order bug permanently
    Area::new(Id::unique("illness_palette_modal"))
        .order(Order::Foreground)
        .fixed_pos(Pos2::ZERO)
        .interactable(true)
        .fade_in(false)
        .show(ctx, |ui| {
            // 1. Draw modal dark backdrop
            let (bg_rect, bg_resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            let backdrop_alpha = (f32::from(BACKDROP_ALPHA) * entry).round() as u8;
            ui.painter()
                .rect_filled(bg_rect, 0.0, Color32::from_black_alpha(backdrop_alpha));

            // 2. Record backdrop clicks; containment is checked against the
            // exact painted rect after the content has been laid out.
            bg_clicked = bg_resp.clicked();

            // 3. Draw the palette surface on exactly `palette_rect`, then lay
            // content out inside its 12px inset. Painting manually keeps the
            // interactive/hit-test rect identical to the visible border.
            ui.scope_builder(egui::UiBuilder::new().max_rect(palette_rect), |ui| {
                ui.set_width(width);
                ui.set_opacity(entry);
                ui.painter().add(egui::Shape::Rect(
                    ui.style()
                        .visuals
                        .window_shadow
                        .as_shape(palette_rect, tokens.radius_md),
                ));
                ui.painter()
                    .rect_filled(palette_rect, tokens.radius_md, tokens.bg_elev);
                ui.painter().rect_stroke(
                    palette_rect,
                    tokens.radius_md,
                    Stroke::new(1.0, tokens.card_border),
                    StrokeKind::Inside,
                );
                let dialog = ui.interact(
                    palette_rect,
                    Id::unique("illness_palette_accessibility"),
                    Sense::hover(),
                );
                dialog.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Dialog, true, "Command Palette")
                });
                ctx.accesskit_node_builder(dialog.id, |node| {
                    node.set_description("Search commands, profiles, and tabs");
                });
                let mut content = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(palette_rect.shrink(12.0))
                        .layout(Layout::top_down(Align::Min))
                        .accessibility_parent(dialog.id),
                );
                {
                    let ui = &mut content;
                    ui.set_width(width - 24.0);
                    // Only the explicit add_space calls below contribute
                    // vertical gaps; implicit item spacing would overflow the
                    // fixed PALETTE_CHROME_HEIGHT math.
                    ui.spacing_mut().item_spacing.y = 0.0;

                    // --- Search Bar Header ---
                    let (search_bar_rect, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), PALETTE_SEARCH_HEIGHT),
                        Sense::hover(),
                    );
                    ui.painter()
                        .rect_filled(search_bar_rect, tokens.radius_md, tokens.control_bg);
                    ui.painter().rect_stroke(
                        search_bar_rect,
                        tokens.radius_md,
                        Stroke::new(1.0, tokens.control_border),
                        StrokeKind::Inside,
                    );

                    // Vertically centered search icon
                    let icon_center =
                        Pos2::new(search_bar_rect.left() + 23.0, search_bar_rect.center().y);
                    icons::paint_icon(
                        ui.painter(),
                        Rect::from_center_size(icon_center, Vec2::splat(16.0)),
                        Icon::Search,
                        tokens.text_dim,
                    );

                    // Vertically centered text input
                    let input_rect = Rect::from_min_max(
                        Pos2::new(search_bar_rect.left() + 46.0, search_bar_rect.top() + 8.0),
                        Pos2::new(
                            search_bar_rect.right() - 12.0,
                            search_bar_rect.bottom() - 8.0,
                        ),
                    );
                    let mut edit_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(input_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    let output = TextEdit::singleline(&mut state.query)
                        .hint_text("Search commands, profiles, tabs…")
                        .desired_width(input_rect.width())
                        .font(design::snapped_font(ui, 14.5))
                        .text_color(tokens.text)
                        .margin(Margin::ZERO)
                        .align(Align2::LEFT_CENTER)
                        .frame(Frame::NONE)
                        .return_key(None)
                        .show(&mut edit_ui);
                    let query_response = output
                        .response
                        .response
                        .clone()
                        .accessible_name("Search commands, profiles, and tabs");
                    query_id = Some(query_response.id);
                    output.response.request_focus();

                    // The TextEdit may have changed the query this frame.
                    // Rebuild rows only when it did, so Enter/arrows match
                    // what the user just typed rather than the pre-edit
                    // list used for the outer height above.
                    if output.response.changed() {
                        items = palette_items(&state.query, profiles, tabs, &config.keybindings);
                        if items.len() != sizing_count {
                            ctx.request_repaint();
                        }
                    }

                    ui.add_space(10.0);

                    // --- Command List ---
                    if state.selected >= items.len() {
                        state.selected = items.len().saturating_sub(1);
                    }

                    let mut moved = false;
                    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown)) {
                        state.selected = move_selection(state.selected, 1, items.len());
                        moved = true;
                    }
                    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp)) {
                        state.selected = move_selection(state.selected, -1, items.len());
                        moved = true;
                    }
                    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                        chosen = items.get(state.selected).map(|item| item.command.clone());
                    }

                    if items.is_empty() {
                        ui.add_space(16.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("No matching commands")
                                    .size(design::snap_ui_size(13.0, ui.ctx().pixels_per_point()))
                                    .color(tokens.text_dim),
                            );
                        });
                        ui.add_space(16.0);
                    } else {
                        let (command, _, active_option) =
                            palette_list(ui, &items, tokens, state, list_height, moved);
                        active_option_id = active_option;
                        if command.is_some() {
                            chosen = command;
                        }
                    }

                    // --- Footer Divider & Key Hints ---
                    ui.add_space(10.0);
                    let (sep, _) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                    ui.painter().rect_filled(sep, 0.0, tokens.border);
                    ui.add_space(8.0);

                    ui.horizontal_centered(|ui| {
                        ui.add_space(6.0);
                        palette_footer_hint(ui, tokens, "↑↓", "Navigate");
                        ui.add_space(18.0);
                        palette_footer_hint(ui, tokens, "↵", "Select");
                        ui.add_space(18.0);
                        palette_footer_hint(ui, tokens, "Esc", "Dismiss");
                    });
                    ui.add_space(4.0);
                }
            });
        });

    if let Some(query_id) = query_id {
        ctx.accesskit_node_builder(query_id, |node| {
            if let Some(active_option_id) = active_option_id {
                node.set_active_descendant(active_option_id.accesskit_id());
            } else {
                node.clear_active_descendant();
            }
        });
    }

    if bg_clicked
        && ctx
            .input(|input| input.pointer.interact_pos())
            .is_none_or(|position| !palette_rect.contains(position))
    {
        state.close();
        return Vec::new();
    }

    if let Some(command) = chosen {
        let mut actions = Vec::new();
        execute_command(command, config, &mut actions);
        state.close();
        actions
    } else {
        Vec::new()
    }
}

/// Height of the scrollable list and of the whole palette surface.
/// Rows are capped at [`PALETTE_VISIBLE_ROWS`] and by the viewport so the
/// footer always stays on screen in short windows.
fn palette_metrics(rows: usize, available_height: f32) -> (f32, f32) {
    let rows = rows.min(PALETTE_VISIBLE_ROWS);
    let desired_list = if rows == 0 {
        52.0
    } else {
        rows as f32 * PALETTE_ROW_HEIGHT + rows.saturating_sub(1) as f32 * 3.0
    };
    let max_list = (available_height - PALETTE_CHROME_HEIGHT).max(PALETTE_ROW_HEIGHT);
    let list = desired_list.min(max_list);
    (list, (PALETTE_CHROME_HEIGHT + list).min(available_height))
}

/// Entry animation for overlay surfaces. Returns `(opacity, slide_offset)` where
/// the offset is 8 px at first paint and settles at zero.
fn entry_progress(ctx: &Context, state: &OverlayState) -> (f32, f32) {
    let now = ctx.input(|input| input.time);
    let elapsed = (now - state.opened_at).max(0.0) as f32;
    let linear = (elapsed / ENTRY_SECS).clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - linear).powi(3);
    if linear < 1.0 {
        ctx.request_repaint();
    }
    (eased, (1.0 - eased) * 8.0)
}

/// Lay out one line of UI text with the font's row height pinned.
fn single_line_galley(
    ui: &Ui,
    painter: &egui::Painter,
    text: impl Into<String>,
    font: &FontId,
    color: Color32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        text.into(),
        design::single_line_format(ui, font.clone(), color),
    );
    job.break_on_newline = false;
    painter.fonts_mut(|fonts| fonts.layout_job(job))
}

/// Paint one line of UI text left-aligned at `left`, centred on `center_y` at
/// cap height rather than at the middle of the line box.
fn paint_single_line(
    ui: &Ui,
    painter: &egui::Painter,
    left: f32,
    center_y: f32,
    text: impl Into<String>,
    font: FontId,
    color: Color32,
) {
    let galley = single_line_galley(ui, painter, text, &font, color);
    let y = center_y + design::cap_center_offset(ui, &font) - galley.size().y * 0.5;
    painter.galley(Pos2::new(left, y), galley, color);
}

fn palette_footer_hint(ui: &mut Ui, tokens: &Tokens, key: &str, label: &str) {
    let font = design::snapped_font(ui, 10.5);
    let label_font = design::snapped_font(ui, 11.0);
    let key_galley = single_line_galley(ui, ui.painter(), key.to_owned(), &font, tokens.text_dim);
    let label_galley = single_line_galley(
        ui,
        ui.painter(),
        label.to_owned(),
        &label_font,
        tokens.text_dim,
    );
    let badge_size = key_galley.size() + Vec2::new(8.0, 2.0);
    let total = Vec2::new(
        badge_size.x + 6.0 + label_galley.size().x,
        badge_size.y.max(label_galley.size().y).max(20.0),
    );
    let (rect, _) = ui.allocate_exact_size(total, Sense::hover());
    let badge_rect = Rect::from_center_size(
        Pos2::new(rect.left() + badge_size.x * 0.5, rect.center().y),
        badge_size,
    );

    ui.painter().rect_stroke(
        badge_rect,
        tokens.radius_xs,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        Pos2::new(
            badge_rect.center().x - key_galley.size().x * 0.5,
            badge_rect.center().y + design::cap_center_offset(ui, &font)
                - key_galley.size().y * 0.5,
        ),
        key_galley,
        tokens.text_dim,
    );
    ui.painter().galley(
        Pos2::new(
            badge_rect.right() + 6.0,
            rect.center().y + design::cap_center_offset(ui, &label_font)
                - label_galley.size().y * 0.5,
        ),
        label_galley,
        tokens.text_dim,
    );
}

fn menu_row(
    ui: &mut Ui,
    tokens: &Tokens,
    item: &PaletteItem,
    row_id: Id,
    selected: bool,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), PALETTE_ROW_HEIGHT),
        Sense::click(),
    );

    let painter = ui.painter().with_clip_rect(rect);
    let selected_t = ui
        .ctx()
        .animate_bool_with_time(row_id.with("selected"), selected, 0.10);
    let hovered_t = ui.ctx().animate_bool_with_time(
        row_id.with("hovered"),
        response.hovered() && !selected,
        HOVER_SECS,
    );

    if selected_t > 0.0 {
        painter.rect_filled(
            rect,
            tokens.radius_sm,
            design::fade(tokens.hover, selected_t),
        );
    } else if hovered_t > 0.0 {
        painter.rect_filled(
            rect,
            tokens.radius_sm,
            design::fade(tokens.bg_sunken, hovered_t),
        );
    }

    let content = ui.painter().with_clip_rect(rect.shrink(1.0));

    // Centered icon
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 22.0, rect.center().y),
        Vec2::splat(16.0),
    );
    icons::paint_icon(
        &content,
        icon_rect,
        item.icon,
        design::mix(tokens.text_dim, tokens.text, selected_t),
    );

    let label_font = design::snapped_font(ui, tokens.font_body);
    let detail_font = design::snapped_font(ui, 10.5);
    let shortcut = item.shortcut.as_deref();
    let detail = item.detail.as_deref();
    let trailing_text = shortcut.or(detail);
    let trailing_galley = trailing_text.map(|text| {
        single_line_galley(ui, &content, text.to_owned(), &detail_font, tokens.text_dim)
    });
    let trailing_is_shortcut = shortcut.is_some();
    let trailing_padding = if trailing_is_shortcut { 8.0 } else { 0.0 };
    let max_trailing_width = (rect.width() - 72.0).max(0.0) * 0.48;
    let trailing_width = trailing_galley.as_ref().map_or(0.0, |galley| {
        galley.size().x.min(max_trailing_width) + trailing_padding
    });
    let trailing_left = rect.right() - 12.0 - trailing_width;
    let label_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 46.0, rect.top()),
        Pos2::new(
            (trailing_left - 10.0).max(rect.left() + 46.0),
            rect.bottom(),
        ),
    );
    let label_galley = fitted_single_line_galley(
        ui,
        &content,
        &item.label,
        &label_font,
        label_rect.width(),
        tokens.text,
    );
    let label_pos = Pos2::new(
        label_rect.left(),
        rect.center().y + design::cap_center_offset(ui, &label_font) - label_galley.size().y * 0.5,
    );
    content.galley(label_pos, label_galley, tokens.text);

    if let (Some(text), Some(galley)) = (trailing_text, trailing_galley) {
        let fitted = if galley.size().x <= max_trailing_width {
            galley
        } else {
            fitted_single_line_galley(
                ui,
                &content,
                text,
                &detail_font,
                max_trailing_width,
                tokens.text_dim,
            )
        };
        let fitted_size = fitted.size();
        if trailing_is_shortcut {
            let badge = Rect::from_min_size(
                Pos2::new(trailing_left, rect.center().y - fitted_size.y * 0.5 - 2.0),
                fitted_size + Vec2::new(trailing_padding, 4.0),
            );
            content.rect_stroke(
                badge,
                tokens.radius_xs,
                Stroke::new(1.0, tokens.border),
                StrokeKind::Inside,
            );
            content.galley(
                Pos2::new(
                    badge.center().x - fitted_size.x * 0.5,
                    badge.center().y + design::cap_center_offset(ui, &detail_font)
                        - fitted_size.y * 0.5,
                ),
                fitted,
                tokens.text_dim,
            );
        } else {
            content.galley(
                Pos2::new(
                    trailing_left,
                    rect.center().y + design::cap_center_offset(ui, &detail_font)
                        - fitted_size.y * 0.5,
                ),
                fitted,
                tokens.text_dim,
            );
        }
    }

    let accessible_label = item.label.clone();
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::ListBoxOption,
            ui.is_enabled(),
            accessible_label.clone(),
        )
    });
    ui.ctx().accesskit_node_builder(response.id, |node| {
        if let Some(description) = shortcut.or(detail) {
            node.set_description(description.to_owned());
        }
    });
    response
}

fn fitted_single_line_galley(
    ui: &Ui,
    painter: &egui::Painter,
    text: &str,
    font: &FontId,
    max_width: f32,
    color: Color32,
) -> std::sync::Arc<egui::Galley> {
    let full = single_line_galley(ui, painter, text.to_owned(), font, color);
    if full.size().x <= max_width || text.is_empty() {
        return full;
    }

    let characters: Vec<char> = text.chars().collect();
    let mut low = 0;
    let mut high = characters.len();
    while low < high {
        let middle = (low + high).div_ceil(2);
        let candidate = characters[..middle].iter().collect::<String>() + "…";
        let galley = single_line_galley(ui, painter, candidate, font, color);
        if galley.size().x <= max_width {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let candidate = characters[..low].iter().collect::<String>() + "…";
    single_line_galley(ui, painter, candidate, font, color)
}

fn show_search(
    ctx: &Context,
    state: &mut OverlayState,
    tokens: &Tokens,
    request_focus: bool,
) -> Vec<Action> {
    let screen = ctx.content_rect();
    let (entry, slide) = entry_progress(ctx, state);
    let width = SEARCH_WIDTH.min((screen.width() - 24.0).max(280.0));
    let height = SEARCH_HEIGHT;
    let position = Pos2::new(
        screen.right() - width - 12.0,
        screen.top() + tokens.titlebar_h + 10.0 - slide,
    );
    let mut actions = Vec::new();

    let mut search_focused = false;
    let mut search_surface_focused = false;
    let area_rect = Rect::from_min_size(position, Vec2::new(width, height)).expand(6.0);
    Area::new(Id::unique("illness_search"))
        .order(Order::Foreground)
        .fixed_pos(area_rect.min)
        .sense(Sense::click())
        .fade_in(false)
        .show(ctx, |ui| {
            ui.set_opacity(entry);
            let bar_rect = Rect::from_min_size(position, Vec2::new(width, height));

            // Layered drop shadows for elevation over active terminal text
            let shadow_outer = bar_rect.translate(Vec2::new(0.0, 3.0)).expand(3.0);
            let shadow_alpha = (28.0 * entry).round() as u8;
            ui.painter().rect_filled(
                shadow_outer,
                tokens.radius_lg,
                Color32::from_black_alpha(shadow_alpha),
            );
            let shadow_inner = bar_rect.translate(Vec2::new(0.0, 1.5)).expand(1.0);
            let inner_alpha = (45.0 * entry).round() as u8;
            ui.painter().rect_filled(
                shadow_inner,
                tokens.radius_md + 1.0,
                Color32::from_black_alpha(inner_alpha),
            );

            // Floating card surface
            ui.painter()
                .rect_filled(bar_rect, tokens.radius_md, tokens.bg_elev);
            ui.painter().rect_stroke(
                bar_rect,
                tokens.radius_md,
                Stroke::new(1.0, tokens.border),
                StrokeKind::Inside,
            );

            let content_rect = bar_rect.shrink2(Vec2::new(8.0, 6.0));
            let mut content_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(content_rect)
                    .layout(Layout::left_to_right(Align::Center)),
            );

            let ui = &mut content_ui;
            let gap = 4.0;
            ui.spacing_mut().item_spacing.x = gap;

            // Match count badge layout calculation
            let show_count = !state.search.is_empty();
            let count_text = if show_count {
                match state.search_index {
                    Some((cur, tot)) => format!("{cur}/{tot}"),
                    None => "0/0".to_string(),
                }
            } else {
                String::new()
            };
            let count_font = design::snapped_font(ui, 11.5);
            let count_galley = if show_count {
                Some(ui.painter().layout_no_wrap(
                    count_text.clone(),
                    count_font.clone(),
                    tokens.text,
                ))
            } else {
                None
            };
            let count_badge_w = count_galley.as_ref().map_or(0.0, |g| g.size().x + 14.0);

            // Dynamically calculate width needed for right controls to expand the search field.
            let mut right_w = 30.0 + gap + 36.0; // "Aa" and ".*" buttons
            if show_count {
                right_w += gap + count_badge_w;
            }
            right_w += gap + 1.0 + gap; // divider 1
            right_w += 28.0 + gap + 28.0; // prev + next chevrons
            right_w += gap + 1.0 + gap; // divider 2
            right_w += 28.0; // close button

            let input_w = (ui.available_width() - right_w - gap).max(120.0);

            // 1. Inset Search Input Field (32px height provides full vertical clearance)
            let (input_box_rect, _) =
                ui.allocate_exact_size(Vec2::new(input_w, 32.0), Sense::hover());
            ui.painter()
                .rect_filled(input_box_rect, tokens.radius_sm, tokens.control_bg);

            let clear_width = if !state.search.is_empty() { 26.0 } else { 8.0 };
            // Give TextEdit the full vertical bounds so its line height is never clipped
            let text_edit_rect = Rect::from_min_max(
                Pos2::new(input_box_rect.left() + 30.0, input_box_rect.top()),
                Pos2::new(
                    input_box_rect.right() - clear_width,
                    input_box_rect.bottom(),
                ),
            );

            let mut edit_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(text_edit_rect)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            let output = TextEdit::singleline(&mut state.search)
                .hint_text("Find in terminal…")
                .desired_width(text_edit_rect.width())
                .font(design::snapped_font(ui, 13.0))
                .text_color(tokens.text)
                .margin(Margin::ZERO)
                .align(Align2::LEFT_CENTER)
                .frame(Frame::NONE)
                .return_key(None)
                .show(&mut edit_ui);
            // Focus the field when search opens. Reasserting focus every frame
            // makes the search bar impossible to leave after clicking the grid.
            if request_focus {
                output.response.request_focus();
                search_surface_focused = true;
            }

            search_focused = output.response.has_focus();
            search_surface_focused |= search_focused;

            if output.response.changed() {
                if state.search.is_empty() {
                    state.search_index = None;
                }
                actions.push(Action::Search(search_request(state, true)));
            }

            // Search-only shortcuts belong to the field. Once the user clicks
            // the terminal, these same keys must be available to the shell.
            if search_focused {
                let alt_c = ui
                    .ctx()
                    .input_mut(|input| input.consume_key(Modifiers::ALT, Key::C));
                if alt_c {
                    state.case_sensitive = !state.case_sensitive;
                    if !state.search.is_empty() {
                        actions.push(Action::Search(search_request(state, true)));
                    }
                }

                let alt_r = ui
                    .ctx()
                    .input_mut(|input| input.consume_key(Modifiers::ALT, Key::R));
                if alt_r {
                    state.regex = !state.regex;
                    if !state.search.is_empty() {
                        actions.push(Action::Search(search_request(state, true)));
                    }
                }
            }

            // Animate focus accent on input border & search icon
            let is_focused = output.response.has_focus();
            let focus_t = ui.ctx().animate_bool_with_time(
                Id::unique("illness_search_focus"),
                is_focused,
                0.12,
            );
            let icon_color = design::mix(tokens.text_dim, tokens.accent, focus_t);
            let search_icon_center =
                Pos2::new(input_box_rect.left() + 15.0, input_box_rect.center().y);
            icons::paint_icon(
                ui.painter(),
                Rect::from_center_size(search_icon_center, Vec2::splat(13.5)),
                Icon::Search,
                icon_color,
            );

            let stroke_color = design::mix(tokens.border, tokens.accent, focus_t);
            ui.painter().rect_stroke(
                input_box_rect,
                tokens.radius_sm,
                Stroke::new(1.0, stroke_color),
                StrokeKind::Inside,
            );

            // Inline clear button
            if !state.search.is_empty() {
                let clear_rect = Rect::from_center_size(
                    Pos2::new(input_box_rect.right() - 14.0, input_box_rect.center().y),
                    Vec2::splat(18.0),
                );
                let clear_resp = ui.interact(
                    clear_rect,
                    Id::unique("illness_search_clear"),
                    Sense::click(),
                );
                let clear_hover = ui.ctx().animate_bool_with_time(
                    clear_resp.id,
                    clear_resp.hovered(),
                    HOVER_SECS,
                );
                if clear_hover > 0.0 {
                    ui.painter().rect_filled(
                        clear_rect,
                        tokens.radius_sm - 2.0,
                        design::fade(tokens.hover, clear_hover),
                    );
                }
                icons::paint_icon(
                    ui.painter(),
                    Rect::from_center_size(clear_rect.center(), Vec2::splat(10.0)),
                    Icon::Close,
                    design::mix(tokens.text_dim, tokens.text, clear_hover),
                );
                let clear_resp = clear_resp.on_hover_text("Clear");
                search_surface_focused |= clear_resp.has_focus();
                clear_resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), "Clear search")
                });
                paint_focus_ring(ui, tokens, clear_rect, tokens.radius_sm - 2.0, &clear_resp);
                if clear_resp.clicked() {
                    state.search.clear();
                    state.search_index = None;
                    actions.push(Action::Search(search_request(state, true)));
                }
            }

            // 2. Case Sensitivity Toggle ("Aa")
            let case_resp = search_toggle_button(
                ui,
                tokens,
                Id::unique("illness_search_case"),
                "Aa",
                state.case_sensitive,
                "Match Case (Alt+C)",
                Vec2::new(30.0, 30.0),
            );
            search_surface_focused |= case_resp.has_focus();
            if case_resp.clicked() {
                state.case_sensitive = !state.case_sensitive;
                if !state.search.is_empty() {
                    actions.push(Action::Search(search_request(state, true)));
                }
            }

            // 3. Regular Expression Toggle (".*")
            let regex_resp = search_toggle_button(
                ui,
                tokens,
                Id::unique("illness_search_regex"),
                ".*",
                state.regex,
                "Regular Expression (Alt+R)",
                Vec2::new(36.0, 30.0),
            );
            search_surface_focused |= regex_resp.has_focus();
            if regex_resp.clicked() {
                state.regex = !state.regex;
                if !state.search.is_empty() {
                    actions.push(Action::Search(search_request(state, true)));
                }
            }

            // 4. Match Count Badge
            if show_count {
                let (total_is_zero, text_color, badge_bg, badge_stroke) = match state.search_index {
                    Some((_, 0)) => (
                        true,
                        tokens.danger,
                        design::fade(tokens.danger, 0.12),
                        design::fade(tokens.danger, 0.35),
                    ),
                    Some(_) => (false, tokens.text, tokens.control_bg, tokens.control_border),
                    None => (
                        true,
                        tokens.text_dim,
                        tokens.control_bg,
                        tokens.control_border,
                    ),
                };

                let (badge_rect, badge_resp) =
                    ui.allocate_exact_size(Vec2::new(count_badge_w, 24.0), Sense::hover());
                ui.painter()
                    .rect_filled(badge_rect, tokens.radius_sm - 2.0, badge_bg);
                ui.painter().rect_stroke(
                    badge_rect,
                    tokens.radius_sm - 2.0,
                    Stroke::new(1.0, badge_stroke),
                    StrokeKind::Inside,
                );
                if let Some(galley) = count_galley {
                    ui.painter().galley(
                        badge_rect.center() - galley.size() * 0.5,
                        galley,
                        text_color,
                    );
                }
                let tooltip = if total_is_zero {
                    "No matching results"
                } else {
                    "Match position and total"
                };
                badge_resp.on_hover_text(tooltip);
            }

            // 5. Divider 1
            search_divider(ui, tokens);

            // 6. Previous Match Button
            let previous = search_icon_button(
                ui,
                tokens,
                Icon::ArrowUp,
                Vec2::splat(28.0),
                "Previous Match (Shift+Enter)",
                false,
            );
            search_surface_focused |= previous.has_focus();
            if previous.clicked() {
                actions.push(Action::Search(search_request(state, false)));
            }

            // 7. Next Match Button
            let next = search_icon_button(
                ui,
                tokens,
                Icon::ArrowDown,
                Vec2::splat(28.0),
                "Next Match (Enter)",
                false,
            );
            search_surface_focused |= next.has_focus();
            if next.clicked() {
                actions.push(Action::Search(search_request(state, true)));
            }

            // 8. Divider 2
            search_divider(ui, tokens);

            // 9. Close Button
            let close = search_icon_button(
                ui,
                tokens,
                Icon::Close,
                Vec2::splat(28.0),
                "Close (Esc)",
                true,
            );
            search_surface_focused |= close.has_focus();
            if close.clicked() {
                state.close();
            }
        });

    state.search_keyboard_focused =
        matches!(state.kind, OverlayKind::Search) && search_surface_focused;

    if search_focused {
        let shifted = ctx.input_mut(|input| input.consume_key(Modifiers::SHIFT, Key::Enter));
        let plain =
            !shifted && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
        if let Some(request) = search_on_enter(state, shifted || plain, shifted) {
            actions.push(Action::Search(request));
        }
    }

    actions
}

fn search_toggle_button(
    ui: &mut Ui,
    tokens: &Tokens,
    id: Id,
    label: &str,
    active: bool,
    tooltip: &str,
    size: Vec2,
) -> Response {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(rect, id, Sense::click());
    let active_t = ui
        .ctx()
        .animate_bool_with_time(id.with("active"), active, 0.10);
    let hover_t = ui.ctx().animate_bool_with_time(
        id.with("hover"),
        response.hovered() && !active,
        HOVER_SECS,
    );

    let bg = if active_t > 0.0 {
        design::fade(tokens.accent, 0.18 * active_t)
    } else if hover_t > 0.0 {
        design::fade(tokens.hover, hover_t)
    } else {
        tokens.control_bg
    };

    let stroke_color = if active_t > 0.0 {
        design::mix(tokens.control_border, tokens.accent, active_t)
    } else {
        tokens.control_border
    };

    ui.painter().rect_filled(rect, tokens.radius_sm, bg);
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, stroke_color),
        StrokeKind::Inside,
    );

    let text_color = if active_t > 0.0 {
        design::mix(tokens.text, tokens.accent, active_t)
    } else if hover_t > 0.0 {
        tokens.text
    } else {
        tokens.text_dim
    };

    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        design::snapped_font(ui, 12.5),
        text_color,
    );

    paint_focus_ring(ui, tokens, rect, tokens.radius_sm, &response);
    let accessible_label = tooltip.split_once(" (").map_or(tooltip, |(label, _)| label);
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::CheckBox,
            ui.is_enabled(),
            active,
            accessible_label,
        )
    });
    response.on_hover_text(tooltip)
}

fn search_icon_button(
    ui: &mut Ui,
    tokens: &Tokens,
    icon: Icon,
    size: Vec2,
    tooltip: &str,
    danger_on_hover: bool,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered(), HOVER_SECS);
    if hover > 0.0 {
        let fill = if danger_on_hover {
            design::fade(tokens.danger, 0.18 * hover)
        } else {
            design::fade(tokens.hover, hover)
        };
        ui.painter().rect_filled(rect, tokens.radius_sm, fill);
        if danger_on_hover {
            ui.painter().rect_stroke(
                rect,
                tokens.radius_sm,
                Stroke::new(1.0, design::fade(tokens.danger, 0.35 * hover)),
                StrokeKind::Inside,
            );
        }
    }

    let color = if hover > 0.0 && danger_on_hover {
        design::mix(tokens.text_dim, tokens.danger, hover)
    } else {
        design::mix(tokens.text_dim, tokens.text, hover)
    };

    icons::paint_icon(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(12.0)),
        icon,
        color,
    );

    paint_focus_ring(ui, tokens, rect, tokens.radius_sm, &response);
    let accessible_label = tooltip.split_once(" (").map_or(tooltip, |(label, _)| label);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), accessible_label)
    });
    response.on_hover_text(tooltip)
}

fn search_divider(ui: &mut Ui, tokens: &Tokens) {
    let divider_color = design::mix(tokens.border, tokens.text_dim, 0.30);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, divider_color);
}

pub fn show_settings_panel(
    ui: &mut Ui,
    tokens: &Tokens,
    theme: &Theme,
    config: &mut Config,
    state: &mut OverlayState,
    backdrop_present: bool,
    material_fallback: bool,
) -> SettingsOutcome {
    let mut changed = false;
    let mut retry_material = false;
    let mut return_to_terminal = false;
    let settings_hint = shortcut_hint(&config.keybindings, "settings");

    Frame::new()
        .fill(tokens.bg)
        .inner_margin(Margin::symmetric(28, 20))
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());

            let content_width = ui.available_width().min(780.0);
            let pad = ((ui.available_width() - content_width) * 0.5).max(0.0);

            ui.horizontal_top(|ui| {
                if pad > 0.0 {
                    ui.add_space(pad);
                }
                ui.allocate_ui_with_layout(
                    Vec2::new(content_width, ui.available_height()),
                    Layout::top_down(Align::Min),
                    |ui| {
                        // Keep a visible route back to the terminal beside the
                        // page title; the configured Settings shortcut works while editing.
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 34.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.label(
                                    RichText::new("Settings")
                                        .font(semibold_font(ui, 24.0))
                                        .color(tokens.text),
                                );
                                let response = ui
                                    .with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        settings_back_button(ui, tokens, settings_hint.as_deref())
                                    })
                                    .inner;
                                if response.clicked() {
                                    return_to_terminal = true;
                                }
                            },
                        );
                        ui.add_space(2.0);
                        muted_label(
                            ui,
                            tokens,
                            "Changes apply instantly and save shortly after you stop editing.",
                        );
                        ui.add_space(14.0);

                        // Scroll Area with breathing room for the scrollbar
                        ScrollArea::vertical()
                            .id_salt("illness_settings_scroll")
                            .max_height(ui.available_height())
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.add_space(2.0);

                                changed |= appearance_section(
                                    ui,
                                    tokens,
                                    config,
                                    state,
                                    backdrop_present,
                                    material_fallback,
                                    &mut retry_material,
                                );
                                changed |= terminal_section(ui, tokens, config);
                                changed |= keybindings_section(ui, tokens, config, state);
                                changed |= profiles_section(ui, tokens, config, state);
                                about_section(ui, tokens, theme, state);
                                ui.add_space(48.0);
                            });
                    },
                );
            });
        });

    SettingsOutcome {
        changed,
        retry_material,
        return_to_terminal,
    }
}

fn settings_back_button(ui: &mut Ui, tokens: &Tokens, settings_hint: Option<&str>) -> Response {
    let size = Vec2::new(154.0, 28.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(
        rect,
        Id::unique("illness_settings_back_to_terminal"),
        Sense::click(),
    );
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered(), HOVER_SECS);
    ui.painter().rect_filled(
        rect,
        tokens.radius_sm,
        design::mix(tokens.bg_elev, tokens.hover, hover),
    );
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    paint_focus_ring(ui, tokens, rect, tokens.radius_sm, &response);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        "Back to terminal",
        design::snapped_font(ui, 12.0),
        tokens.text,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), "Back to terminal")
    });
    response.on_hover_text(settings_back_tooltip(settings_hint))
}

fn settings_back_tooltip(settings_hint: Option<&str>) -> String {
    match settings_hint {
        Some(hint) => format!("Return to terminal ({hint})"),
        None => "Return to terminal".to_string(),
    }
}

fn appearance_section(
    ui: &mut Ui,
    tokens: &Tokens,
    config: &mut Config,
    state: &mut OverlayState,
    backdrop_present: bool,
    material_fallback: bool,
    retry_material: &mut bool,
) -> bool {
    let mut changed = false;
    section_title(ui, tokens, "Appearance");

    changed |= setting_card(
        ui,
        tokens,
        "Theme",
        Some("Application color palette across windows and tabs"),
        |ui| {
            let mut chosen = config.theme.clone();
            let current = Theme::by_name(&config.theme);

            combo_style(tokens).apply(ui.style_mut());
            let theme_response = ComboBox::from_id_salt("illness_settings_theme")
                .width(190.0)
                .height(300.0)
                .selected_text(current.name)
                .popup_style(popup_style(tokens))
                .show_ui(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for theme in Theme::all() {
                        let is_active = chosen.eq_ignore_ascii_case(theme.name);
                        let (row_rect, row_resp) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 28.0),
                            Sense::click(),
                        );
                        row_resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::Role::RadioButton,
                                ui.is_enabled(),
                                is_active,
                                theme.name,
                            )
                        });

                        if is_active {
                            ui.painter()
                                .rect_filled(row_rect, tokens.radius_sm, tokens.hover);
                            ui.painter().rect_stroke(
                                row_rect,
                                tokens.radius_sm,
                                Stroke::new(1.0, tokens.border),
                                StrokeKind::Inside,
                            );
                        } else if row_resp.hovered() {
                            ui.painter()
                                .rect_filled(row_rect, tokens.radius_sm, tokens.bg_sunken);
                        }

                        // Theme Accent Dot Swatch
                        let dot_center = Pos2::new(row_rect.left() + 14.0, row_rect.center().y);
                        ui.painter()
                            .circle_filled(dot_center, 4.5, design::color(theme.accent));

                        // Label
                        ui.painter().text(
                            Pos2::new(row_rect.left() + 28.0, row_rect.center().y),
                            Align2::LEFT_CENTER,
                            theme.name,
                            design::snapped_font(ui, 12.5),
                            if is_active {
                                tokens.text
                            } else {
                                tokens.text_dim
                            },
                        );
                        paint_focus_ring(ui, tokens, row_rect, tokens.radius_sm, &row_resp);

                        if row_resp.clicked() {
                            chosen = theme.name.to_string();
                        }
                    }
                });
            let _ = theme_response.response.accessible_name("Theme");
            select_theme(config, &chosen)
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Material",
        Some("Compositor backdrop transparency effect"),
        |ui| {
            let mut chosen = config.material;
            let mut picked = false;
            combo_style(tokens).apply(ui.style_mut());
            let material_response = ComboBox::from_id_salt("illness_settings_material")
                .width(170.0)
                .selected_text(material_label(config.material, material_fallback))
                .popup_style(popup_style(tokens))
                .show_ui(ui, |ui| {
                    for material in [Material::Mica, Material::Acrylic, Material::Solid] {
                        if ui
                            .selectable_label(config.material == material, material_name(material))
                            .clicked()
                        {
                            chosen = material;
                            picked = true;
                        }
                    }
                });
            let _ = material_response.response.accessible_name("Material");
            if !picked {
                return false;
            }
            match material_pick(config.material, material_fallback, chosen) {
                MaterialPick::Changed => {
                    config.material = chosen;
                    true
                }
                MaterialPick::Retry => {
                    *retry_material = true;
                    false
                }
                MaterialPick::None => false,
            }
        },
    );

    let background_enabled = background_controls_enabled(config.material);
    changed |= setting_card(
        ui,
        tokens,
        "Background",
        Some("Source image or wallpaper for translucent materials"),
        |ui| {
            ui.add_enabled_ui(background_enabled, |ui| {
                let mut chosen = config.background;
                combo_style(tokens).apply(ui.style_mut());
                let background_response = ComboBox::from_id_salt("illness_settings_background")
                    .width(170.0)
                    .selected_text(background_name(config.background))
                    .popup_style(popup_style(tokens))
                    .show_ui(ui, |ui| {
                        for mode in [
                            BackgroundMode::Desktop,
                            BackgroundMode::Image,
                            BackgroundMode::None,
                        ] {
                            ui.selectable_value(&mut chosen, mode, background_name(mode));
                        }
                    });
                let _ = background_response.response.accessible_name("Background");
                if chosen != config.background {
                    config.background = chosen;
                    return true;
                }
                false
            })
            .inner
        },
    );

    if config.background == BackgroundMode::Image {
        changed |= ui
            .add_enabled_ui(background_enabled, |ui| {
                background_image_row(ui, tokens, config, state)
            })
            .inner;
    }

    let opacity_enabled =
        background_opacity_enabled(config.material, config.background, backdrop_present);
    changed |= setting_card(
        ui,
        tokens,
        "Background Opacity",
        Some("0% paints solid theme background; 100% keeps material strength"),
        |ui| {
            ui.add_enabled_ui(opacity_enabled, |ui| {
                design::slider_style(tokens).apply(ui.style_mut());
                ui.spacing_mut().slider_width = 150.0;
                let mut opacity = config.background_opacity;
                let response = ui
                    .add(
                        Slider::new(&mut opacity, 0.0..=100.0)
                            .fixed_decimals(0)
                            .suffix("%"),
                    )
                    .accessible_name("Background Opacity");
                if response.changed() {
                    config.background_opacity = if opacity.is_finite() {
                        opacity.clamp(0.0, 100.0)
                    } else {
                        100.0
                    };
                    true
                } else {
                    false
                }
            })
            .inner
        },
    );

    if material_fallback && config.material != Material::Solid {
        info_note(
            ui,
            tokens,
            "Native materials are unavailable, so the window is Solid. Opacity and images apply when available.",
        );
    } else if !background_enabled {
        info_note(
            ui,
            tokens,
            "Solid paints an opaque background. Choose Mica or Acrylic to use desktop wallpapers.",
        );
    } else if !opacity_enabled {
        let message =
            if config.material == Material::Mica && config.background == BackgroundMode::Image {
                "The image could not be loaded, so Mica paints only its native backdrop."
            } else {
                "Mica with no background ignores opacity. Choose Desktop or Image, or use Acrylic."
            };
        info_note(ui, tokens, message);
    }

    changed |= setting_card(
        ui,
        tokens,
        "Font",
        Some("Monospace font family used for terminal rendering"),
        |ui| {
            let families = fonts::installed_families();
            let mut chosen = config.font_family.clone();
            combo_style(tokens).apply(ui.style_mut());
            let font_response = ComboBox::from_id_salt("illness_settings_font")
                .width(220.0)
                .height(300.0)
                .selected_text(chosen.clone())
                .popup_style(popup_style(tokens))
                .show_ui(ui, |ui| {
                    if !families
                        .iter()
                        .any(|family| family.eq_ignore_ascii_case(&chosen))
                    {
                        let current = chosen.clone();
                        ui.selectable_value(&mut chosen, current.clone(), current);
                    }
                    for family in families {
                        ui.selectable_value(&mut chosen, family.clone(), family);
                    }
                });
            let _ = font_response.response.accessible_name("Font");
            if chosen != config.font_family {
                config.font_family = chosen;
                true
            } else {
                false
            }
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Font Size",
        Some("Terminal character size in pixels; 16 px matches Windows Terminal's 12 pt default"),
        |ui| {
            stepper_widget(
                ui,
                tokens,
                "font_size",
                "Font Size",
                &format!("{:.0} px", config.font_size),
                |dir| {
                    if dir < 0 {
                        if config.font_size > 8.0 {
                            config.font_size = clamp_font_size(config.font_size - 1.0);
                            return true;
                        }
                    } else if config.font_size < 40.0 {
                        config.font_size = clamp_font_size(config.font_size + 1.0);
                        return true;
                    }
                    false
                },
            )
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Line Height",
        Some("Line height multiplier (1.0 - 2.0)"),
        |ui| {
            stepper_widget(
                ui,
                tokens,
                "line_height",
                "Line Height",
                &format!("{:.1}", config.line_height),
                |dir| {
                    if dir < 0 {
                        if config.line_height > 1.0 {
                            config.line_height = clamp_line_height(config.line_height - 0.1);
                            return true;
                        }
                    } else if config.line_height < 2.0 {
                        config.line_height = clamp_line_height(config.line_height + 0.1);
                        return true;
                    }
                    false
                },
            )
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Cursor Style",
        Some("Cursor shape applied to new sessions"),
        |ui| {
            let cursors = [
                (CursorKind::Block, "Block"),
                (CursorKind::Beam, "Beam"),
                (CursorKind::Underline, "Underline"),
            ];
            segmented_cursor_widget(ui, tokens, &mut config.cursor, &cursors)
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Blink Cursor",
        Some("Terminal cursor smoothly blinks when focused"),
        |ui| toggle(ui, tokens, "Blink Cursor", &mut config.cursor_blink),
    );

    changed
}

fn background_image_row(
    ui: &mut Ui,
    tokens: &Tokens,
    config: &mut Config,
    state: &mut OverlayState,
) -> bool {
    let mut changed = false;
    let current = config.background_path.trim().to_string();
    let summary = if current.is_empty() {
        "No image selected".to_string()
    } else {
        elide_path(&current, 40)
    };

    setting_card(ui, tokens, "Custom Image", Some(&summary), |ui| {
        if text_button(ui, tokens, "Browse", false, Vec2::new(68.0, 26.0))
            .accessible_name("Browse background image")
            .clicked()
            && let Some(source) = rfd::FileDialog::new()
                .add_filter("Images", &["png", "jpg", "jpeg", "bmp"])
                .pick_file()
        {
            match import_background(&source) {
                Ok(path) => {
                    let previous = config.background_path.clone();
                    config.background_path = path.to_string_lossy().into_owned();
                    cleanup_imported_background(&previous, &path);
                    changed = true;
                }
                Err(error) => state.set_toast(error),
            }
        }
        if !current.is_empty()
            && text_button(ui, tokens, "Clear", false, Vec2::new(56.0, 26.0))
                .accessible_name("Clear background image")
                .clicked()
        {
            let previous = config.background_path.clone();
            config.background_path.clear();
            cleanup_imported_background(&previous, Path::new(""));
            changed = true;
        }
        changed
    })
}

pub fn background_controls_enabled(material: Material) -> bool {
    material != Material::Solid
}

fn background_opacity_enabled(
    material: Material,
    mode: BackgroundMode,
    backdrop_present: bool,
) -> bool {
    match material {
        Material::Solid => false,
        Material::Acrylic => true,
        Material::Mica => match mode {
            BackgroundMode::None => false,
            BackgroundMode::Desktop => true,
            BackgroundMode::Image => backdrop_present,
        },
    }
}

fn import_background(source: &Path) -> Result<PathBuf, String> {
    let appdata = std::env::var_os("APPDATA")
        .ok_or_else(|| "Cannot save background: APPDATA is not set".to_string())?;
    let directory = PathBuf::from(appdata).join("illness").join("backgrounds");
    import_background_into(source, &directory)
}

fn import_background_into(source: &Path, directory: &Path) -> Result<PathBuf, String> {
    let extension = source
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|extension| matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "bmp"))
        .ok_or_else(|| "Background must be a PNG, JPEG, or BMP image".to_string())?;

    std::fs::create_dir_all(directory)
        .map_err(|error| format!("Could not create {}: {error}", directory.display()))?;

    let stem = safe_stem(source.file_stem().unwrap_or_default());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    const MAX_BACKGROUND_FILE_BYTES: u64 = 64 * 1024 * 1024;
    let mut source_file = std::fs::File::open(source)
        .map_err(|error| format!("Could not read background: {error}"))?;
    let meta = source_file
        .metadata()
        .map_err(|error| format!("Could not read background: {error}"))?;
    if meta.len() > MAX_BACKGROUND_FILE_BYTES {
        return Err("Background image exceeds the 64 MiB limit".to_string());
    }
    let dims = image::image_dimensions(source)
        .map_err(|error| format!("Background is not a valid image: {error}"))?;
    if dims.0 == 0 || dims.1 == 0 {
        return Err("Background image has invalid dimensions".to_string());
    }

    for attempt in 0..1_000_u32 {
        let target = directory.join(format!("{stem}-{stamp}-{attempt}.{extension}"));
        let copied = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target);
        match copied {
            Ok(mut target_file) => {
                if let Err(error) = io::copy(&mut source_file, &mut target_file)
                    .and_then(|_| target_file.sync_all())
                {
                    drop(target_file);
                    let _ = std::fs::remove_file(&target);
                    return Err(format!("Could not copy background: {error}"));
                }
                return Ok(target);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("Could not copy background: {error}")),
        }
    }

    Err("Could not find a free background file name".to_string())
}

fn cleanup_imported_background(previous: &str, replacement: &Path) {
    let Ok(appdata) = std::env::var("APPDATA") else {
        return;
    };
    let directory = PathBuf::from(appdata).join("illness").join("backgrounds");
    remove_imported_background_in(Path::new(previous.trim()), replacement, &directory);
}

fn remove_imported_background_in(previous: &Path, replacement: &Path, directory: &Path) -> bool {
    if previous.as_os_str().is_empty() || same_path(previous, replacement) {
        return false;
    }
    let Some(parent) = previous.parent() else {
        return false;
    };
    if !same_path(parent, directory) {
        return false;
    }
    std::fs::remove_file(previous).is_ok()
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

fn safe_stem(stem: &std::ffi::OsStr) -> String {
    let mut cleaned = String::new();
    for character in stem.to_string_lossy().chars() {
        if cleaned.len() >= 40 {
            break;
        }
        if character.is_ascii_alphanumeric() {
            cleaned.push(character.to_ascii_lowercase());
        } else if !cleaned.ends_with('-') {
            cleaned.push('-');
        }
    }
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "background".to_string()
    } else {
        cleaned
    }
}

fn terminal_section(ui: &mut Ui, tokens: &Tokens, config: &mut Config) -> bool {
    let mut changed = false;
    section_title(ui, tokens, "Terminal");

    changed |= setting_card(
        ui,
        tokens,
        "Default Shell",
        Some("Profile launched when clicking the new tab button"),
        |ui| {
            let mut chosen = config.default_profile.clone();
            let selected = if chosen.trim().is_empty() {
                "None".to_string()
            } else {
                chosen.clone()
            };
            combo_style(tokens).apply(ui.style_mut());
            let shell_response = ComboBox::from_id_salt("illness_settings_default_shell")
                .width(170.0)
                .selected_text(selected)
                .popup_style(popup_style(tokens))
                .show_ui(ui, |ui| {
                    for profile in &config.profiles {
                        if profile.program.trim().is_empty() {
                            continue;
                        }
                        ui.selectable_value(&mut chosen, profile.name.clone(), &profile.name);
                    }
                });
            let _ = shell_response.response.accessible_name("Default Shell");
            if chosen != config.default_profile {
                config.default_profile = chosen;
                true
            } else {
                false
            }
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Scrollback Lines",
        Some("History lines preserved in terminal memory"),
        |ui| {
            stepper_widget(
                ui,
                tokens,
                "scrollback",
                "Scrollback Lines",
                &format!("{}", config.scrollback),
                |dir| {
                    if dir < 0 {
                        if config.scrollback > 1_000 {
                            config.scrollback =
                                clamp_scrollback(config.scrollback.saturating_sub(1_000));
                            return true;
                        }
                    } else if config.scrollback < 200_000 {
                        config.scrollback =
                            clamp_scrollback(config.scrollback.saturating_add(1_000));
                        return true;
                    }
                    false
                },
            )
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Window Padding",
        Some("Internal padding between window border and text grid"),
        |ui| {
            stepper_widget(
                ui,
                tokens,
                "padding",
                "Window Padding",
                &format!("{:.0} px", config.padding),
                |dir| {
                    if dir < 0 {
                        if config.padding > 0.0 {
                            config.padding = clamp_padding(config.padding - 1.0);
                            return true;
                        }
                    } else if config.padding < 32.0 {
                        config.padding = clamp_padding(config.padding + 1.0);
                        return true;
                    }
                    false
                },
            )
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Inherit Working Folder",
        Some("New tabs start in the active tab's current directory"),
        |ui| {
            toggle(
                ui,
                tokens,
                "Inherit Working Folder",
                &mut config.inherit_cwd,
            )
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Copy on Select",
        Some("Automatically copy highlighted text to system clipboard"),
        |ui| toggle(ui, tokens, "Copy on Select", &mut config.copy_on_select),
    );

    changed |= setting_card(
        ui,
        tokens,
        "Shift+Enter Newline",
        Some(
            "Sends ESC CR so TUIs insert a line instead of submitting; off makes Shift+Enter behave like Enter",
        ),
        |ui| {
            toggle(
                ui,
                tokens,
                "Shift+Enter Newline",
                &mut config.shift_enter_newline,
            )
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Confirm on Close",
        Some("Ask before closing the window while multiple tabs are open"),
        |ui| {
            toggle(
                ui,
                tokens,
                "Confirm on Close",
                &mut config.confirm_close_with_tabs,
            )
        },
    );

    changed |= setting_card(
        ui,
        tokens,
        "Warn on Multi-line Paste",
        Some(
            "Ask before pasting text with newlines or control characters when bracketed paste is off",
        ),
        |ui| {
            toggle(
                ui,
                tokens,
                "Warn on Multi-line Paste",
                &mut config.warn_multiline_paste,
            )
        },
    );

    changed
}

fn keybindings_section(
    ui: &mut Ui,
    tokens: &Tokens,
    config: &mut Config,
    state: &mut OverlayState,
) -> bool {
    let mut changed = false;
    section_title(ui, tokens, "Keybindings");
    info_note(ui, tokens, "Edit a chord; valid changes apply immediately.");

    for action in binding_actions() {
        let action_id = action.id();
        let saved = config
            .keybindings
            .get(action_id)
            .cloned()
            .unwrap_or_default();
        let mut text = match &state.binding_edit {
            Some((editing, text)) if editing == action_id => text.clone(),
            _ => saved.clone(),
        };

        setting_card(ui, tokens, action.label(), None, |ui| {
            let response = ui
                .add_sized(
                    [160.0, 28.0],
                    TextEdit::singleline(&mut text)
                        .id(Id::unique(("illness_binding_edit", action_id)))
                        .hint_text("Enter a shortcut")
                        .font(design::snapped_mono_font(ui, 11.5))
                        .text_color(tokens.text)
                        .align(Align2::LEFT_CENTER)
                        .frame(edit_frame(tokens).inner_margin(Margin::symmetric(8, 5))),
                )
                .accessible_name(format!("{} shortcut", action.label()));
            paint_focus_ring(ui, tokens, response.rect, tokens.radius_sm, &response);

            if response.gained_focus() {
                state.binding_edit = Some((action_id.to_string(), text.clone()));
            }

            if response.changed() {
                state.binding_edit = Some((action_id.to_string(), text.clone()));
                if let Ok(edit_changed) =
                    commit_binding_edit(&mut config.keybindings, action_id, &text)
                {
                    changed |= edit_changed;
                }
            }

            let owns_edit = matches!(
                &state.binding_edit,
                Some((editing, _)) if editing == action_id
            );
            if response.lost_focus() && owns_edit {
                match commit_binding_edit(&mut config.keybindings, action_id, &text) {
                    Ok(edit_changed) => changed |= edit_changed,
                    Err(error) => {
                        state
                            .set_toast(format!("Invalid shortcut for {}: {error}", action.label()));
                    }
                }
                state.binding_edit = None;
            }
        });
    }

    changed
}

fn commit_binding_edit(
    bindings: &mut std::collections::BTreeMap<String, String>,
    action_id: &str,
    text: &str,
) -> Result<bool, String> {
    let chord = parse_chord(text)?;
    let normalized = chord.to_string();
    if bindings
        .get(action_id)
        .is_some_and(|current| current == &normalized)
    {
        return Ok(false);
    }

    bindings.insert(action_id.to_string(), normalized);
    Ok(true)
}

fn profile_args_text(args: &[String]) -> String {
    args.join("\n")
}

fn profile_args_from_text(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }

    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

fn profiles_section(
    ui: &mut Ui,
    tokens: &Tokens,
    config: &mut Config,
    state: &mut OverlayState,
) -> bool {
    section_title(ui, tokens, "Profiles");
    info_note(
        ui,
        tokens,
        "Changes apply to new tabs. Renaming a profile automatically updates the default shell.",
    );
    ui.add_space(4.0);

    let mut changed = false;
    let mut remove = None;
    let mut renames: Vec<(String, String, String)> = Vec::new();
    let count = config.profiles.len();
    let existing_names: Vec<String> = config
        .profiles
        .iter()
        .map(|profile| profile.name.clone())
        .collect();

    for (index, profile) in config.profiles.iter_mut().enumerate() {
        let committed_name = profile.name.clone();
        let mut name = committed_name.clone();

        Frame::new()
            .fill(tokens.bg_elev)
            .stroke(Stroke::new(1.0, tokens.border))
            .corner_radius(tokens.radius_md)
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // Top Header Row: Vertically Centered
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = tokens.gap_sm;

                    // Accent Dot. Painted after the name so it can follow the
                    // text's line box: a singleline TextEdit's glyphs sit below
                    // the row centre, which makes a row-centred dot look high.
                    let (swatch, _) =
                        ui.allocate_exact_size(Vec2::splat(PROFILE_DOT_SIZE), Sense::hover());

                    // In-place Profile Name
                    let name_width = (ui.available_width() - 36.0).max(100.0);
                    let name_output = TextEdit::singleline(&mut name)
                        .hint_text("Profile name")
                        .desired_width(name_width)
                        .font(design::snapped_font(ui, 14.0))
                        .text_color(tokens.text)
                        .margin(Margin::ZERO)
                        .align(Align2::LEFT_CENTER)
                        .frame(Frame::NONE)
                        .show(ui);
                    let dot_y = name_output.galley_pos.y + name_output.galley.size().y * 0.5;
                    ui.painter().circle_filled(
                        Pos2::new(swatch.center().x, dot_y),
                        5.0,
                        design::color(profile.accent),
                    );
                    let name_response = name_output
                        .response
                        .response
                        .clone()
                        .accessible_name(format!("Profile {} name", index + 1));

                    if name_response.gained_focus() {
                        state.profile_name_edit = Some((index, committed_name.clone()));
                    }

                    if name_response.changed() {
                        let start_name = match &state.profile_name_edit {
                            Some((edit_index, start)) if *edit_index == index => start.clone(),
                            _ => committed_name.clone(),
                        };
                        let trimmed = name.trim();
                        let duplicate = !trimmed.is_empty()
                            && existing_names.iter().enumerate().any(|(other, existing)| {
                                other != index && existing.trim().eq_ignore_ascii_case(trimmed)
                            });
                        if duplicate {
                            state.set_toast(format!("Profile name \"{trimmed}\" is already used"));
                        } else {
                            let new_name = name.clone();
                            profile.name = new_name.clone();
                            renames.push((committed_name.clone(), start_name, new_name));
                            changed = true;
                        }
                    }

                    if name_response.lost_focus()
                        && let Some((edit_index, start_name)) = state.profile_name_edit.clone()
                        && edit_index == index
                    {
                        if profile.name.trim().is_empty() {
                            profile.name = start_name;
                            state.set_toast("Profile name cannot be empty".to_string());
                            changed = true;
                        }
                        state.profile_name_edit = None;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if count > 1 {
                            let del_btn =
                                icon_button(ui, tokens, Icon::Close, 20.0, "Remove profile");
                            if del_btn.clicked() {
                                remove = Some(index);
                            }
                            del_btn.on_hover_text("Remove profile");
                        }
                    });
                });

                ui.add_space(8.0);

                // Executable Row: Unified 30px height and centered layout
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = tokens.gap_sm;
                    // Match the name text, which starts after the accent dot.
                    ui.add_space(profile_field_origin(tokens));

                    let browse_width = 74.0;
                    let input_width = (ui.available_width() - browse_width - 8.0).max(120.0);

                    let program = ui
                        .add_sized(
                            [input_width, 30.0],
                            TextEdit::singleline(&mut profile.program)
                                .hint_text("Command or executable path")
                                .font(design::snapped_mono_font(ui, 11.5))
                                .text_color(tokens.text)
                                .align(Align2::LEFT_CENTER)
                                .frame(profile_field_frame(tokens, ui.ctx().pixels_per_point())),
                        )
                        .accessible_name(format!("Profile {} program", index + 1));
                    paint_focus_ring(ui, tokens, program.rect, tokens.radius_sm, &program);

                    if program.changed() {
                        changed = true;
                    }
                    let program = program.on_hover_text(&profile.program);
                    if program.lost_focus() && profile.program.trim().is_empty() {
                        state.set_toast(format!(
                            "Profile \"{}\" needs a program path",
                            profile.name
                        ));
                    }

                    let browse =
                        text_button(ui, tokens, "Browse", false, Vec2::new(browse_width, 30.0))
                            .accessible_name(format!("Browse program for Profile {}", index + 1));
                    if browse.clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Programs", &["exe", "cmd", "bat", "com"])
                            .add_filter("All files", &["*"])
                            .pick_file()
                    {
                        profile.program = path.to_string_lossy().into_owned();
                        changed = true;
                    }
                });

                ui.add_space(8.0);

                // Arguments retain their exact per-line boundaries and spaces; no shell parsing.
                ui.horizontal_top(|ui| {
                    ui.add_space(profile_field_origin(tokens));
                    let mut args_text = profile_args_text(&profile.args);
                    let args_alignment = profile_args_alignment(&args_text);
                    let args_response = ui
                        .add(
                            TextEdit::multiline(&mut args_text)
                                .id(Id::unique(("illness_profile_args", index)))
                                .hint_text("Arguments, one per line")
                                .desired_width(ui.available_width())
                                .desired_rows(2)
                                .align(args_alignment)
                                .font(design::snapped_mono_font(ui, 11.5))
                                .text_color(tokens.text)
                                .frame(profile_args_field_frame(
                                    tokens,
                                    ui.ctx().pixels_per_point(),
                                )),
                        )
                        .accessible_name(format!("Profile {} arguments", index + 1));
                    paint_focus_ring(
                        ui,
                        tokens,
                        args_response.rect,
                        tokens.radius_sm,
                        &args_response,
                    );
                    if args_response.changed() {
                        let args = profile_args_from_text(&args_text);
                        if args != profile.args {
                            profile.args = args;
                            changed = true;
                        }
                    }
                    args_response.on_hover_text("Arguments: one exact argument per line");
                });
            });
        ui.add_space(6.0);
    }

    for (previous, start, new) in renames {
        config.note_profile_rename(&previous, &new);
        config.note_profile_rename(&start, &new);
        if !start.eq_ignore_ascii_case(&new) {
            config.hide_profile_name(&start);
        }
    }

    if let Some(index) = remove
        && config.profiles.len() > 1
    {
        let removed = config.profiles.remove(index);
        if config.default_profile.eq_ignore_ascii_case(&removed.name) {
            config.default_profile = config
                .profiles
                .first()
                .map(|profile| profile.name.clone())
                .unwrap_or_default();
        }
        config.hide_profile_name(&removed.name);
        state.profile_name_edit = None;
        changed = true;
    }

    ui.add_space(4.0);
    if text_button(ui, tokens, "+ Add Profile", false, Vec2::new(124.0, 30.0)).clicked() {
        let name = unique_profile_name(&config.profiles);
        config.profiles.push(Profile {
            name: name.clone(),
            program: String::new(),
            args: Vec::new(),
            accent: Rgb::new(tokens.accent.r(), tokens.accent.g(), tokens.accent.b()),
        });
        state.set_toast(format!("Added \"{name}\"; set its executable path"));
        changed = true;
    }

    changed
}

/// Decode the bundled logo once and cache it in egui's temporary data store.
/// Keeping the handle there avoids re-uploading a 256px texture each frame.
fn app_logo(ctx: &Context) -> Option<egui::TextureHandle> {
    const LOGO_PNG: &[u8] = include_bytes!("../../../assets/illness.png");
    let id = Id::unique("illness_app_logo_texture");
    if let Some(cached) = ctx.data(|data| data.get_temp::<Option<egui::TextureHandle>>(id)) {
        return cached;
    }

    let decoded = image::load_from_memory(LOGO_PNG).ok().map(|image| {
        let image = image.to_rgba8();
        let (width, height) = image.dimensions();
        egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], image.as_raw())
    });
    let handle = decoded
        .map(|pixels| ctx.load_texture("illness_app_logo", pixels, egui::TextureOptions::LINEAR));
    // Cache the negative result too: a corrupt asset must not re-decode every frame.
    ctx.data_mut(|data| data.insert_temp(id, handle.clone()));
    handle
}

/// Edge length of the About card logo. It shrinks with the card width so the
/// text column always keeps room, but never grows past the compact cap.
const ABOUT_LOGO_MAX: f32 = 44.0;
const ABOUT_LOGO_MIN: f32 = 28.0;
/// Shared action-strip metrics: every About button is the same height, and the
/// link rows share the same copy glyph so the strip reads as one row.
const ABOUT_BUTTON_HEIGHT: f32 = 26.0;
const ABOUT_BUTTON_MIN_WIDTH: f32 = 96.0;
const ABOUT_BUTTON_PAD: f32 = 12.0;
const ABOUT_ICON_SIZE: f32 = 12.0;
const ABOUT_ICON_GAP: f32 = 6.0;

fn about_logo_size(available_width: f32) -> f32 {
    (available_width * 0.22).clamp(ABOUT_LOGO_MIN, ABOUT_LOGO_MAX)
}

/// Widest label plus symmetric padding, floored at the historic button width
/// so the strip keeps its weight even when every label is short.
fn about_button_width(content_widths: &[f32]) -> f32 {
    let widest = content_widths.iter().copied().fold(0.0_f32, f32::max);
    (widest + 2.0 * ABOUT_BUTTON_PAD).max(ABOUT_BUTTON_MIN_WIDTH)
}

/// Width of `text` in the card's proportional face, without laying out a widget.
fn about_text_width(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(
            text.to_owned(),
            design::snapped_font(ui, size),
            Color32::WHITE,
        )
        .size()
        .x
}

fn about_section(ui: &mut Ui, tokens: &Tokens, theme: &Theme, state: &mut OverlayState) {
    section_title(ui, tokens, "About");

    Frame::new()
        .fill(tokens.bg_elev)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(tokens.radius_md)
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Header: App Icon + Name + Version + Tagline
            let logo_size = about_logo_size(ui.available_width());
            let version = concat!("v", env!("CARGO_PKG_VERSION"));
            let version_font = design::snapped_font(ui, 10.5);
            let v_galley =
                ui.painter()
                    .layout_no_wrap(version.to_owned(), version_font.clone(), tokens.text);
            let badge_size = v_galley.size() + Vec2::new(10.0, 4.0);

            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;

                // Real app logo, decoded once and cached for the panel's lifetime.
                let (icon_box, _) = ui.allocate_exact_size(Vec2::splat(logo_size), Sense::hover());
                if let Some(logo) = app_logo(ui.ctx()) {
                    ui.painter().image(
                        logo.id(),
                        icon_box,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    ui.painter()
                        .rect_filled(icon_box, tokens.radius_md, tokens.control_bg);
                    ui.painter().rect_stroke(
                        icon_box,
                        tokens.radius_md,
                        Stroke::new(1.0, tokens.accent),
                        StrokeKind::Inside,
                    );
                    icons::paint_icon(
                        ui.painter(),
                        Rect::from_center_size(icon_box.center(), Vec2::splat(logo_size * 0.5)),
                        Icon::Terminal,
                        tokens.accent,
                    );
                }

                ui.vertical(|ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = ABOUT_ICON_GAP;

                        // Truncate the name instead of wrapping when a long
                        // version string or a narrow card squeezes the row.
                        ui.scope(|ui| {
                            let reserved = badge_size.x + ABOUT_ICON_GAP;
                            ui.set_max_width((ui.available_width() - reserved).max(24.0));
                            ui.add(
                                Label::new(
                                    RichText::new("Illness Terminal")
                                        .size(design::snap_ui_size(
                                            15.0,
                                            ui.ctx().pixels_per_point(),
                                        ))
                                        .strong()
                                        .color(tokens.text),
                                )
                                .truncate(),
                            );
                        });

                        // Version Pill Badge: sized from the galley so a longer
                        // version grows the pill without reflowing the row.
                        let (badge_rect, _) = ui.allocate_exact_size(badge_size, Sense::hover());
                        ui.painter().rect_filled(badge_rect, 4.0, tokens.bg_sunken);
                        ui.painter().rect_stroke(
                            badge_rect,
                            4.0,
                            Stroke::new(1.0, tokens.border),
                            StrokeKind::Inside,
                        );
                        ui.painter().text(
                            badge_rect.center(),
                            Align2::CENTER_CENTER,
                            version,
                            version_font,
                            tokens.text,
                        );
                    });
                    ui.label(
                        RichText::new("The Terminal Emulator for the Terminally Ill.")
                            .size(design::snap_ui_size(11.5, ui.ctx().pixels_per_point()))
                            .color(tokens.text_dim),
                    );
                });
            });

            ui.add_space(10.0);
            let (divider, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
            ui.painter().rect_filled(divider, 0.0, tokens.border);
            ui.add_space(10.0);

            // Information Grid
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    RichText::new("Active Theme:")
                        .size(design::snap_ui_size(11.5, ui.ctx().pixels_per_point()))
                        .color(tokens.text_dim),
                );
                ui.label(
                    RichText::new(theme.name)
                        .size(design::snap_ui_size(11.5, ui.ctx().pixels_per_point()))
                        .color(tokens.text),
                );
                ui.add_space(10.0);
                ui.label(
                    RichText::new("License:")
                        .size(design::snap_ui_size(11.5, ui.ctx().pixels_per_point()))
                        .color(tokens.text_dim),
                );
                ui.label(
                    RichText::new("MIT OR Apache-2.0")
                        .size(design::snap_ui_size(11.5, ui.ctx().pixels_per_point()))
                        .color(tokens.text),
                );
            });

            ui.add_space(10.0);

            // Action strip: equal widths, all copy the value to the clipboard.
            let label_size = 11.5;
            let alacritty_width =
                ABOUT_ICON_SIZE + ABOUT_ICON_GAP + about_text_width(ui, "Alacritty", label_size);
            let egui_width =
                ABOUT_ICON_SIZE + ABOUT_ICON_GAP + about_text_width(ui, "egui", label_size);
            let license_width = about_text_width(ui, "Copy License", label_size);
            let button_size = Vec2::new(
                about_button_width(&[alacritty_width, egui_width, license_width]),
                ABOUT_BUTTON_HEIGHT,
            );

            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = tokens.gap_sm;

                if link_row(
                    ui,
                    tokens,
                    "Alacritty",
                    "https://github.com/alacritty/alacritty",
                    button_size,
                ) {
                    state.set_toast("Copied Alacritty link");
                }
                if link_row(
                    ui,
                    tokens,
                    "egui",
                    "https://github.com/emilk/egui",
                    button_size,
                ) {
                    state.set_toast("Copied egui link");
                }
                if text_button(ui, tokens, "Copy License", false, button_size).clicked() {
                    ui.ctx().copy_text("MIT OR Apache-2.0".to_string());
                    state.set_toast("Copied license to clipboard");
                }
            });
        });
}

/// Map the confirmation card's choice to the app's close handling.
fn close_confirmation_action(confirm: bool) -> Action {
    if confirm {
        Action::ConfirmCloseWindow
    } else {
        Action::CancelCloseWindow
    }
}

fn close_confirmation_action_for(kind: OverlayKind, confirm: bool) -> Action {
    match kind {
        OverlayKind::ConfirmCloseTab(id) => {
            if confirm {
                Action::ConfirmCloseTab(id)
            } else {
                Action::CancelCloseTab(id)
            }
        }
        _ => close_confirmation_action(confirm),
    }
}

/// Stable id of the confirmation card's primary button. Holding focus marks
/// that the card owns the keyboard, which is the only time Enter confirms.
fn confirm_close_primary_id() -> Id {
    Id::unique("illness_confirm_close_primary")
}

/// Stable id of the paste-confirmation card's primary button.
fn confirm_paste_primary_id() -> Id {
    Id::unique("illness_confirm_paste_primary")
}

const PASTE_PREVIEW_MAX_LINES: usize = 5;
const PASTE_PREVIEW_MAX_CHARS: usize = 120;

fn sanitize_paste_preview_line(line: &str) -> String {
    let mut out = String::new();
    for (count, ch) in line.chars().enumerate() {
        if count >= PASTE_PREVIEW_MAX_CHARS {
            out.push('…');
            break;
        }
        match ch {
            '\x1b' => out.push_str("^["),
            '\u{009b}' => out.push_str("CSI"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("    "),
            c if c.is_control() => {
                let code = c as u32;
                if (1..=26).contains(&code) {
                    out.push('^');
                    out.push((b'@' + code as u8) as char);
                } else {
                    out.push_str(&format!("\\x{code:02x}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn paste_preview_lines(text: &str) -> (Vec<String>, usize) {
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let total = if raw_lines.len() > 1 && raw_lines.last() == Some(&"") {
        raw_lines.len() - 1
    } else {
        raw_lines.len()
    };
    let preview = raw_lines
        .iter()
        .take(total.min(PASTE_PREVIEW_MAX_LINES))
        .map(|line| sanitize_paste_preview_line(line.trim_end_matches('\r')))
        .collect();
    let hidden = total.saturating_sub(PASTE_PREVIEW_MAX_LINES);
    (preview, hidden)
}

fn show_confirm_paste(
    ctx: &Context,
    state: &mut OverlayState,
    tokens: &Tokens,
    just_opened: bool,
) -> Vec<Action> {
    let Some(pending) = state.pending_paste.clone() else {
        state.close();
        return Vec::new();
    };

    let screen = ctx.content_rect();
    let (entry, slide) = entry_progress(ctx, state);
    let width = CONFIRM_CARD_WIDTH.min((screen.width() - 32.0).max(300.0));
    let content_width = width - CONFIRM_MARGIN * 2.0;
    let has_newline = pending.text.contains('\n') || pending.text.contains('\r');
    let title = if has_newline {
        "Paste multiple lines?"
    } else {
        "Paste control characters?"
    };
    let message = if has_newline && pending.line_count > 1 {
        format!(
            "The clipboard contains {} lines. Pasting it may run commands immediately.",
            pending.line_count
        )
    } else if has_newline {
        "The clipboard contains a newline. Pasting it may run a command immediately.".to_string()
    } else {
        "The clipboard contains control characters that may affect the running terminal."
            .to_string()
    };

    let (preview_lines, hidden_lines) = paste_preview_lines(&pending.text);
    let preview_text = preview_lines.join("\n");
    let more_text = (hidden_lines > 0).then(|| {
        if hidden_lines == 1 {
            "… and 1 more line".to_string()
        } else {
            format!("… and {hidden_lines} more lines")
        }
    });

    let ppp = ctx.pixels_per_point();
    let title_height = ctx.fonts_mut(|fonts| {
        fonts
            .layout(
                title.to_owned(),
                design::ui_font(tokens.font_title + 2.0, ppp),
                tokens.text,
                content_width,
            )
            .size()
            .y
    });
    let message_height = ctx.fonts_mut(|fonts| {
        fonts
            .layout(
                message.clone(),
                design::ui_font(tokens.font_body, ppp),
                tokens.text_dim,
                content_width,
            )
            .size()
            .y
    });
    let preview_padding = 10.0;
    let preview_inner_width = (content_width - preview_padding * 2.0).max(60.0);
    let preview_text_height = ctx.fonts_mut(|fonts| {
        fonts
            .layout(
                if preview_text.is_empty() {
                    " ".to_string()
                } else {
                    preview_text.clone()
                },
                design::ui_mono_font(11.5, ppp),
                tokens.text,
                preview_inner_width,
            )
            .size()
            .y
    });
    let more_height = more_text.as_ref().map_or(0.0, |text| {
        6.0 + ctx.fonts_mut(|fonts| {
            fonts
                .layout(
                    text.clone(),
                    design::ui_font(11.5, ppp),
                    tokens.text_dim,
                    preview_inner_width,
                )
                .size()
                .y
        })
    });
    let preview_box_height = (preview_padding * 2.0 + preview_text_height + more_height).ceil();
    let height = (CONFIRM_MARGIN * 2.0
        + title_height
        + 10.0
        + message_height
        + 14.0
        + preview_box_height
        + 22.0
        + CONFIRM_BUTTON_HEIGHT)
        .ceil();

    let card = Rect::from_center_size(
        Pos2::new(screen.center().x, screen.center().y - slide),
        Vec2::new(width, height),
    );

    let mut confirm = false;
    let mut cancel = false;
    let mut backdrop_clicked = false;

    Area::new(Id::unique("illness_confirm_paste_modal"))
        .order(Order::Foreground)
        .fixed_pos(Pos2::ZERO)
        .interactable(true)
        .fade_in(false)
        .show(ctx, |ui| {
            let (bg_rect, bg_response) = ui.allocate_exact_size(screen.size(), Sense::click());
            let backdrop_alpha = (f32::from(BACKDROP_ALPHA) * entry).round() as u8;
            ui.painter()
                .rect_filled(bg_rect, 0.0, Color32::from_black_alpha(backdrop_alpha));
            backdrop_clicked = bg_response.clicked();

            ui.scope_builder(egui::UiBuilder::new().max_rect(card), |ui| {
                ui.set_width(width);
                ui.set_opacity(entry);

                ui.painter().add(egui::Shape::Rect(
                    ui.style()
                        .visuals
                        .window_shadow
                        .as_shape(card, tokens.radius_md),
                ));
                ui.painter()
                    .rect_filled(card, tokens.radius_md, tokens.bg_elev);
                ui.painter().rect_stroke(
                    card,
                    tokens.radius_md,
                    Stroke::new(1.0, tokens.card_border),
                    StrokeKind::Inside,
                );
                let dialog = ui.interact(
                    card,
                    Id::unique("illness_confirm_paste_accessibility"),
                    Sense::hover(),
                );
                dialog.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Dialog, true, title));
                ctx.accesskit_node_builder(dialog.id, |node| {
                    node.set_description(message.clone());
                });

                let mut content = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(card.shrink(CONFIRM_MARGIN))
                        .layout(Layout::top_down(Align::Min))
                        .accessibility_parent(dialog.id),
                );
                {
                    let ui = &mut content;
                    ui.set_width(content_width);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    ui.label(
                        RichText::new(title)
                            .font(semibold_font(ui, tokens.font_title + 2.0))
                            .color(tokens.text),
                    );

                    ui.add_space(8.0);

                    ui.label(
                        RichText::new(message)
                            .size(design::snap_ui_size(
                                tokens.font_body,
                                ui.ctx().pixels_per_point(),
                            ))
                            .color(tokens.text_dim),
                    );

                    ui.add_space(14.0);

                    Frame::new()
                        .fill(tokens.bg_sunken)
                        .stroke(Stroke::new(1.0, tokens.border))
                        .corner_radius(tokens.radius_sm)
                        .inner_margin(Margin::same(preview_padding as i8))
                        .show(ui, |ui| {
                            ui.set_width(preview_inner_width);
                            ui.label(
                                RichText::new(&preview_text)
                                    .font(design::snapped_mono_font(ui, 11.5))
                                    .color(tokens.text),
                            );
                            if let Some(more) = &more_text {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(more)
                                        .size(design::snap_ui_size(
                                            11.5,
                                            ui.ctx().pixels_per_point(),
                                        ))
                                        .color(tokens.text_dim),
                                );
                            }
                        });

                    ui.add_space(22.0);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let primary = accent_button(
                            ui,
                            tokens,
                            "Paste anyway",
                            Vec2::new(CONFIRM_BUTTON_WIDTH, CONFIRM_BUTTON_HEIGHT),
                            confirm_paste_primary_id(),
                        );
                        if just_opened {
                            primary.request_focus();
                        }
                        if primary.clicked() {
                            confirm = true;
                        }

                        ui.add_space(tokens.gap_sm);

                        if text_button(
                            ui,
                            tokens,
                            "Cancel",
                            false,
                            Vec2::new(CONFIRM_BUTTON_WIDTH, CONFIRM_BUTTON_HEIGHT),
                        )
                        .clicked()
                        {
                            cancel = true;
                        }
                    });
                }
            });
        });

    if confirm {
        return vec![Action::ConfirmPaste];
    }

    let outside = ctx
        .input(|input| input.pointer.interact_pos())
        .is_none_or(|pos| !card.contains(pos));
    if cancel || (backdrop_clicked && outside) {
        state.close();
    }

    Vec::new()
}

/// Keyboard choice for the confirmation card.
///
/// Escape cancels and Enter confirms. Escape wins when both keys arrive in the
/// same frame. Enter only counts while the card holds focus, so a stray Enter
/// aimed at the terminal cannot confirm a window close.
fn close_confirmation_choice(escape: bool, enter: bool, card_focused: bool) -> Option<bool> {
    if escape {
        Some(false)
    } else if enter && card_focused {
        Some(true)
    } else {
        None
    }
}

/// Consume an Enter press that carries no modifiers at all.
///
/// `InputState::consume_key(Modifiers::NONE, Enter)` also matches Shift+Enter
/// and Alt+Enter, because extra Shift and Alt are ignored by design. The
/// destructive confirmation must only answer a plain Enter, so it filters on
/// the event's exact modifiers before consuming it.
fn consume_plain_enter(input: &mut egui::InputState) -> bool {
    let mut found = false;
    input.events.retain(|event| {
        let plain = matches!(
            event,
            egui::Event::Key {
                key: Key::Enter,
                pressed: true,
                modifiers,
                ..
            } if modifiers.is_none()
        );
        found |= plain;
        !plain
    });
    found
}

fn consume_modified_enter_activation(input: &mut egui::InputState) {
    input.events.retain(|event| {
        !matches!(
            event,
            egui::Event::Key {
                key: Key::Enter,
                pressed: true,
                modifiers,
                ..
            } if !modifiers.is_none()
        )
    });
}

fn consume_space_activation(input: &mut egui::InputState) {
    input.events.retain(|event| {
        !matches!(
            event,
            egui::Event::Key {
                key: Key::Space,
                pressed: true,
                ..
            }
        )
    });
}

/// Message for the confirmation card, pluralized from the terminal-tab count
/// measured for this frame. A shell can exit while the card is open, so the
/// text is rebuilt every frame instead of being captured when it opened.
fn close_confirmation_message(tab_count: usize) -> String {
    if tab_count == 1 {
        "1 tab is open. Closing the window ends the session.".to_string()
    } else {
        format!("{tab_count} tabs are open. Closing the window ends every session.")
    }
}

/// Layout constants for the close-confirmation card. They are shared by
/// [`confirm_close_card_height`] and [`show_confirm_close`], so the height
/// computed for the card always matches the content laid out inside it.
const CONFIRM_CARD_WIDTH: f32 = 480.0;
const CONFIRM_MARGIN: f32 = 26.0;
const CONFIRM_BUTTON_HEIGHT: f32 = 34.0;
const CONFIRM_BUTTON_WIDTH: f32 = 112.0;

fn confirm_close_card_height(title_height: f32, message_height: f32) -> f32 {
    CONFIRM_MARGIN * 2.0 + title_height + 10.0 + message_height + 24.0 + CONFIRM_BUTTON_HEIGHT
}

/// Confirmation card shown when the window close is held back for more than
/// one open terminal tab. Escape cancels; only the primary button (or Enter)
/// reports a confirmed close.
fn show_confirm_close(
    ctx: &Context,
    state: &mut OverlayState,
    tokens: &Tokens,
    tab_count: usize,
    just_opened: bool,
) -> Vec<Action> {
    let screen = ctx.content_rect();
    let (entry, slide) = entry_progress(ctx, state);
    let width = CONFIRM_CARD_WIDTH.min((screen.width() - 32.0).max(300.0));
    let content_width = width - CONFIRM_MARGIN * 2.0;
    let (title, message, primary_label) = match state.kind {
        OverlayKind::ConfirmCloseTab(_) => (
            "Close tab?",
            "This tab has a running session. Closing it ends that session.".to_string(),
            "Close Tab",
        ),
        _ => (
            "Close window?",
            close_confirmation_message(tab_count),
            "Close Window",
        ),
    };
    let ppp = ctx.pixels_per_point();

    let title_height = ctx.fonts_mut(|fonts| {
        fonts
            .layout(
                title.to_owned(),
                design::ui_font(tokens.font_title + 2.0, ppp),
                tokens.text,
                content_width,
            )
            .size()
            .y
    });
    let message_height = ctx.fonts_mut(|fonts| {
        fonts
            .layout(
                message.clone(),
                design::ui_font(tokens.font_body, ppp),
                tokens.text_dim,
                content_width,
            )
            .size()
            .y
    });

    let height = confirm_close_card_height(title_height, message_height).ceil();
    let card = Rect::from_center_size(
        Pos2::new(screen.center().x, screen.center().y - slide),
        Vec2::new(width, height),
    );

    let mut choice = None;
    let mut backdrop_clicked = false;

    Area::new(Id::unique("illness_confirm_close_modal"))
        .order(Order::Foreground)
        .fixed_pos(Pos2::ZERO)
        .interactable(true)
        .fade_in(false)
        .show(ctx, |ui| {
            let (bg_rect, bg_response) = ui.allocate_exact_size(screen.size(), Sense::click());
            let backdrop_alpha = (f32::from(BACKDROP_ALPHA) * entry).round() as u8;
            ui.painter()
                .rect_filled(bg_rect, 0.0, Color32::from_black_alpha(backdrop_alpha));
            backdrop_clicked = bg_response.clicked();

            ui.scope_builder(egui::UiBuilder::new().max_rect(card), |ui| {
                ui.set_width(width);
                ui.set_opacity(entry);

                ui.painter().add(egui::Shape::Rect(
                    ui.style()
                        .visuals
                        .window_shadow
                        .as_shape(card, tokens.radius_md),
                ));
                ui.painter()
                    .rect_filled(card, tokens.radius_md, tokens.bg_elev);
                ui.painter().rect_stroke(
                    card,
                    tokens.radius_md,
                    Stroke::new(1.0, tokens.card_border),
                    StrokeKind::Inside,
                );
                let dialog = ui.interact(
                    card,
                    Id::unique("illness_confirm_close_accessibility"),
                    Sense::hover(),
                );
                dialog.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Dialog, true, title));
                ctx.accesskit_node_builder(dialog.id, |node| {
                    node.set_description(message.clone());
                });

                let mut content = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(card.shrink(CONFIRM_MARGIN))
                        .layout(Layout::top_down(Align::Min))
                        .accessibility_parent(dialog.id),
                );
                {
                    let ui = &mut content;
                    ui.set_width(content_width);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    ui.label(
                        RichText::new(title)
                            .font(semibold_font(ui, tokens.font_title + 2.0))
                            .color(tokens.text),
                    );

                    ui.add_space(8.0);

                    ui.label(
                        RichText::new(message)
                            .size(design::snap_ui_size(
                                tokens.font_body,
                                ui.ctx().pixels_per_point(),
                            ))
                            .color(tokens.text_dim),
                    );

                    ui.add_space(24.0);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let primary = danger_button(
                            ui,
                            tokens,
                            primary_label,
                            Vec2::new(CONFIRM_BUTTON_WIDTH, CONFIRM_BUTTON_HEIGHT),
                            confirm_close_primary_id(),
                        );
                        // The card takes the keyboard when it appears, so Enter
                        // is an explicit confirm from then on. The focus id is
                        // how `show` knows the card owns that Enter.
                        if just_opened {
                            primary.request_focus();
                        }
                        // Pointer, keyboard and native accessibility activation
                        // all use egui's complete click response. Plain Enter
                        // is additionally guarded by the card-focus check above.
                        if primary.clicked() {
                            choice = Some(true);
                        }

                        ui.add_space(tokens.gap_sm);

                        if text_button(
                            ui,
                            tokens,
                            "Cancel",
                            false,
                            Vec2::new(CONFIRM_BUTTON_WIDTH, CONFIRM_BUTTON_HEIGHT),
                        )
                        .clicked()
                        {
                            choice = Some(false);
                        }
                    });
                }
            });
        });

    if let Some(confirm) = choice {
        let kind = state.kind;
        // Only window confirmation is fully handled by this overlay. The app
        // still owes exact-id validation for a pending tab confirmation.
        if matches!(kind, OverlayKind::ConfirmClose) {
            state.close();
        }
        return vec![close_confirmation_action_for(kind, confirm)];
    }

    let outside = ctx
        .input(|input| input.pointer.interact_pos())
        .is_none_or(|pos| !card.contains(pos));
    if backdrop_clicked && outside {
        state.close();
    }

    Vec::new()
}

fn show_toast(ctx: &Context, state: &mut OverlayState, tokens: &Tokens) {
    let Some(message) = state.toast.clone() else {
        state.toast_deadline = None;
        return;
    };

    let now = ctx.input(|input| input.time);
    let deadline = match state.toast_deadline {
        Some(deadline) if now < deadline => deadline,
        Some(_) => {
            state.toast = None;
            state.toast_deadline = None;
            return;
        }
        None => {
            let deadline = now + TOAST_SECS;
            state.toast_deadline = Some(deadline);
            deadline
        }
    };

    ctx.request_repaint_after(Duration::from_secs_f64((deadline - now).max(0.001)));
    let elapsed = (now - (deadline - TOAST_SECS)).max(0.0);
    let remaining = (deadline - now).max(0.0);
    let fade_in = (elapsed / 0.12).clamp(0.0, 1.0);
    let fade_out = (remaining / 0.18).clamp(0.0, 1.0);
    let opacity = fade_in.min(fade_out) as f32;
    if opacity < 1.0 {
        ctx.request_repaint_after(Duration::from_millis(16));
    }
    Area::new(Id::unique("illness_toast"))
        .order(Order::Tooltip)
        .anchor(
            Align2::CENTER_BOTTOM,
            Vec2::new(0.0, -20.0 - (1.0 - opacity) * 4.0),
        )
        .interactable(false)
        .fade_in(false)
        .show(ctx, |ui| {
            ui.set_opacity(opacity);
            Frame::new()
                .fill(tokens.bg_elev)
                .stroke(Stroke::new(1.0, tokens.border))
                .corner_radius(tokens.radius_md)
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(message)
                            .size(design::snap_ui_size(12.5, ui.ctx().pixels_per_point()))
                            .color(tokens.text),
                    );
                });
        });
}

fn edit_frame(tokens: &Tokens) -> Frame {
    Frame::new()
        .fill(tokens.control_bg)
        .stroke(Stroke::new(1.0, tokens.control_border))
        .corner_radius(tokens.radius_sm)
}

fn setting_card<R>(
    ui: &mut Ui,
    tokens: &Tokens,
    title: &str,
    description: Option<&str>,
    controls: impl FnOnce(&mut Ui) -> R,
) -> R {
    let desired_width = ui.available_width();
    let min_height = if description.is_some() { 56.0 } else { 46.0 };

    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(desired_width, min_height), Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title));
    if let Some(description) = description {
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_description(description.to_owned());
        });
    }

    // Settings rows share a quiet page surface and use a fine divider between
    // options. Controls keep their own filled surface and stroke, so each row
    // stays easy to scan without wrapping every setting in another card.
    let divider = design::mix(tokens.border, tokens.bg, 0.45);
    ui.painter().rect_filled(
        Rect::from_min_size(
            Pos2::new(rect.left() + 16.0, rect.bottom() - 1.0),
            Vec2::new((rect.width() - 32.0).max(0.0), 1.0),
        ),
        0.0,
        divider,
    );

    let controls_width = 340.0_f32.min(rect.width() * 0.55);
    let text_left = rect.left() + 16.0;
    let text_right = (rect.right() - controls_width - 8.0).max(text_left);

    if let Some(desc) = description {
        let title_y = rect.center().y - 10.0;
        let desc_y = rect.center().y + 10.0;

        paint_single_line(
            ui,
            ui.painter(),
            text_left,
            title_y,
            title,
            semibold_font(ui, tokens.font_body),
            tokens.text,
        );
        paint_single_line(
            ui,
            ui.painter(),
            text_left,
            desc_y,
            desc,
            design::snapped_font(ui, tokens.font_small),
            tokens.text_dim,
        );
    } else {
        paint_single_line(
            ui,
            ui.painter(),
            text_left,
            rect.center().y,
            title,
            semibold_font(ui, tokens.font_body),
            tokens.text,
        );
    }

    let mut right_child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_max(
                Pos2::new(text_right, rect.top()),
                Pos2::new(rect.right() - 14.0, rect.bottom()),
            ))
            .layout(Layout::right_to_left(Align::Center)),
    );

    controls(&mut right_child)
}

fn stepper_widget(
    ui: &mut Ui,
    tokens: &Tokens,
    salt: &str,
    accessible_label: &str,
    label: &str,
    mut on_step: impl FnMut(i32) -> bool,
) -> bool {
    let mut changed = false;
    let (rect, value_response) = ui.allocate_exact_size(Vec2::new(128.0, 30.0), Sense::hover());
    value_response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Label,
            ui.is_enabled(),
            format!("{accessible_label}: {label}"),
        )
    });

    ui.painter()
        .rect_filled(rect, tokens.radius_sm, tokens.control_bg);
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );

    let btn_w = 30.0;
    let minus_rect = Rect::from_min_size(rect.min, Vec2::new(btn_w, rect.height()));
    let plus_rect = Rect::from_min_size(
        Pos2::new(rect.right() - btn_w, rect.top()),
        Vec2::new(btn_w, rect.height()),
    );

    let minus_resp = ui.interact(
        minus_rect,
        Id::unique(("illness_stepper", salt, "minus")),
        Sense::click(),
    );
    minus_resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            ui.is_enabled(),
            format!("Decrease {accessible_label}"),
        )
    });
    if minus_resp.hovered() {
        ui.painter().rect_filled(
            minus_rect,
            CornerRadius {
                nw: tokens.radius_sm as u8,
                sw: tokens.radius_sm as u8,
                ne: 0,
                se: 0,
            },
            tokens.hover,
        );
    }
    ui.painter().text(
        minus_rect.center(),
        Align2::CENTER_CENTER,
        "−",
        design::snapped_font(ui, 15.0),
        if minus_resp.hovered() {
            tokens.text
        } else {
            tokens.text_dim
        },
    );
    paint_focus_ring(ui, tokens, minus_rect, tokens.radius_sm, &minus_resp);
    if minus_resp.clicked() {
        changed |= on_step(-1);
    }

    let plus_resp = ui.interact(
        plus_rect,
        Id::unique(("illness_stepper", salt, "plus")),
        Sense::click(),
    );
    plus_resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            ui.is_enabled(),
            format!("Increase {accessible_label}"),
        )
    });
    if plus_resp.hovered() {
        ui.painter().rect_filled(
            plus_rect,
            CornerRadius {
                ne: tokens.radius_sm as u8,
                se: tokens.radius_sm as u8,
                nw: 0,
                sw: 0,
            },
            tokens.hover,
        );
    }
    ui.painter().text(
        plus_rect.center(),
        Align2::CENTER_CENTER,
        "+",
        design::snapped_font(ui, 15.0),
        if plus_resp.hovered() {
            tokens.text
        } else {
            tokens.text_dim
        },
    );
    paint_focus_ring(ui, tokens, plus_rect, tokens.radius_sm, &plus_resp);
    if plus_resp.clicked() {
        changed |= on_step(1);
    }

    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        design::snapped_font(ui, tokens.font_small),
        tokens.text,
    );

    changed
}

/// Reserved width of the accent dot column at the start of a profile card.
const PROFILE_DOT_SIZE: f32 = 14.0;

/// Left inset that lines a profile card's program field up with the name
/// text: the reserved dot column plus the row's item spacing.
fn profile_row_inset(tokens: &Tokens) -> f32 {
    PROFILE_DOT_SIZE + tokens.gap_sm
}

/// Requested logical padding between a profile's program text and the field
/// border, before pixel snapping.
const PROFILE_FIELD_TEXT_INSET: f32 = 12.0;
const PROFILE_ARGS_VERTICAL_INSET: f32 = 5.0;

/// Inner margin of the program field, snapped to physical pixels so the text
/// does not land on a half-pixel. Horizontal padding only; the 30 pt row
/// supplies the vertical centring.
fn profile_field_margin(ppp: f32) -> Margin {
    let inset = design::snap_ui_size(PROFILE_FIELD_TEXT_INSET, ppp)
        .round()
        .max(8.0) as i8;
    Margin::symmetric(inset, 0)
}

fn profile_args_field_margin(ppp: f32) -> Margin {
    let horizontal = profile_field_margin(ppp);
    let vertical = design::snap_ui_size(PROFILE_ARGS_VERTICAL_INSET, ppp)
        .round()
        .max(4.0) as i8;
    Margin {
        left: horizontal.left,
        right: horizontal.right,
        top: vertical,
        bottom: vertical,
    }
}

fn profile_args_alignment(text: &str) -> Align2 {
    if text.contains('\n') {
        Align2::LEFT_TOP
    } else {
        Align2::LEFT_CENTER
    }
}

/// Left padding the program text gets from its field border.
#[cfg(test)]
fn profile_field_text_inset(ppp: f32) -> f32 {
    f32::from(profile_field_margin(ppp).left)
}

/// X origin of the program field, relative to the card body: the reserved dot
/// column plus one item spacing, which is also where the profile name starts.
fn profile_field_origin(tokens: &Tokens) -> f32 {
    profile_row_inset(tokens)
}

/// Sunken field frame for the program path, carrying the text padding. A
/// custom [`Frame`] replaces `TextEdit::margin`, so the inset must live here.
fn profile_field_frame(tokens: &Tokens, ppp: f32) -> Frame {
    edit_frame(tokens).inner_margin(profile_field_margin(ppp))
}

fn profile_args_field_frame(tokens: &Tokens, ppp: f32) -> Frame {
    edit_frame(tokens).inner_margin(profile_args_field_margin(ppp))
}

/// Fill for the selected segment of a segmented control.
///
/// An elevated fill is invisible because the control sits on an elevated card,
/// so the selection is carried by an accent tint instead.
fn pill_fill(tokens: &Tokens) -> Color32 {
    design::mix(tokens.bg_elev, tokens.accent, 0.24)
}

/// Accent-leaning border for the selected segment, so it still reads on light
/// themes where the fill difference from the card is smaller.
fn pill_stroke(tokens: &Tokens) -> Color32 {
    design::mix(tokens.accent, tokens.text, 0.20)
}

/// Fluent filled control surface for a closed combo box.
fn combo_fill(tokens: &Tokens) -> Color32 {
    tokens.control_bg
}

/// Resting stroke for filled combo boxes and their popups.
fn combo_stroke(tokens: &Tokens) -> Color32 {
    tokens.control_border
}

/// Input styling for combo boxes and their popups.
fn combo_style(tokens: &Tokens) -> egui::style::StyleModifier {
    let tokens = *tokens;
    egui::style::StyleModifier::new(move |style| {
        let stroke = Stroke::new(1.0, combo_stroke(&tokens));
        let fill = combo_fill(&tokens);
        style.visuals.widgets.inactive.bg_fill = fill;
        style.visuals.widgets.inactive.weak_bg_fill = fill;
        style.visuals.widgets.inactive.bg_stroke = stroke;
        style.visuals.widgets.hovered.bg_stroke = stroke;
        style.visuals.widgets.active.bg_stroke = stroke;
        style.visuals.widgets.open.bg_stroke = stroke;
    })
}

/// Semi-bold font at `size`, snapped to the current display scale.
fn semibold_font(ui: &Ui, size: f32) -> FontId {
    design::semibold(design::snap_ui_size(size, ui.ctx().pixels_per_point()))
}

fn paint_focus_ring(ui: &Ui, tokens: &Tokens, rect: Rect, radius: f32, response: &Response) {
    paint_focus_ring_color(ui, tokens.accent, rect, radius, response);
}

fn paint_focus_ring_color(ui: &Ui, color: Color32, rect: Rect, radius: f32, response: &Response) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect.shrink(2.0),
            radius,
            Stroke::new(2.0, color),
            StrokeKind::Inside,
        );
    }
}

fn segmented_cursor_widget(
    ui: &mut Ui,
    tokens: &Tokens,
    current: &mut CursorKind,
    options: &[(CursorKind, &str)],
) -> bool {
    let mut changed = false;
    let height = 30.0;
    let opt_width = 74.0;
    let total_width = opt_width * options.len() as f32;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_width, height), Sense::hover());

    ui.painter()
        .rect_filled(rect, tokens.radius_sm, tokens.control_bg);
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, tokens.control_border),
        StrokeKind::Inside,
    );

    for (i, (kind, label)) in options.iter().enumerate() {
        let opt_rect = Rect::from_min_size(
            Pos2::new(rect.left() + i as f32 * opt_width, rect.top()),
            Vec2::new(opt_width, height),
        );
        let resp = ui.interact(
            opt_rect,
            Id::unique(("illness_cursor_option", i)),
            Sense::click(),
        );
        let selected = *current == *kind;
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::RadioButton, ui.is_enabled(), selected, *label)
        });

        if selected {
            let pill = opt_rect.shrink(2.0);
            ui.painter()
                .rect_filled(pill, tokens.radius_sm - 1.0, pill_fill(tokens));
            ui.painter().rect_stroke(
                pill,
                tokens.radius_sm - 1.0,
                Stroke::new(1.0, pill_stroke(tokens)),
                StrokeKind::Inside,
            );
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(opt_rect.shrink(2.0), tokens.radius_sm - 1.0, tokens.hover);
        }

        let label_font = design::snapped_font(ui, tokens.font_small);
        let label_color = if selected {
            tokens.text
        } else {
            tokens.text_dim
        };
        let galley = single_line_galley(ui, ui.painter(), *label, &label_font, label_color);
        ui.painter().galley(
            Pos2::new(
                opt_rect.center().x - galley.size().x * 0.5,
                opt_rect.center().y + design::cap_center_offset(ui, &label_font)
                    - galley.size().y * 0.5,
            ),
            galley,
            label_color,
        );
        paint_focus_ring(ui, tokens, opt_rect, tokens.radius_sm - 1.0, &resp);

        if resp.clicked() && *current != *kind {
            *current = *kind;
            changed = true;
        }
    }

    changed
}

fn popup_style(tokens: &Tokens) -> egui::style::StyleModifier {
    let tokens = *tokens;
    egui::style::StyleModifier::new(move |style| {
        style.visuals.window_fill = tokens.bg_elev;
        style.visuals.window_stroke = Stroke::new(1.0, combo_stroke(&tokens));
        style.visuals.window_corner_radius = egui::CornerRadius::same(tokens.radius_md as u8);
        style.visuals.menu_corner_radius = egui::CornerRadius::same(tokens.radius_md as u8);
        style.spacing.menu_margin = Margin::same(4);
    })
}

fn section_title(ui: &mut Ui, tokens: &Tokens, title: &str) {
    ui.add_space(14.0);
    ui.label(
        RichText::new(title)
            .font(semibold_font(ui, tokens.font_title))
            .color(tokens.text),
    );
    ui.add_space(2.0);
}

fn info_note(ui: &mut Ui, tokens: &Tokens, text: &str) {
    ui.label(
        RichText::new(text)
            .size(design::snap_ui_size(11.0, ui.ctx().pixels_per_point()))
            .color(tokens.text_dim),
    );
    ui.add_space(2.0);
}

fn muted_label(ui: &mut Ui, tokens: &Tokens, text: impl Into<String>) {
    ui.label(
        RichText::new(text.into())
            .size(design::snap_ui_size(11.0, ui.ctx().pixels_per_point()))
            .color(tokens.text_dim),
    );
}

fn text_button(ui: &mut Ui, tokens: &Tokens, label: &str, selected: bool, size: Vec2) -> Response {
    let enabled = ui.is_enabled();
    let (rect, response) = ui.allocate_exact_size(
        size,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let fill = if !enabled {
        tokens.bg
    } else if selected {
        tokens.accent
    } else {
        let hover = ui
            .ctx()
            .animate_bool_with_time(response.id, response.hovered(), HOVER_SECS);
        design::mix(tokens.bg_elev, tokens.hover, hover)
    };
    ui.painter().rect_filled(rect, tokens.radius_sm, fill);
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    let text_color = if !enabled {
        tokens.text_dim
    } else if selected {
        tokens.bg
    } else {
        tokens.text
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        design::snapped_font(ui, 11.5),
        text_color,
    );
    paint_focus_ring(ui, tokens, rect, tokens.radius_sm, &response);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response
}

fn accent_button(ui: &mut Ui, tokens: &Tokens, label: &str, size: Vec2, id: Id) -> Response {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(rect, id, Sense::click());
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered(), HOVER_SECS);
    let fill = design::fade(tokens.accent, 0.9 + 0.1 * hover);
    ui.painter().rect_filled(rect, tokens.radius_sm, fill);
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    paint_focus_ring_color(ui, tokens.text, rect, tokens.radius_sm, &response);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        design::snapped_font(ui, 11.5),
        tokens.bg,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    response
}

fn danger_button(ui: &mut Ui, tokens: &Tokens, label: &str, size: Vec2, id: Id) -> Response {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(rect, id, Sense::click());
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered(), HOVER_SECS);

    let fill = design::fade(tokens.danger, 0.88 + 0.12 * hover);
    ui.painter().rect_filled(rect, tokens.radius_sm, fill);
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );

    // Use the neutral foreground for the focus ring so the destructive red
    // button does not carry an unrelated accent color around its edge.
    paint_focus_ring_color(ui, tokens.text, rect, tokens.radius_sm, &response);

    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        design::snapped_font(ui, 11.5),
        Color32::WHITE,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));

    response
}

fn toggle(ui: &mut Ui, tokens: &Tokens, label: &str, value: &mut bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(38.0, 20.0), Sense::click());
    let radius = rect.height() * 0.5;
    let on = ui
        .ctx()
        .animate_bool_with_time(response.id, *value, TOGGLE_SECS);
    let track = design::mix(
        if response.hovered() {
            design::mix(tokens.control_bg, tokens.hover, 0.45)
        } else {
            tokens.control_bg
        },
        tokens.accent,
        on,
    );
    ui.painter().rect_filled(rect, radius, track);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, design::mix(tokens.control_border, tokens.accent, on)),
        StrokeKind::Inside,
    );

    let knob_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), on);
    ui.painter().circle_filled(
        Pos2::new(knob_x, rect.center().y),
        radius - 3.0,
        design::mix(
            if response.hovered() {
                tokens.text
            } else {
                tokens.text_dim
            },
            Color32::WHITE,
            on,
        ),
    );
    paint_focus_ring(ui, tokens, rect, radius, &response);

    let changed = response.clicked();
    if changed {
        *value = !*value;
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), *value, label)
    });
    changed
}

fn icon_button(ui: &mut Ui, tokens: &Tokens, icon: Icon, size: f32, label: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered(), HOVER_SECS);
    if hover > 0.0 {
        ui.painter()
            .rect_filled(rect, tokens.radius_sm, design::fade(tokens.hover, hover));
    }
    let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(12.0));
    icons::paint_icon(
        ui.painter(),
        icon_rect,
        icon,
        design::mix(tokens.text_dim, tokens.text, hover),
    );
    paint_focus_ring(ui, tokens, rect, tokens.radius_sm, &response);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    response
}

/// Copy-to-clipboard row. The copy glyph (not a `↗`) tells the truth about
/// what the click does; the URL itself is handled by the caller's toast.
fn link_row(ui: &mut Ui, tokens: &Tokens, label: &str, url: &str, size: Vec2) -> bool {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Copy link");
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            ui.is_enabled(),
            format!("Copy {label} link"),
        )
    });
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered(), HOVER_SECS);
    if hover > 0.0 {
        ui.painter()
            .rect_filled(rect, tokens.radius_sm, design::fade(tokens.hover, hover));
    }
    ui.painter().rect_stroke(
        rect,
        tokens.radius_sm,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );

    let font = design::snapped_font(ui, 11.5);
    let text_width = about_text_width(ui, label, 11.5);
    let content = ABOUT_ICON_SIZE + ABOUT_ICON_GAP + text_width;
    let left = rect.center().x - content * 0.5;
    let color = design::mix(tokens.text, tokens.accent, hover);
    icons::paint_icon(
        ui.painter(),
        Rect::from_center_size(
            Pos2::new(left + ABOUT_ICON_SIZE * 0.5, rect.center().y),
            Vec2::splat(ABOUT_ICON_SIZE),
        ),
        Icon::Copy,
        color,
    );
    ui.painter().text(
        Pos2::new(left + ABOUT_ICON_SIZE + ABOUT_ICON_GAP, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        color,
    );
    paint_focus_ring(ui, tokens, rect, tokens.radius_sm, &response);

    if response.clicked() {
        ui.ctx().copy_text(url.to_string());
        true
    } else {
        false
    }
}

fn material_name(material: Material) -> &'static str {
    match material {
        Material::Mica => "Mica",
        Material::Acrylic => "Acrylic",
        Material::Solid => "Solid",
    }
}

fn material_label(material: Material, fallback: bool) -> String {
    if fallback && material != Material::Solid {
        format!("{} (unavailable)", material_name(material))
    } else {
        material_name(material).to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaterialPick {
    None,
    Changed,
    Retry,
}

fn material_pick(current: Material, fallback: bool, chosen: Material) -> MaterialPick {
    if chosen != current {
        MaterialPick::Changed
    } else if fallback && current != Material::Solid {
        MaterialPick::Retry
    } else {
        MaterialPick::None
    }
}

fn background_name(mode: BackgroundMode) -> &'static str {
    match mode {
        BackgroundMode::Desktop => "Desktop",
        BackgroundMode::Image => "Image",
        BackgroundMode::None => "None",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    fn accessibility_has_descendant(
        update: &egui::accesskit::TreeUpdate,
        parent: egui::accesskit::NodeId,
        target: egui::accesskit::NodeId,
    ) -> bool {
        let Some((_, node)) = update.nodes.iter().find(|(id, _)| *id == parent) else {
            return false;
        };
        node.children()
            .iter()
            .any(|child| *child == target || accessibility_has_descendant(update, *child, target))
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "illness-overlays-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn default_palette_items(
        query: &str,
        profiles: &[Profile],
        tabs: &[TabInfo],
    ) -> Vec<PaletteItem> {
        let config = Config::default();
        palette_items(query, profiles, tabs, &config.keybindings)
    }

    #[test]
    fn palette_fits_short_and_tall_windows() {
        assert_eq!(
            PALETTE_CHROME_HEIGHT, 123.0,
            "fixed chrome height includes the 12px insets and no implicit spacing"
        );

        let (short_list, short_total) = palette_metrics(40, 405.0);
        assert!(
            short_total <= 405.0,
            "palette {short_total} must fit a 405px viewport"
        );
        assert!(short_list >= PALETTE_ROW_HEIGHT);

        let (tall_list, tall_total) = palette_metrics(40, 600.0);
        assert!((tall_list - 341.0).abs() < 0.01, "eight rows with 3px gaps");
        assert!((tall_total - (123.0 + 341.0)).abs() < 0.01);
        assert!(tall_list > short_list);

        let (empty_list, empty_total) = palette_metrics(0, 600.0);
        assert_eq!(empty_list, 52.0);
        assert_eq!(empty_total, 123.0 + 52.0);

        // 720x480 puts the palette top at 14% and leaves 8px below it.
        let available = 480.0 - 480.0 * 0.14 - 8.0;
        let (_, total) = palette_metrics(40, available);
        assert!(
            total <= available + 0.01,
            "height-capped palette must fit the viewport: {total} > {available}"
        );
    }

    #[test]
    fn palette_keyboard_scroll_reaches_offscreen_rows() {
        let profiles: Vec<Profile> = (0..25)
            .map(|index| Profile {
                name: format!("Profile {index}"),
                ..Default::default()
            })
            .collect();
        let items = default_palette_items("", &profiles, &[]);
        assert!(items.len() > 20, "need enough rows to scroll");

        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let ctx = egui::Context::default();
        // Observe the offset after a single pass instead of mid-animation.
        ctx.all_styles_mut(|style| style.scroll_animation = egui::style::ScrollAnimation::none());

        let mut state = OverlayState {
            kind: OverlayKind::Palette,
            selected: items.len() - 1,
            ..Default::default()
        };
        let mut scroll_y = 0.0;
        for frame in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 480.0))),
                time: Some(frame as f64 * 0.1),
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let (_, offset, _) = palette_list(ui, &items, &tokens, &mut state, 341.0, true);
                scroll_y = offset;
            })
            .drop_without_applying_deltas();
        }

        assert!(
            scroll_y > 0.0,
            "keyboard selection did not scroll the virtualized list: {scroll_y}"
        );
    }

    #[test]
    fn palette_exposes_the_selected_option_as_the_search_active_descendant() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let tokens = Tokens::from_theme(Theme::by_name("Illness Dark"));
        let mut state = OverlayState {
            kind: OverlayKind::Palette,
            ..Default::default()
        };
        let mut config = Config::default();
        let mut actions = Vec::new();
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 480.0))),
                time: Some(0.0),
                ..Default::default()
            },
            |ui| {
                actions = show_palette(ui.ctx(), &mut state, &tokens, &mut config, &[], &[]);
            },
        )
        .drop_without_applying_deltas();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 480.0))),
                time: Some(1.0),
                ..Default::default()
            },
            |ui| {
                actions = show_palette(ui.ctx(), &mut state, &tokens, &mut config, &[], &[]);
            },
        );
        assert!(actions.is_empty());
        let update = output
            .platform_output
            .accesskit_update
            .take()
            .expect("the palette exports an accessibility tree");
        output.textures_delta.clear();

        let (query_id, query) = update
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::TextInput
                    && node.label() == Some("Search commands, profiles, and tabs")
            })
            .unwrap_or_else(|| {
                panic!(
                    "the palette search input has an accessible name; nodes: {:?}",
                    update
                        .nodes
                        .iter()
                        .map(|(id, node)| (id, node.role(), node.label()))
                        .collect::<Vec<_>>()
                )
            });
        let (dialog_id, _) = update
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::Dialog
                    && node.label() == Some("Command Palette")
            })
            .expect("the palette surface is an accessible dialog");
        let (option_id, option) = update
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::ListBoxOption
                    && node.label() == Some("New Tab")
            })
            .expect("the first palette command has an option node");

        assert_eq!(option.is_selected(), Some(true));
        assert_eq!(option.position_in_set(), Some(0));
        assert_eq!(option.description(), Some("Ctrl+Shift+T"));
        assert!(option.supports_action(egui::accesskit::Action::Click));
        let reset = update
            .nodes
            .iter()
            .map(|(_, node)| node)
            .find(|node| {
                node.role() == egui::accesskit::Role::ListBoxOption
                    && node.label() == Some("Reset Terminal")
            })
            .expect("the reset command exports its detail");
        assert_eq!(
            reset.description(),
            Some("Clears leftover keyboard and mouse/focus reports; restart a running app")
        );
        assert_eq!(query.active_descendant(), Some(*option_id));
        assert_ne!(query_id, option_id);
        assert!(
            accessibility_has_descendant(&update, *dialog_id, *query_id),
            "the palette search field must be inside the dialog in the accessibility tree"
        );
        assert!(
            accessibility_has_descendant(&update, *dialog_id, *option_id),
            "palette commands must be inside the dialog in the accessibility tree"
        );
        output.drop_without_applying_deltas();

        let mut enter_actions = Vec::new();
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 480.0))),
                time: Some(1.1),
                events: vec![egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                enter_actions = show_palette(ui.ctx(), &mut state, &tokens, &mut config, &[], &[]);
            },
        )
        .drop_without_applying_deltas();
        assert_eq!(enter_actions, vec![Action::NewTab(None)]);
    }

    #[test]
    fn focused_custom_setting_control_paints_an_accent_ring() {
        let ctx = Context::default();
        let tokens = Tokens::from_theme(Theme::by_name("Illness Dark"));
        let draw_stepper = |ctx: &Context| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                    ..Default::default()
                },
                |ui| {
                    stepper_widget(ui, &tokens, "focus-test", "Font Size", "16 px", |_| false);
                },
            )
        };

        draw_stepper(&ctx).drop_without_applying_deltas();
        let minus_id = Id::unique(("illness_stepper", "focus-test", "minus"));
        ctx.memory_mut(|memory| memory.request_focus(minus_id));
        let output = draw_stepper(&ctx);
        assert!(
            output.shapes.iter().any(|shape| match &shape.shape {
                egui::epaint::Shape::Rect(rect) => {
                    rect.stroke.width == 2.0 && rect.stroke.color == tokens.accent
                }
                _ => false,
            }),
            "keyboard focus must paint the accent ring around the stepper button"
        );
        output.drop_without_applying_deltas();
    }
    #[test]
    fn palette_arrow_down_reaches_offscreen_rows() {
        let profiles: Vec<Profile> = (0..25)
            .map(|index| Profile {
                name: format!("Profile {index}"),
                ..Default::default()
            })
            .collect();
        let items_len = default_palette_items("", &profiles, &[]).len();
        assert!(
            items_len > 20,
            "need enough rows to navigate past the viewport"
        );

        let theme = Theme::by_name("Illness Dark");
        let tokens = Tokens::from_theme(theme);
        let mut config = Config::default();
        let ctx = egui::Context::default();
        let mut state = OverlayState {
            kind: OverlayKind::Palette,
            ..Default::default()
        };

        let target = 22;
        assert!(target < items_len);
        for frame in 0..target {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 480.0))),
                time: Some(frame as f64 * 0.1),
                events: vec![egui::Event::Key {
                    key: Key::ArrowDown,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let actions =
                    show_palette(ui.ctx(), &mut state, &tokens, &mut config, &profiles, &[]);
                assert!(actions.is_empty(), "ArrowDown must not activate a command");
            })
            .drop_without_applying_deltas();
        }

        assert_eq!(state.selected, target);
    }

    #[test]
    fn close_resets_the_palette_and_advances_generation() {
        let mut state = OverlayState {
            kind: OverlayKind::Palette,
            query: "set".to_string(),
            selected: 3,
            ..Default::default()
        };
        let generation = state.palette_generation;

        state.close();

        assert_eq!(state.kind, OverlayKind::None);
        assert!(state.query.is_empty());
        assert_eq!(state.selected, 0);
        assert_eq!(state.palette_generation, generation + 1);
    }

    #[test]
    fn escape_dismisses_close_confirmation() {
        let mut state = OverlayState {
            kind: OverlayKind::ConfirmClose,
            ..Default::default()
        };
        let generation = state.palette_generation;

        assert!(
            handle_escape(&mut state, true),
            "Escape must consume the key"
        );
        assert_eq!(state.kind, OverlayKind::None);
        assert_eq!(state.palette_generation, generation + 1);
    }

    #[test]
    fn close_confirmation_maps_buttons_to_close_or_cancel() {
        assert_eq!(close_confirmation_action(true), Action::ConfirmCloseWindow);
        assert_eq!(close_confirmation_action(false), Action::CancelCloseWindow);
    }

    #[test]
    fn close_confirmation_accepts_enter_and_prefers_escape() {
        assert_eq!(close_confirmation_choice(false, false, true), None);
        assert_eq!(
            close_confirmation_choice(false, true, true),
            Some(true),
            "Enter confirms the destructive choice while the card holds focus"
        );
        assert_eq!(
            close_confirmation_choice(false, true, false),
            None,
            "Enter elsewhere in the app must not confirm the close"
        );
        assert_eq!(close_confirmation_choice(true, false, false), Some(false));
        assert_eq!(
            close_confirmation_choice(true, true, true),
            Some(false),
            "Escape cancels when both keys arrive in one frame"
        );
    }

    #[test]
    fn confirm_card_only_owns_enter_after_it_opens() {
        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut state = OverlayState {
            kind: OverlayKind::ConfirmClose,
            ..Default::default()
        };
        let enter = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };

        // First frame draws the card and requests focus on its primary button.
        let mut actions = vec![];
        ctx.run_ui(enter(), |_| {
            actions = show(
                &ctx,
                &mut state,
                &tokens,
                &mut Config::default(),
                &[],
                &[],
                2,
            );
        })
        .drop_without_applying_deltas();
        assert!(
            matches!(state.kind, OverlayKind::ConfirmClose),
            "the opening frame must not confirm itself"
        );
        assert!(actions.is_empty());

        // The card now holds focus, so Enter confirms.
        ctx.run_ui(enter(), |_| {
            actions = show(
                &ctx,
                &mut state,
                &tokens,
                &mut Config::default(),
                &[],
                &[],
                2,
            );
        })
        .drop_without_applying_deltas();
        assert!(
            actions.contains(&Action::ConfirmCloseWindow),
            "Enter on the focused card confirms: {actions:?}"
        );
        assert!(matches!(state.kind, OverlayKind::None));
    }

    fn key_frame(key: Key, modifiers: Modifiers) -> egui::RawInput {
        egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        }
    }

    fn pointer_frame(pos: Pos2, pressed: bool) -> egui::RawInput {
        egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn clicking_the_terminal_releases_search_field_focus() {
        fn frame(
            ctx: &Context,
            input: egui::RawInput,
            state: &mut OverlayState,
            config: &mut Config,
            tokens: &Tokens,
        ) {
            ctx.run_ui(input, |ui| {
                let grid = ui.allocate_response(ui.available_size(), Sense::click());
                if grid.clicked() {
                    grid.request_focus();
                }
                let _ = show(ctx, state, tokens, config, &[], &[], 0);
            })
            .drop_without_applying_deltas();
        }

        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut config = Config::default();
        let mut state = OverlayState {
            kind: OverlayKind::Search,
            search: "needle".to_owned(),
            ..Default::default()
        };
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
            time: Some(0.0),
            ..Default::default()
        };
        frame(&ctx, input, &mut state, &mut config, &tokens);
        assert!(ctx.text_edit_focused(), "search owns keys when it opens");
        assert!(state.search_keyboard_focused);

        let terminal_point = Pos2::new(100.0, 300.0);
        frame(
            &ctx,
            pointer_frame(terminal_point, true),
            &mut state,
            &mut config,
            &tokens,
        );
        frame(
            &ctx,
            pointer_frame(terminal_point, false),
            &mut state,
            &mut config,
            &tokens,
        );
        frame(
            &ctx,
            egui::RawInput {
                time: Some(0.3),
                ..Default::default()
            },
            &mut state,
            &mut config,
            &tokens,
        );

        assert!(
            !ctx.text_edit_focused(),
            "the terminal click releases search"
        );
        assert!(!state.search_keyboard_focused);
        let original_query = state.search.clone();
        frame(
            &ctx,
            egui::RawInput {
                time: Some(0.4),
                events: vec![egui::Event::Text("x".to_owned())],
                ..Default::default()
            },
            &mut state,
            &mut config,
            &tokens,
        );
        assert_eq!(
            state.search, original_query,
            "typing does not refill search"
        );

        state.open_search();
        frame(
            &ctx,
            egui::RawInput {
                time: Some(0.5),
                ..Default::default()
            },
            &mut state,
            &mut config,
            &tokens,
        );
        assert!(
            ctx.text_edit_focused(),
            "the search shortcut can refocus the bar"
        );
        assert!(state.search_keyboard_focused);
    }

    #[test]
    fn focused_search_controls_keep_keyboard_ownership() {
        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut config = Config::default();
        let mut state = OverlayState {
            kind: OverlayKind::Search,
            search: "needle".to_owned(),
            ..Default::default()
        };
        ctx.run_ui(egui::RawInput::default(), |_| {
            let _ = show(&ctx, &mut state, &tokens, &mut config, &[], &[], 0);
        })
        .drop_without_applying_deltas();

        ctx.memory_mut(|memory| memory.request_focus(Id::unique("illness_search_case")));
        ctx.run_ui(egui::RawInput::default(), |_| {
            let _ = show(&ctx, &mut state, &tokens, &mut config, &[], &[], 0);
        })
        .drop_without_applying_deltas();

        assert!(!ctx.text_edit_focused(), "the toggle is not a text field");
        assert!(
            state.search_keyboard_focused,
            "a focused search toggle still owns the keyboard"
        );
    }

    #[test]
    fn settings_back_button_requests_return_to_terminal() {
        fn frame(
            ctx: &Context,
            input: egui::RawInput,
            tokens: &Tokens,
            theme: &Theme,
            config: &mut Config,
            state: &mut OverlayState,
        ) -> SettingsOutcome {
            let mut outcome = SettingsOutcome::default();
            ctx.run_ui(input, |ui| {
                outcome = show_settings_panel(ui, tokens, theme, config, state, false, false);
            })
            .drop_without_applying_deltas();
            outcome
        }

        let ctx = Context::default();
        let tokens = Tokens::default();
        let theme = Theme::by_name("Illness Dark");
        let mut config = Config::default();
        let mut state = OverlayState::default();
        let first = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 720.0))),
            ..Default::default()
        };
        assert!(!frame(&ctx, first, &tokens, theme, &mut config, &mut state).return_to_terminal);

        let center = ctx
            .read_response(Id::unique("illness_settings_back_to_terminal"))
            .expect("the Settings header return button is registered")
            .rect
            .center();
        assert!(
            !frame(
                &ctx,
                pointer_frame(center, true),
                &tokens,
                theme,
                &mut config,
                &mut state,
            )
            .return_to_terminal
        );
        assert!(
            frame(
                &ctx,
                pointer_frame(center, false),
                &tokens,
                theme,
                &mut config,
                &mut state,
            )
            .return_to_terminal
        );
    }

    #[test]
    fn settings_controls_export_accessible_names_and_states() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let tokens = Tokens::default();
        let theme = Theme::by_name("Illness Dark");
        let mut config = Config {
            copy_on_select: true,
            cursor: CursorKind::Beam,
            ..Default::default()
        };
        let mut state = OverlayState::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 720.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            show_settings_panel(ui, &tokens, theme, &mut config, &mut state, false, false);
        });
        let update = output
            .platform_output
            .accesskit_update
            .take()
            .expect("Settings exports an accessibility tree");

        let find = |label: &str, role| {
            update
                .nodes
                .iter()
                .map(|(_, node)| node)
                .find(|node| node.label() == Some(label) && node.role() == role)
                .unwrap_or_else(|| panic!("missing {role:?} named {label:?}"))
        };

        let copy = find("Copy on Select", egui::accesskit::Role::CheckBox);
        assert_eq!(copy.toggled(), Some(egui::accesskit::Toggled::True));

        let cursor = find("Beam", egui::accesskit::Role::RadioButton);
        assert_eq!(cursor.toggled(), Some(egui::accesskit::Toggled::True));

        assert!(
            find("Decrease Font Size", egui::accesskit::Role::Button)
                .supports_action(egui::accesskit::Action::Click)
        );
        let theme_row = update
            .nodes
            .iter()
            .map(|(_, node)| node)
            .find(|node| {
                node.role() == egui::accesskit::Role::Label && node.value() == Some("Theme")
            })
            .expect("the Theme row is exposed as a label value");
        assert_eq!(
            theme_row.description(),
            Some("Application color palette across windows and tabs")
        );
        find("Theme", egui::accesskit::Role::ComboBox);
        find("Background Opacity", egui::accesskit::Role::Slider);
        find("Copy shortcut", egui::accesskit::Role::TextInput);
        find("Back to terminal", egui::accesskit::Role::Button);

        output.drop_without_applying_deltas();
    }

    /// Draw the card once so its primary button takes focus, and return the
    /// context plus the still-open state.
    fn focused_confirm_card() -> (Context, OverlayState) {
        focused_confirm_card_kind(OverlayKind::ConfirmClose)
    }

    fn focused_confirm_card_kind(kind: OverlayKind) -> (Context, OverlayState) {
        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut state = OverlayState {
            kind,
            ..Default::default()
        };
        let mut actions = vec![];
        ctx.run_ui(egui::RawInput::default(), |_| {
            actions = show(
                &ctx,
                &mut state,
                &tokens,
                &mut Config::default(),
                &[],
                &[],
                2,
            );
        })
        .drop_without_applying_deltas();
        assert!(actions.is_empty(), "opening frame must not act");
        assert_eq!(state.kind, kind);
        (ctx, state)
    }

    fn run_confirm_card(
        ctx: &Context,
        state: &mut OverlayState,
        input: egui::RawInput,
    ) -> Vec<Action> {
        let tokens = Tokens::default();
        let mut actions = vec![];
        ctx.run_ui(input, |_| {
            actions = show(ctx, state, &tokens, &mut Config::default(), &[], &[], 2);
        })
        .drop_without_applying_deltas();
        actions
    }

    #[test]
    fn space_on_the_focused_confirm_button_does_nothing() {
        let (ctx, mut state) = focused_confirm_card();
        let actions = run_confirm_card(&ctx, &mut state, key_frame(Key::Space, Modifiers::NONE));
        assert!(
            actions.is_empty(),
            "Space must not confirm the destructive close: {actions:?}"
        );
        assert!(matches!(state.kind, OverlayKind::ConfirmClose));
    }

    #[test]
    fn modified_enter_does_not_confirm_the_card() {
        let (ctx, mut state) = focused_confirm_card();
        let actions = run_confirm_card(&ctx, &mut state, key_frame(Key::Enter, Modifiers::SHIFT));
        assert!(
            actions.is_empty(),
            "Shift+Enter must not confirm the destructive close: {actions:?}"
        );
        assert!(matches!(state.kind, OverlayKind::ConfirmClose));
    }

    #[test]
    fn real_left_click_confirms_the_card() {
        let (ctx, mut state) = focused_confirm_card();
        let center = ctx
            .read_response(confirm_close_primary_id())
            .expect("the card's primary button is registered")
            .rect
            .center();
        let move_frame = run_confirm_card(
            &ctx,
            &mut state,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(center)],
                ..Default::default()
            },
        );
        assert!(
            move_frame.is_empty(),
            "hover must not confirm: {move_frame:?}"
        );
        let press = run_confirm_card(&ctx, &mut state, pointer_frame(center, true));
        assert!(
            press.is_empty(),
            "a press alone must not confirm: {press:?}"
        );
        let release = run_confirm_card(&ctx, &mut state, pointer_frame(center, false));
        assert!(
            release.contains(&Action::ConfirmCloseWindow),
            "a real primary click confirms: {release:?}"
        );
        assert!(matches!(state.kind, OverlayKind::None));
    }

    #[test]
    fn escape_cancels_the_focused_card() {
        let (ctx, mut state) = focused_confirm_card();
        let actions = run_confirm_card(&ctx, &mut state, key_frame(Key::Escape, Modifiers::NONE));
        assert!(
            actions.contains(&Action::CancelCloseWindow),
            "Escape cancels: {actions:?}"
        );
        assert!(matches!(state.kind, OverlayKind::None));
    }

    #[test]
    fn tab_confirm_card_enter_targets_pending_id() {
        let (ctx, mut state) = focused_confirm_card_kind(OverlayKind::ConfirmCloseTab(41));

        let actions = run_confirm_card(&ctx, &mut state, key_frame(Key::Enter, Modifiers::NONE));

        assert_eq!(actions, vec![Action::ConfirmCloseTab(41)]);
        assert_eq!(state.kind, OverlayKind::ConfirmCloseTab(41));
    }

    #[test]
    fn tab_confirm_card_escape_cancels_pending_id() {
        let (ctx, mut state) = focused_confirm_card_kind(OverlayKind::ConfirmCloseTab(41));

        let actions = run_confirm_card(&ctx, &mut state, key_frame(Key::Escape, Modifiers::NONE));

        assert_eq!(actions, vec![Action::CancelCloseTab(41)]);
        assert_eq!(state.kind, OverlayKind::ConfirmCloseTab(41));
    }

    #[test]
    fn paste_confirm_card_handles_enter_space_escape_and_unfocused_enter() {
        let mut state = OverlayState::default();
        state.open_paste_confirmation(7, "echo one\necho two\necho three\n".to_string());
        assert_eq!(state.kind, OverlayKind::ConfirmPaste);
        assert_eq!(state.pending_paste.as_ref().map(|p| p.line_count), Some(3));

        let ctx = Context::default();
        let mut actions = Vec::new();
        ctx.run_ui(egui::RawInput::default(), |_| {
            actions = show(
                &ctx,
                &mut state,
                &Tokens::default(),
                &mut Config::default(),
                &[],
                &[],
                1,
            );
        })
        .drop_without_applying_deltas();
        assert!(actions.is_empty());

        let space_actions =
            run_confirm_card(&ctx, &mut state, key_frame(Key::Space, Modifiers::NONE));
        assert!(space_actions.is_empty(), "Space must not confirm paste");
        assert_eq!(state.kind, OverlayKind::ConfirmPaste);

        let enter_actions =
            run_confirm_card(&ctx, &mut state, key_frame(Key::Enter, Modifiers::NONE));
        assert_eq!(enter_actions, vec![Action::ConfirmPaste]);
        assert!(
            state.pending_paste.is_some(),
            "app consumes pending paste after validating active tab"
        );

        let escape_actions =
            run_confirm_card(&ctx, &mut state, key_frame(Key::Escape, Modifiers::NONE));
        assert!(escape_actions.is_empty());
        assert_eq!(state.kind, OverlayKind::None);
        assert!(state.pending_paste.is_none());

        state.open_paste_confirmation(7, "echo a\necho b".to_string());
        let unfocused_ctx = Context::default();
        let unfocused_actions = run_confirm_card(
            &unfocused_ctx,
            &mut state,
            key_frame(Key::Enter, Modifiers::NONE),
        );
        assert!(
            unfocused_actions.is_empty(),
            "unfocused Enter must not confirm paste"
        );
    }

    #[test]
    fn paste_preview_sanitizes_controls_and_limits_lines() {
        let text = "line1\x1b[31m\nline2\x03\nline3\nline4\nline5\nline6\nline7";
        let (lines, hidden) = paste_preview_lines(text);
        assert_eq!(lines.len(), 5);
        assert_eq!(hidden, 2);
        assert_eq!(lines[0], "line1^[[31m");
        assert_eq!(lines[1], "line2^C");
    }

    #[test]
    fn tab_confirm_card_pointer_confirms_pending_id() {
        let (ctx, mut state) = focused_confirm_card_kind(OverlayKind::ConfirmCloseTab(41));
        let center = ctx
            .read_response(confirm_close_primary_id())
            .expect("the tab card's primary button is registered")
            .rect
            .center();
        let hover = run_confirm_card(
            &ctx,
            &mut state,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(center)],
                ..Default::default()
            },
        );
        assert!(hover.is_empty(), "hover must not confirm: {hover:?}");
        let press = run_confirm_card(&ctx, &mut state, pointer_frame(center, true));
        assert!(press.is_empty(), "press must not confirm: {press:?}");

        let release = run_confirm_card(&ctx, &mut state, pointer_frame(center, false));

        assert_eq!(release, vec![Action::ConfirmCloseTab(41)]);
        assert_eq!(state.kind, OverlayKind::ConfirmCloseTab(41));
    }

    #[test]
    fn tab_confirm_card_accesskit_click_targets_pending_id() {
        let (ctx, mut state) = focused_confirm_card_kind(OverlayKind::ConfirmCloseTab(41));
        let input = egui::RawInput {
            events: vec![egui::Event::AccessKitActionRequest(
                egui::accesskit::ActionRequest {
                    action: egui::accesskit::Action::Click,
                    target_tree: egui::accesskit::TreeId::ROOT,
                    target_node: confirm_close_primary_id().accesskit_id(),
                    data: None,
                },
            )],
            ..Default::default()
        };

        let actions = run_confirm_card(&ctx, &mut state, input);

        assert_eq!(actions, vec![Action::ConfirmCloseTab(41)]);
        assert_eq!(state.kind, OverlayKind::ConfirmCloseTab(41));
    }

    #[test]
    fn tab_confirm_card_exports_native_button_nodes() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let tokens = Tokens::default();
        let mut state = OverlayState {
            kind: OverlayKind::ConfirmCloseTab(41),
            ..Default::default()
        };
        ctx.run_ui(egui::RawInput::default(), |_| {
            show(
                &ctx,
                &mut state,
                &tokens,
                &mut Config::default(),
                &[],
                &[],
                2,
            );
        })
        .drop_without_applying_deltas();
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(1.0),
                ..Default::default()
            },
            |_| {
                show(
                    &ctx,
                    &mut state,
                    &tokens,
                    &mut Config::default(),
                    &[],
                    &[],
                    2,
                );
            },
        );
        let update = output
            .platform_output
            .accesskit_update
            .take()
            .expect("an enabled accessibility tree");
        output.textures_delta.clear();

        let (primary_id, primary) = update
            .nodes
            .iter()
            .find(|(id, _)| *id == confirm_close_primary_id().accesskit_id())
            .expect("the primary confirmation node");
        assert_eq!(primary.role(), egui::accesskit::Role::Button);
        assert_eq!(primary.label(), Some("Close Tab"));
        assert!(primary.supports_action(egui::accesskit::Action::Click));
        let (dialog_id, dialog) = update
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::Dialog && node.label() == Some("Close tab?")
            })
            .expect("the confirmation surface is an accessible dialog");
        assert_eq!(
            dialog.description(),
            Some("This tab has a running session. Closing it ends that session.")
        );
        let (cancel_id, cancel) = update
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Cancel"))
            .expect("the cancellation node");
        assert_eq!(cancel.role(), egui::accesskit::Role::Button);
        assert!(cancel.supports_action(egui::accesskit::Action::Click));
        assert!(
            accessibility_has_descendant(&update, *dialog_id, *primary_id),
            "the destructive choice must be inside the dialog in the accessibility tree"
        );
        assert!(
            accessibility_has_descendant(&update, *dialog_id, *cancel_id),
            "the cancellation choice must be inside the dialog in the accessibility tree"
        );
    }

    #[test]
    fn tab_confirm_card_backdrop_clears_pending_id_without_an_action() {
        let (ctx, mut state) = focused_confirm_card_kind(OverlayKind::ConfirmCloseTab(41));
        let outside = ctx.content_rect().left_top() + Vec2::splat(1.0);
        let hover = run_confirm_card(
            &ctx,
            &mut state,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(outside)],
                ..Default::default()
            },
        );
        assert!(hover.is_empty(), "backdrop hover must not act: {hover:?}");
        let press = run_confirm_card(&ctx, &mut state, pointer_frame(outside, true));
        assert!(press.is_empty(), "backdrop press must not act: {press:?}");

        let release = run_confirm_card(&ctx, &mut state, pointer_frame(outside, false));

        assert!(
            release.is_empty(),
            "backdrop dismissal must not confirm or close anything else: {release:?}"
        );
        assert_eq!(state.kind, OverlayKind::None);
    }

    #[test]
    fn tab_confirm_card_renders_tab_wording() {
        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut state = OverlayState {
            kind: OverlayKind::ConfirmCloseTab(41),
            ..Default::default()
        };
        ctx.run_ui(egui::RawInput::default(), |_| {
            show(
                &ctx,
                &mut state,
                &tokens,
                &mut Config::default(),
                &[],
                &[],
                2,
            );
        })
        .drop_without_applying_deltas();
        let output = ctx.run_ui(
            egui::RawInput {
                time: Some(1.0),
                ..Default::default()
            },
            |_| {
                show(
                    &ctx,
                    &mut state,
                    &tokens,
                    &mut Config::default(),
                    &[],
                    &[],
                    2,
                );
            },
        );
        fn collect_text(shape: &egui::Shape, text: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text_shape) => {
                    text.push(text_shape.galley.job.text.clone());
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, text);
                    }
                }
                _ => {}
            }
        }

        let mut text_shapes = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut text_shapes);
        }
        let rendered = text_shapes.join("\n");
        output.drop_without_applying_deltas();

        assert!(
            rendered.contains("Close tab?"),
            "tab title is missing from real card output: {rendered:?}"
        );
        assert!(
            rendered.contains("Close Tab"),
            "tab action is missing from real card output: {rendered:?}"
        );
        assert!(!rendered.contains("Close window?"));
        assert!(!rendered.contains("Close Window"));
    }

    #[test]
    fn stray_enter_does_not_confirm_an_unfocused_card() {
        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut state = OverlayState {
            kind: OverlayKind::ConfirmClose,
            anim_kind: OverlayKind::ConfirmClose,
            ..Default::default()
        };
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut actions = vec![];
        ctx.run_ui(input, |_| {
            actions = show(
                &ctx,
                &mut state,
                &tokens,
                &mut Config::default(),
                &[],
                &[],
                2,
            );
        })
        .drop_without_applying_deltas();
        assert!(
            actions.is_empty(),
            "unfocused card ignores Enter: {actions:?}"
        );
        assert!(matches!(state.kind, OverlayKind::ConfirmClose));
    }

    #[test]
    fn close_confirmation_message_is_pluralized() {
        assert_eq!(
            close_confirmation_message(1),
            "1 tab is open. Closing the window ends the session."
        );
        assert_eq!(
            close_confirmation_message(2),
            "2 tabs are open. Closing the window ends every session."
        );
        assert!(
            close_confirmation_message(1).contains("1 tab "),
            "a lone tab must not read 1 tabs"
        );
    }

    #[test]
    fn close_card_height_follows_the_laid_out_text() {
        let small = confirm_close_card_height(18.0, 14.0);
        let zoomed = confirm_close_card_height(27.0, 21.0);
        assert_eq!(small, 52.0 + 18.0 + 10.0 + 14.0 + 24.0 + 34.0);
        assert!(
            zoomed > small,
            "the card must grow with the measured text, not stay 176 px"
        );
        let wrapped = confirm_close_card_height(18.0, 28.0);
        assert!(wrapped > small);
    }

    #[test]
    fn enter_uses_the_query_edited_in_the_same_frame() {
        // The pre-edit list used for sizing starts with New Tab.
        let mut items = default_palette_items("", &[], &[]);
        assert!(matches!(items[0].command, Command::NewTab(_)));

        // A same-frame keystroke changes the query and show_palette rebuilds
        // `items`; Enter then resolves against that fresh list, whose first
        // item is Settings.
        items = default_palette_items("settings", &[], &[]);
        assert!(
            matches!(
                items.first().map(|item| &item.command),
                Some(Command::Settings)
            ),
            "Enter must use the edited query, not the stale sizing list"
        );
    }

    #[test]
    fn replacing_a_toast_restarts_its_deadline() {
        let mut state = OverlayState::default();

        state.set_toast("first");
        state.toast_deadline = Some(3.0);
        state.set_toast("second");
        assert_eq!(state.toast.as_deref(), Some("second"));
        assert_eq!(
            state.toast_deadline, None,
            "a replacement must not inherit the old expiry"
        );
    }

    #[test]
    fn about_card_metrics_stay_compact_and_keep_the_text_column() {
        // Logo: capped at 44px on wide cards, still shrinking on narrow ones.
        assert_eq!(about_logo_size(420.0), ABOUT_LOGO_MAX);
        assert!((about_logo_size(200.0) - 44.0).abs() < 0.01);
        assert!((about_logo_size(100.0) - 28.0).abs() < 0.01);
        assert_eq!(about_logo_size(0.0), ABOUT_LOGO_MIN);
        for width in [0.0, 40.0, 120.0, 240.0, 720.0] {
            let logo = about_logo_size(width);
            assert!(
                (ABOUT_LOGO_MIN..=ABOUT_LOGO_MAX).contains(&logo),
                "logo {logo} out of range at {width}"
            );
        }

        // Action strip: one shared width, floored at the historic 96px.
        assert_eq!(about_button_width(&[]), ABOUT_BUTTON_MIN_WIDTH);
        assert_eq!(about_button_width(&[20.0, 30.0]), 96.0);
        assert!((about_button_width(&[90.0, 40.0]) - 114.0).abs() < 0.01);
        assert_eq!(
            about_button_width(&[40.0, 90.0]),
            about_button_width(&[90.0, 40.0])
        );
    }

    #[test]
    fn material_label_flags_a_fallback_but_not_solid() {
        assert_eq!(material_label(Material::Mica, false), "Mica");
        assert_eq!(material_label(Material::Acrylic, false), "Acrylic");
        assert_eq!(material_label(Material::Mica, true), "Mica (unavailable)");
        assert_eq!(
            material_label(Material::Acrylic, true),
            "Acrylic (unavailable)"
        );
        assert_eq!(material_label(Material::Solid, true), "Solid");
    }

    #[test]
    fn material_pick_retries_the_unavailable_request_and_accepts_solid() {
        assert_eq!(
            material_pick(Material::Mica, true, Material::Solid),
            MaterialPick::Changed
        );
        assert_eq!(
            material_pick(Material::Mica, true, Material::Mica),
            MaterialPick::Retry
        );
        assert_eq!(
            material_pick(Material::Acrylic, true, Material::Acrylic),
            MaterialPick::Retry
        );
        assert_eq!(
            material_pick(Material::Mica, false, Material::Mica),
            MaterialPick::None
        );
        assert_eq!(
            material_pick(Material::Mica, false, Material::Acrylic),
            MaterialPick::Changed
        );
    }

    #[test]
    fn background_controls_require_a_translucent_material() {
        assert!(background_controls_enabled(Material::Mica));
        assert!(background_controls_enabled(Material::Acrylic));
        assert!(!background_controls_enabled(Material::Solid));
    }

    #[test]
    fn opacity_requires_a_painted_backdrop_or_the_acrylic_accent() {
        assert!(!background_opacity_enabled(
            Material::Mica,
            BackgroundMode::None,
            false
        ));
        assert!(background_opacity_enabled(
            Material::Mica,
            BackgroundMode::Desktop,
            false
        ));
        assert!(!background_opacity_enabled(
            Material::Mica,
            BackgroundMode::Image,
            false
        ));
        assert!(background_opacity_enabled(
            Material::Mica,
            BackgroundMode::Image,
            true
        ));
        for mode in [
            BackgroundMode::Desktop,
            BackgroundMode::Image,
            BackgroundMode::None,
        ] {
            assert!(background_opacity_enabled(Material::Acrylic, mode, false));
            assert!(background_opacity_enabled(Material::Acrylic, mode, true));
        }
        assert!(!background_opacity_enabled(
            Material::Solid,
            BackgroundMode::Desktop,
            true
        ));
        assert!(!background_opacity_enabled(
            Material::Solid,
            BackgroundMode::None,
            false
        ));
    }

    #[test]
    fn imported_backgrounds_get_unique_names_and_replacements_are_cleaned_up() {
        let dir = temp_dir();
        let invalid = dir.join("invalid.png");
        std::fs::write(&invalid, b"not a real png").expect("write invalid source");
        let backgrounds = dir.join("backgrounds");
        assert!(
            import_background_into(&invalid, &backgrounds).is_err(),
            "non-image bytes must be rejected"
        );

        let source = dir.join("wall.png");
        image::RgbaImage::new(1, 1)
            .save_with_format(&source, image::ImageFormat::Png)
            .expect("write source png");

        let first = import_background_into(&source, &backgrounds).expect("first import");
        let second = import_background_into(&source, &backgrounds).expect("second import");
        assert_ne!(first, second);
        assert!(first.is_file());
        assert!(second.is_file());
        assert!(source.is_file(), "the source image must be untouched");

        assert!(remove_imported_background_in(&first, &second, &backgrounds));
        assert!(!first.exists(), "replaced import should be removed");
        assert!(second.exists(), "the replacement must survive");

        let outside = dir.join("outside.png");
        std::fs::write(&outside, b"x").expect("write outside");
        assert!(!remove_imported_background_in(
            &outside,
            &second,
            &backgrounds
        ));
        assert!(outside.exists(), "files outside the import dir are kept");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fuzzy_order() {
        let settings = fuzzy_score("set", "Settings").expect("Settings matches");
        let reset = fuzzy_score("set", "Reset terminal").expect("Reset terminal matches");
        assert!(
            settings > reset,
            "Settings ({settings}) should outrank Reset terminal ({reset})"
        );
    }

    #[test]
    fn fuzzy_case() {
        assert_eq!(
            fuzzy_score("SET", "Settings"),
            fuzzy_score("set", "Settings")
        );
        assert!(fuzzy_score("zz", "Settings").is_none());
        assert!(fuzzy_score("sz", "Settings").is_none());
    }

    #[test]
    fn palette_filters_settings_first() {
        let items = default_palette_items("set", &[], &[]);
        assert_eq!(
            items.first().map(|item| item.label.as_str()),
            Some("Settings")
        );
    }

    #[test]
    fn palette_offers_reset_terminal_next_to_the_other_terminal_commands() {
        let items = default_palette_items("", &[], &[]);
        let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        let reset = labels
            .iter()
            .position(|label| *label == "Reset Terminal")
            .expect("palette must offer Reset Terminal");
        assert_eq!(items[reset].shortcut, None);
        assert_eq!(
            items[reset].detail.as_deref(),
            Some("Clears leftover keyboard and mouse/focus reports; restart a running app"),
            "the detail explains what the command does without looking like a shortcut"
        );
        assert!(matches!(items[reset].command, Command::ResetTerminal));
        assert_eq!(labels.get(reset + 1), Some(&"Settings"));
        assert!(
            reset >= 3,
            "reset stays with the terminal commands after Copy/Paste/Find"
        );

        let filtered = default_palette_items("reset term", &[], &[]);
        assert_eq!(
            filtered.first().map(|item| item.label.as_str()),
            Some("Reset Terminal")
        );
    }

    #[test]
    fn palette_profile_commands_only_use_the_supplied_profiles() {
        let profiles = vec![
            Profile {
                name: "WSL Debian".to_string(),
                program: "wsl.exe".to_string(),
                ..Default::default()
            },
            Profile {
                name: "Custom Shell".to_string(),
                program: "custom.exe".to_string(),
                ..Default::default()
            },
        ];
        let items = default_palette_items("", &profiles, &[]);
        let profile_items: Vec<_> = items
            .iter()
            .filter(|item| matches!(&item.command, Command::NewTab(Some(_))))
            .collect();

        assert_eq!(
            profile_items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            ["New WSL Debian tab", "New Custom Shell tab"]
        );
        assert!(matches!(
            &profile_items[0].command,
            Command::NewTab(Some(name)) if name == "WSL Debian"
        ));
        assert!(matches!(
            &profile_items[1].command,
            Command::NewTab(Some(name)) if name == "Custom Shell"
        ));

        let without_profiles = default_palette_items("", &[], &[]);
        assert!(!without_profiles.iter().any(|item| {
            matches!(
                &item.command,
                Command::NewTab(Some(name))
                    if name == "PowerShell" || name == "Command Prompt"
            )
        }));
    }

    #[test]
    fn palette_and_settings_shortcut_hints_use_configured_bindings() {
        let mut bindings = Config::default().keybindings;
        bindings.insert("new-tab".to_string(), "alt+n".to_string());
        bindings.insert("copy".to_string(), String::new());
        bindings.remove("paste");
        bindings.insert("search".to_string(), "Ctrl+Alt+F".to_string());

        let items = palette_items("", &[], &[], &bindings);
        let shortcut = |label: &str| {
            items
                .iter()
                .find(|item| item.label == label)
                .expect("palette command exists")
                .shortcut
                .as_deref()
        };
        assert_eq!(shortcut("New Tab"), Some("Alt+N"));
        assert_eq!(
            shortcut("Copy"),
            None,
            "empty bindings have no shortcut hint"
        );
        assert_eq!(shortcut("Paste"), None, "missing bindings have no hint");
        assert_eq!(shortcut("Find"), Some("Ctrl+Alt+F"));
        assert_eq!(shortcut("Settings"), Some("Ctrl+,"));

        let configured_settings = shortcut_hint(&bindings, "settings");
        assert_eq!(
            settings_back_tooltip(configured_settings.as_deref()),
            "Return to terminal (Ctrl+,)"
        );

        bindings.remove("settings");
        let disabled_settings = shortcut_hint(&bindings, "settings");
        assert_eq!(disabled_settings, None);
        assert_eq!(
            settings_back_tooltip(disabled_settings.as_deref()),
            "Return to terminal"
        );
    }

    #[test]
    fn palette_nav() {
        let mut selected = 0;
        selected = move_selection(selected, 1, 5);
        selected = move_selection(selected, 1, 5);
        selected = move_selection(selected, -1, 5);
        assert_eq!(selected, 1);
        assert_eq!(move_selection(0, -1, 3), 2);
        assert_eq!(move_selection(7, 1, 3), 0);
        assert_eq!(move_selection(0, 1, 0), 0);
    }

    #[test]
    fn settings_clamp() {
        assert_eq!(clamp_font_size(2.0), 8.0);
        assert_eq!(clamp_font_size(200.0), 40.0);
        assert_eq!(clamp_line_height(0.5), 1.0);
        assert_eq!(clamp_line_height(3.0), 2.0);
        assert_eq!(clamp_scrollback(0), 1_000);
        assert_eq!(clamp_scrollback(999_999), 200_000);
        assert_eq!(clamp_padding(-4.0), 0.0);
        assert_eq!(clamp_padding(80.0), 32.0);
    }

    #[test]
    fn elide_path_keeps_the_start_and_file_name() {
        assert_eq!(elide_path("cmd.exe", 12), "cmd.exe");
        assert_eq!(elide_path("anything", 0), "");
        assert_eq!(elide_path("anything", 1), "…");

        let long = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let short = elide_path(long, 20);
        assert_eq!(short.chars().count(), 20);
        assert!(short.starts_with(r"C:\Program"));
        assert!(short.ends_with("pwsh.exe"));
        assert!(short.contains('…'));

        let unicode = "C:\\CLI\\Документы\\shell.exe";
        assert_eq!(elide_path(unicode, 16).chars().count(), 16);
    }

    #[test]
    fn theme_selection_updates_config() {
        let mut config = Config::default();
        assert!(select_theme(&mut config, "Light"));
        assert_eq!(config.theme, "Light");
        assert!(Theme::by_name(&config.theme).is_light());

        assert!(!select_theme(&mut config, "Light"));
        assert!(select_theme(&mut config, "nord"));
        assert_eq!(config.theme, "Nord");
    }

    #[test]
    fn new_profile_names_do_not_collide() {
        assert_eq!(unique_profile_name(&[]), "New Profile");
        let existing = vec![Profile {
            name: "new profile".to_string(),
            program: "pwsh.exe".to_string(),
            args: Vec::new(),
            accent: Rgb::new(0x7e, 0xe7, 0x87),
        }];
        assert_eq!(unique_profile_name(&existing), "New Profile 2");
    }

    fn replacement_input(text: &str) -> egui::RawInput {
        egui::RawInput {
            events: vec![
                egui::Event::Key {
                    key: Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND,
                },
                egui::Event::Paste(text.to_string()),
            ],
            ..Default::default()
        }
    }

    fn run_keybindings_frame(
        ctx: &Context,
        config: &mut Config,
        state: &mut OverlayState,
        input: egui::RawInput,
    ) -> bool {
        let tokens = Tokens::default();
        let mut changed = false;
        ctx.run_ui(input, |ui| {
            changed = keybindings_section(ui, &tokens, config, state);
        })
        .drop_without_applying_deltas();
        changed
    }

    fn run_profiles_frame(
        ctx: &Context,
        config: &mut Config,
        state: &mut OverlayState,
        input: egui::RawInput,
    ) -> bool {
        let tokens = Tokens::default();
        let mut changed = false;
        ctx.run_ui(input, |ui| {
            changed = profiles_section(ui, &tokens, config, state);
        })
        .drop_without_applying_deltas();
        changed
    }

    #[test]
    fn profile_args_edit() {
        let ctx = Context::default();
        let mut config = Config {
            profiles: vec![
                Profile {
                    name: "First".to_string(),
                    args: vec!["leave-this-alone".to_string()],
                    ..Default::default()
                },
                Profile {
                    name: "Second".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut state = OverlayState::default();
        run_profiles_frame(&ctx, &mut config, &mut state, egui::RawInput::default());

        let args_id = Id::unique(("illness_profile_args", 1_usize));
        ctx.memory_mut(|memory| memory.request_focus(args_id));
        let changed = run_profiles_frame(
            &ctx,
            &mut config,
            &mut state,
            replacement_input("-NoLogo\r\nargument with spaces\r\n  leading and trailing spaces  "),
        );
        let expected = [
            "-NoLogo".to_string(),
            "argument with spaces".to_string(),
            "  leading and trailing spaces  ".to_string(),
        ];
        assert!(changed, "the real multiline editor accepts pasted lines");
        assert_eq!(config.profiles[1].args, expected);
        assert_eq!(
            config.profiles[0].args,
            ["leave-this-alone"],
            "editing the selected profile cannot mutate its neighbor"
        );

        assert!(
            !run_profiles_frame(&ctx, &mut config, &mut state, egui::RawInput::default(),),
            "reopening the committed text is not another edit"
        );
        assert_eq!(config.profiles[1].args, expected);

        let dir = temp_dir();
        let path = dir.join("config.toml");
        config
            .save_to(&path)
            .expect("save edited profile arguments");
        let loaded = Config::try_load_from(&path).expect("reload edited profile arguments");
        assert_eq!(loaded.profiles[1].args, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn binding_edit() {
        let ctx = Context::default();
        let mut config = Config::default();
        let mut state = OverlayState::default();
        run_keybindings_frame(&ctx, &mut config, &mut state, egui::RawInput::default());
        let copy_id = Id::unique(("illness_binding_edit", "copy"));
        ctx.memory_mut(|memory| memory.request_focus(copy_id));

        assert!(run_keybindings_frame(
            &ctx,
            &mut config,
            &mut state,
            replacement_input("Ctrl+Alt+C"),
        ));
        assert_eq!(
            config.keybindings.get("copy").map(String::as_str),
            Some("ctrl+alt+c")
        );
        assert_eq!(
            config.keybindings.get("paste").map(String::as_str),
            Some("ctrl+shift+v"),
            "the selected row owns the edit"
        );
        assert_eq!(
            state.binding_edit,
            Some(("copy".to_string(), "Ctrl+Alt+C".to_string()))
        );

        ctx.memory_mut(|memory| memory.surrender_focus(copy_id));
        assert!(!run_keybindings_frame(
            &ctx,
            &mut config,
            &mut state,
            egui::RawInput::default(),
        ));
        assert_eq!(state.binding_edit, None);
        assert_eq!(
            config.keybindings.get("copy").map(String::as_str),
            Some("ctrl+alt+c")
        );
    }

    #[test]
    fn invalid_binding_edit_preserves_saved_chord_on_blur() {
        let ctx = Context::default();
        let mut config = Config::default();
        let saved = config.clone();
        let mut state = OverlayState::default();
        run_keybindings_frame(&ctx, &mut config, &mut state, egui::RawInput::default());
        let copy_id = Id::unique(("illness_binding_edit", "copy"));
        ctx.memory_mut(|memory| memory.request_focus(copy_id));

        assert!(!run_keybindings_frame(
            &ctx,
            &mut config,
            &mut state,
            replacement_input("ctrl+wat"),
        ));
        assert_eq!(config, saved);
        ctx.memory_mut(|memory| memory.surrender_focus(copy_id));
        assert!(!run_keybindings_frame(
            &ctx,
            &mut config,
            &mut state,
            egui::RawInput::default(),
        ));
        assert_eq!(config, saved, "blur cannot commit an invalid chord");
        assert!(
            state
                .toast
                .as_deref()
                .is_some_and(|toast| toast.contains("Invalid shortcut for Copy")),
            "the real parser's validation error reaches the user"
        );
        assert_eq!(state.binding_edit, None);
    }

    #[test]
    fn case_toggle_once() {
        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut state = OverlayState {
            kind: OverlayKind::Search,
            search: "Needle".to_string(),
            ..OverlayState::default()
        };
        ctx.run_ui(egui::RawInput::default(), |_| {
            show_search(&ctx, &mut state, &tokens, false);
        })
        .drop_without_applying_deltas();

        let center = ctx
            .read_response(Id::unique("illness_search_case"))
            .expect("the case toggle is registered")
            .rect
            .center();
        ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(center)],
                ..Default::default()
            },
            |_| {
                show_search(&ctx, &mut state, &tokens, false);
            },
        )
        .drop_without_applying_deltas();
        ctx.run_ui(pointer_frame(center, true), |_| {
            show_search(&ctx, &mut state, &tokens, false);
        })
        .drop_without_applying_deltas();
        let mut actions = Vec::new();
        ctx.run_ui(pointer_frame(center, false), |_| {
            actions = show_search(&ctx, &mut state, &tokens, false);
        })
        .drop_without_applying_deltas();

        assert!(state.case_sensitive);
        assert_eq!(
            actions,
            vec![Action::Search(SearchRequest {
                query: "Needle".to_string(),
                forward: true,
                case_sensitive: true,
                regex: false,
            })]
        );
    }

    #[test]
    fn regex_toggle() {
        let ctx = Context::default();
        let tokens = Tokens::default();
        let mut state = OverlayState {
            kind: OverlayKind::Search,
            search: "[".to_string(),
            ..OverlayState::default()
        };
        ctx.run_ui(egui::RawInput::default(), |_| {
            show_search(&ctx, &mut state, &tokens, false);
        })
        .drop_without_applying_deltas();

        let center = ctx
            .read_response(Id::unique("illness_search_regex"))
            .expect("the regex toggle is registered")
            .rect
            .center();
        ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(center)],
                ..Default::default()
            },
            |_| {
                show_search(&ctx, &mut state, &tokens, false);
            },
        )
        .drop_without_applying_deltas();
        ctx.run_ui(pointer_frame(center, true), |_| {
            show_search(&ctx, &mut state, &tokens, false);
        })
        .drop_without_applying_deltas();
        let mut actions = Vec::new();
        ctx.run_ui(pointer_frame(center, false), |_| {
            actions = show_search(&ctx, &mut state, &tokens, false);
        })
        .drop_without_applying_deltas();

        assert!(state.regex);
        assert_eq!(
            actions,
            vec![Action::Search(SearchRequest {
                query: "[".to_string(),
                forward: true,
                case_sensitive: false,
                regex: true,
            })]
        );
        state.close();
        assert!(state.regex, "reopening search retains the match mode");
        assert!(search_request(&state, true).regex);
    }

    #[test]
    fn search_enter() {
        let state = OverlayState {
            search: "needle".to_string(),
            case_sensitive: true,
            regex: true,
            ..OverlayState::default()
        };

        assert_eq!(
            search_on_enter(&state, true, false),
            Some(SearchRequest {
                query: "needle".to_string(),
                forward: true,
                case_sensitive: true,
                regex: true,
            })
        );
        assert_eq!(
            search_on_enter(&state, true, true).map(|request| request.forward),
            Some(false)
        );
        assert_eq!(search_on_enter(&state, false, false), None);
    }

    #[test]
    fn escape_closes() {
        let mut state = OverlayState {
            kind: OverlayKind::Palette,
            ..OverlayState::default()
        };

        assert!(!handle_escape(&mut state, false));
        assert_eq!(state.kind, OverlayKind::Palette);
        assert!(handle_escape(&mut state, true));
        assert_eq!(state.kind, OverlayKind::None);
    }

    /// Sum of the per-channel differences between two colours.
    fn color_delta(a: Color32, b: Color32) -> u32 {
        a.to_array()
            .iter()
            .zip(b.to_array())
            .map(|(left, right)| u32::from(left.abs_diff(right)))
            .sum()
    }

    #[test]
    fn selected_segment_differs_from_the_card() {
        let tokens = Tokens::default();
        let delta = color_delta(pill_fill(&tokens), tokens.bg_elev);
        assert!(
            delta > 6,
            "selected pill must not equal the card fill, delta {delta}"
        );
    }

    #[test]
    fn combo_border_has_contrast() {
        for theme in Theme::all() {
            let tokens = Tokens::from_theme(theme);
            let track = color_delta(tokens.border, tokens.bg_sunken);
            let combo = color_delta(combo_stroke(&tokens), combo_fill(&tokens));
            assert!(
                combo >= track,
                "{}: combo border delta {combo} must beat the track border {track}",
                theme.name
            );
            assert_ne!(
                combo_stroke(&tokens),
                tokens.border,
                "{}: combo stroke must be stronger than the faint border",
                theme.name
            );
        }
    }

    #[test]
    fn profile_row_inset_matches_the_name() {
        let tokens = Tokens::default();
        assert_eq!(profile_row_inset(&tokens), PROFILE_DOT_SIZE + tokens.gap_sm);
        assert!(
            profile_row_inset(&tokens) > 0.0,
            "the program field cannot start at the card edge"
        );
    }

    #[test]
    fn profile_field_pads_and_shares_the_name_column() {
        let tokens = Tokens::default();
        for ppp in [1.0, 1.25, 1.5, 2.0, 3.0] {
            let margin = profile_field_margin(ppp);
            assert_eq!(
                margin.left, margin.right,
                "program text must be inset the same on both sides at {ppp} ppp"
            );
            assert!(
                profile_field_text_inset(ppp) >= 8.0,
                "program text inset {} pt is too tight at {ppp} ppp",
                profile_field_text_inset(ppp)
            );
            assert_eq!(
                profile_field_origin(&tokens),
                PROFILE_DOT_SIZE + tokens.gap_sm,
                "program field must start on the profile name's column at {ppp} ppp"
            );
        }
    }

    #[test]
    fn profile_arguments_have_snapped_vertical_insets() {
        for ppp in [1.0, 1.25, 1.5, 2.0, 3.0] {
            let margin = profile_args_field_margin(ppp);
            assert_eq!(
                margin.top, margin.bottom,
                "argument lines need symmetric vertical padding at {ppp} ppp"
            );
            assert!(margin.top >= 4, "vertical inset is too small at {ppp} ppp");
            let horizontal = profile_field_margin(ppp);
            assert_eq!(margin.left, horizontal.left);
            assert_eq!(margin.right, horizontal.right);
        }
        assert_eq!(profile_args_alignment(""), Align2::LEFT_CENTER);
        assert_eq!(profile_args_alignment("one argument"), Align2::LEFT_CENTER);
        assert_eq!(profile_args_alignment("first\nsecond"), Align2::LEFT_TOP);
    }

    #[test]
    fn profile_argument_placeholder_centers_and_multiple_lines_start_inset() {
        fn layout(text: &str) -> (Rect, Pos2, Vec2) {
            let ctx = Context::default();
            let tokens = Tokens::default();
            let mut text = text.to_owned();
            let mut result = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 120.0))),
                    ..Default::default()
                },
                |ui| {
                    ui.set_width(380.0);
                    let alignment = profile_args_alignment(&text);
                    let edit = TextEdit::multiline(&mut text)
                        .hint_text("Arguments, one per line")
                        .desired_width(360.0)
                        .desired_rows(2)
                        .align(alignment)
                        .font(design::snapped_mono_font(ui, 11.5))
                        .frame(profile_args_field_frame(
                            &tokens,
                            ui.ctx().pixels_per_point(),
                        ))
                        .show(ui);
                    result = Some((edit.response.rect, edit.galley_pos, edit.galley.size()));
                },
            );
            output.textures_delta.clear();
            result.expect("argument TextEdit was rendered")
        }

        let (placeholder_rect, placeholder_pos, placeholder_size) = layout("");
        let placeholder_center = placeholder_pos.y + placeholder_size.y * 0.5;
        assert!(
            (placeholder_center - placeholder_rect.center().y).abs() <= 1.0,
            "placeholder center {placeholder_center} should match field center {}",
            placeholder_rect.center().y
        );

        let (multiline_rect, multiline_pos, multiline_size) = layout("first\nsecond");
        let top_inset = multiline_pos.y - multiline_rect.top();
        assert!(
            top_inset >= f32::from(profile_args_field_margin(1.0).top),
            "multiple lines must start below the snapped top inset: {top_inset}"
        );
        assert!(
            multiline_size.y > placeholder_size.y,
            "real multiple lines must retain their full height"
        );
    }

    #[test]
    fn painted_single_line_label_uses_the_font_row_height() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 80.0))),
            ..Default::default()
        };
        let font = FontId::proportional(12.5);
        let mut output = ctx.run_ui(input, |ui| {
            paint_single_line(
                ui,
                ui.painter(),
                4.0,
                20.0,
                "New Tab",
                font.clone(),
                Color32::WHITE,
            );
        });
        let row_height = ctx.fonts_mut(|fonts| fonts.row_height(&font));
        let painted_height = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.size().y),
                _ => None,
            });
        output.textures_delta.clear();
        assert_eq!(painted_height, Some(row_height));
    }
}
