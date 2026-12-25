//! Widgets in the style of the phone app. Every interactive one is reachable by keyboard, shows its focus
//! and carries an AccessKit label.

use super::icons::Icon;
use super::theme::{self, GAP, HIGHLIGHT, MARGIN, PRIMARY, SECONDARY, SECONDARY_HIGHLIGHT};
use crate::i18n::tr;
use eframe::egui::{
    self, Align, Align2, Area, Color32, Context, EventFilter, FontId, Frame, Galley, Id,
    InnerResponse, Key, Margin, Mesh, Modal, Modifiers, Order, Painter, Popup, Pos2, Rect,
    Response, ScrollArea, Sense, SetOpenCommand, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, Vec2,
    Widget, WidgetInfo, accesskit,
    load::SizedTexture,
    pos2,
    text::{LayoutJob, TextWrapping},
    vec2,
};
use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------------------
// Shared helpers

fn one_line(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    ui.painter().layout_job(job)
}

/// One line of plain text at `align` in `rect`, shortened with "…" when it does not fit.
pub(super) fn text_at(
    ui: &Ui,
    rect: Rect,
    align: Align2,
    text: &str,
    font: FontId,
    color: Color32,
) -> Rect {
    let galley = one_line(ui, text, font, color, rect.width());
    let placed = align.align_size_within_rect(galley.size(), rect);
    ui.painter().galley(placed.min, galley, color);
    placed
}

/// The outline of the focused widget. It shows for keyboard focus only, not after a mouse click.
pub(super) fn focus_ring(ui: &Ui, response: &Response, rect: Rect) {
    if !response.has_focus() {
        return;
    }
    let id = focus_visible_id();
    let change = ui.input(|input| {
        let key = |event: &egui::Event| matches!(event, egui::Event::Key { pressed: true, .. });
        if input.pointer.any_pressed() {
            Some(false)
        } else {
            input.events.iter().any(key).then_some(true)
        }
    });
    let visible = ui.data_mut(|data| {
        if let Some(change) = change {
            data.insert_temp(id, change);
        }
        data.get_temp(id).unwrap_or(true)
    });
    if visible {
        let stroke = Stroke::new(1.5, HIGHLIGHT);
        ui.painter()
            .rect_stroke(rect, theme::RADIUS, stroke, StrokeKind::Inside);
    }
}

fn focus_visible_id() -> Id {
    Id::unique("focus visible")
}

/// Keyboard navigation continues from a clicked row.
fn focus_on_click(ui: &Ui, response: &Response) {
    if response.clicked() && !response.has_focus() {
        response.request_focus();
        ui.data_mut(|data| data.insert_temp(focus_visible_id(), false));
    }
}

fn fill_state(ui: &Ui, response: &Response, rect: Rect) {
    if response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect, theme::RADIUS, theme::PRESSED);
    } else if response.hovered() || response.context_menu_opened() {
        ui.painter().rect_filled(rect, theme::RADIUS, theme::HOVER);
    }
}

/// A white dot with a soft halo.
fn glow(painter: &Painter, center: Pos2, radius: f32, strength: f32) {
    const RINGS: [(f32, f32); 6] = [
        (0.0, 1.0),
        (0.2, 1.0),
        (0.32, 0.62),
        (0.5, 0.28),
        (0.72, 0.08),
        (1.0, 0.0),
    ];
    const SEGMENTS: u32 = 28;
    let mut mesh = Mesh::default();
    for (at, alpha) in RINGS {
        let color = Color32::WHITE.gamma_multiply(alpha * strength);
        for i in 0..SEGMENTS {
            let direction = Vec2::angled(i as f32 / SEGMENTS as f32 * TAU);
            mesh.colored_vertex(center + direction * radius * at, color);
        }
    }
    for ring in 1..RINGS.len() as u32 {
        for i in 0..SEGMENTS {
            let next = (i + 1) % SEGMENTS;
            let (inner, outer) = ((ring - 1) * SEGMENTS, ring * SEGMENTS);
            mesh.add_triangle(inner + i, outer + i, outer + next);
            mesh.add_triangle(inner + i, outer + next, inner + next);
        }
    }
    painter.add(mesh);
}

// ---------------------------------------------------------------------------------------------------------
// Headers, cards and placeholders

/// The large thin title at the right edge with a small line under it (none when empty).
pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str) -> Response {
    let height = if subtitle.is_empty() { 58.0 } else { 74.0 };
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let inner = rect.shrink2(vec2(MARGIN, 0.0));
    let font = theme::light(theme::TITLE_SIZE);
    let top = Rect::from_min_size(inner.min + vec2(0.0, 14.0), vec2(inner.width(), 34.0));
    text_at(ui, top, Align2::RIGHT_CENTER, title, font, HIGHLIGHT);
    let bottom = Rect::from_min_size(top.left_bottom(), vec2(inner.width(), 20.0));
    let font = theme::light(theme::SMALL_SIZE + 1.0);
    let align = Align2::RIGHT_CENTER;
    text_at(ui, bottom, align, subtitle, font, SECONDARY_HIGHLIGHT);
    let label = [title, subtitle].join("\n");
    response.widget_info(|| WidgetInfo::labeled(accesskit::Role::Heading, true, label.trim_end()));
    response
}

/// A small cyan heading at the right edge, above a group of settings or sources.
pub fn section_header(ui: &mut Ui, title: &str) -> Response {
    let size = vec2(ui.available_width(), 40.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let font = theme::light(theme::BODY_SIZE - 1.0);
    let inner = rect.shrink2(vec2(MARGIN, 0.0));
    text_at(ui, inner, Align2::RIGHT_CENTER, title, font, HIGHLIGHT);
    response.widget_info(|| WidgetInfo::labeled(accesskit::Role::Heading, true, title));
    response
}

/// A translucent teal box over the full width.
pub fn card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    Frame::new()
        .fill(theme::CARD)
        .corner_radius(theme::RADIUS)
        .inner_margin(Margin::symmetric(10, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui)
        })
}

/// Shown in the middle of the remaining space of a page without content.
pub fn empty_state(ui: &mut Ui, text: &str, hint: &str) {
    let rect = ui.available_rect_before_wrap();
    let width = (rect.width() - 2.0 * MARGIN).clamp(0.0, 460.0);
    ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
        ui.vertical_centered(|ui| {
            ui.set_max_width(width);
            ui.add_space((rect.height() * 0.36).max(0.0));
            let text = egui::RichText::new(text).size(theme::TITLE_SIZE);
            ui.label(text.color(SECONDARY_HIGHLIGHT));
            if !hint.is_empty() {
                ui.label(egui::RichText::new(hint).color(theme::DIM));
            }
        });
    });
}

pub fn spinner(ui: &mut Ui, size: f32) -> Response {
    ui.add(egui::Spinner::new().size(size).color(HIGHLIGHT))
}

/// Three bars that move while the track plays and stand still when paused.
pub fn equaliser(ui: &Ui, rect: Rect, running: bool) {
    const GAP: f32 = 1.5;
    let time = ui.input(|input| input.time);
    let width = (rect.width() - 2.0 * GAP) / 3.0;
    for (i, still) in [0.72, 1.0, 0.6].into_iter().enumerate() {
        let height = if running {
            let (down, up) = (0.38 + i as f64 * 0.09, 0.42 + i as f64 * 0.07);
            let phase = time % (down + up);
            let level = if phase < down {
                1.0 - phase / down
            } else {
                (phase - down) / up
            };
            0.25 + 0.75 * level as f32
        } else {
            still
        };
        let left = rect.left() + i as f32 * (width + GAP);
        let min = pos2(left, rect.bottom() - rect.height() * height);
        let bar = Rect::from_min_max(min, pos2(left + width, rect.bottom()));
        ui.painter().rect_filled(bar, 0.0, HIGHLIGHT);
    }
    if running && ui.is_rect_visible(rect) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(33));
    }
}

// ---------------------------------------------------------------------------------------------------------
// Rows

/// A cover, or the icon that stands in for it.
#[derive(Debug, Clone, Copy)]
pub enum Art {
    Image(SizedTexture),
    Icon(Icon),
}

impl Art {
    /// Images are cropped to a square, never stretched.
    pub fn paint(self, painter: &Painter, rect: Rect) {
        match self {
            Self::Image(texture) => {
                let crop = Vec2::splat(texture.size.min_elem()) / texture.size;
                let uv = Rect::from_center_size(pos2(0.5, 0.5), crop);
                painter.image(texture.id, rect, uv, Color32::WHITE);
            }
            Self::Icon(icon) => {
                painter.rect_filled(rect, 0.0, theme::ART);
                let inner = Rect::from_center_size(rect.center(), rect.size() * 0.42);
                icon.paint_filled(painter, inner, HIGHLIGHT.gamma_multiply(0.6));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RowState {
    /// The track being played.
    pub current: bool,
    /// Part of a multiple selection.
    pub selected: bool,
    /// Its source is switched off or cannot be reached.
    pub unavailable: bool,
}

fn row(ui: &mut Ui, height: f32, state: RowState, label: &str) -> (Rect, Response) {
    let size = vec2(ui.available_width(), height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    if state.selected {
        ui.painter().rect_filled(rect, 0.0, theme::SELECTED);
    }
    fill_state(ui, &response, rect);
    focus_on_click(ui, &response);
    focus_ring(ui, &response, rect);
    response
        .widget_info(|| WidgetInfo::labeled(accesskit::Role::ListItem, !state.unavailable, label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_selected(state.selected);
        if state.current {
            node.set_aria_current(accesskit::AriaCurrent::True);
        }
    });
    (rect.shrink2(vec2(MARGIN, 0.0)), response)
}

/// Title above subtitle; only the title, centred, when there is no subtitle.
pub(super) fn two_lines(ui: &Ui, rect: Rect, title: &str, subtitle: &str, state: RowState) {
    let (mut main, mut second) = if state.current {
        (HIGHLIGHT, SECONDARY_HIGHLIGHT)
    } else {
        (PRIMARY, SECONDARY)
    };
    if state.unavailable {
        (main, second) = (main.gamma_multiply(0.4), second.gamma_multiply(0.4));
    }
    let font = theme::light(theme::BODY_SIZE);
    if subtitle.is_empty() {
        text_at(ui, rect, Align2::LEFT_CENTER, title, font, main);
        return;
    }
    let (above, below) = rect.split_top_bottom_at_y(rect.center().y + 2.0);
    text_at(ui, above, Align2::LEFT_BOTTOM, title, font, main);
    let font = theme::light(theme::SMALL_SIZE);
    text_at(ui, below, Align2::LEFT_TOP, subtitle, font, second);
}

/// An artist, album or playlist: cover, title and a small second line. Give it `theme::MEDIA_ROW`.
pub fn media_row(ui: &mut Ui, art: Art, title: &str, subtitle: &str, state: RowState) -> Response {
    let label = [title, subtitle].join(", ");
    let (rect, response) = row(ui, theme::MEDIA_ROW, state, &label);
    if ui.is_rect_visible(rect) {
        let side = theme::MEDIA_ROW - 10.0;
        let thumb = Align2::LEFT_CENTER.align_size_within_rect(Vec2::splat(side), rect);
        art.paint(ui.painter(), thumb);
        let text = rect.with_min_x(thumb.right() + GAP);
        two_lines(ui, text, title, subtitle, state);
    }
    response
}

/// A cover with title and subtitle under it, for a grid. The height is the width plus 48.
pub fn media_tile(
    ui: &mut Ui,
    width: f32,
    art: Art,
    title: &str,
    subtitle: &str,
    state: RowState,
) -> Response {
    let label = [title, subtitle].join(", ");
    let size = vec2(width, width + 48.0);
    ui.allocate_ui(size, |ui| {
        ui.set_width(width);
        let (_, response) = row(ui, size.y, state, &label);
        let rect = response.rect;
        if ui.is_rect_visible(rect) {
            let cover = Rect::from_min_size(rect.min, Vec2::splat(width)).shrink(6.0);
            art.paint(ui.painter(), cover);
            let text = Rect::from_min_max(cover.left_bottom(), rect.max - vec2(6.0, 4.0));
            two_lines(ui, text, title, subtitle, state);
        }
        response
    })
    .inner
}

/// What stands at the start of a track row.
#[derive(Debug, Clone, Copy)]
pub enum Lead<'a> {
    /// Track or queue number, such as "01".
    Text(&'a str),
    Equaliser {
        running: bool,
    },
    Art(Art),
}

/// A track of an album, playlist or queue. `trailing` is the duration at the right edge.
/// Give it `theme::TRACK_ROW`.
pub fn track_row(
    ui: &mut Ui,
    lead: Lead,
    title: &str,
    subtitle: &str,
    trailing: &str,
    state: RowState,
) -> Response {
    let parts = [title, subtitle, trailing];
    let label = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let (rect, response) = row(ui, theme::TRACK_ROW, state, &label);
    if ui.is_rect_visible(rect) {
        let (start, mut text) = rect.split_left_right_at_x(rect.left() + 38.0);
        match lead {
            Lead::Text(number) => {
                let font = theme::light(theme::BODY_SIZE);
                let color = if state.unavailable {
                    SECONDARY.gamma_multiply(0.4)
                } else {
                    SECONDARY
                };
                text_at(ui, start, Align2::LEFT_CENTER, number, font, color);
            }
            Lead::Equaliser { running } => {
                let bars = Rect::from_center_size(
                    pos2(start.left() + 8.0, start.center().y),
                    vec2(16.0, 13.0),
                );
                equaliser(ui, bars, running);
            }
            Lead::Art(art) => {
                let side = Vec2::splat(theme::TRACK_ROW - 10.0);
                let thumb = Align2::LEFT_CENTER.align_size_within_rect(side, rect);
                art.paint(ui.painter(), thumb);
                text.min.x = thumb.right() + GAP;
            }
        }
        if !trailing.is_empty() {
            let font = theme::light(theme::SMALL_SIZE + 1.0);
            let placed = text_at(ui, rect, Align2::RIGHT_CENTER, trailing, font, SECONDARY);
            text.max.x = placed.left() - GAP;
        }
        two_lines(ui, text, title, subtitle, state);
    }
    response
}

// ---------------------------------------------------------------------------------------------------------
// Buttons, switches and the slider

/// An icon with a tooltip, plain or on a translucent disc. Its text button counterpart is `ui.button`.
pub struct IconButton<'a> {
    icon: Icon,
    label: &'a str,
    size: f32,
    round: bool,
    filled: bool,
    on: Option<bool>,
}

impl<'a> IconButton<'a> {
    pub fn new(icon: Icon, label: &'a str) -> Self {
        Self {
            icon,
            label,
            size: 36.0,
            round: false,
            filled: false,
            on: None,
        }
    }

    /// Width and height of the clickable area, 36 by default.
    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    /// On a translucent disc, as the transport buttons.
    pub fn round(mut self) -> Self {
        self.round = true;
        self
    }

    /// Solid icon, as in the docked player.
    pub fn filled(mut self) -> Self {
        self.filled = true;
        self
    }

    /// A button that stays on, such as shuffle.
    pub fn toggle(mut self, on: bool) -> Self {
        self.on = Some(on);
        self
    }
}

impl Widget for IconButton<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(self.size), Sense::click());
        let enabled = ui.is_enabled();
        response.widget_info(|| match self.on {
            Some(on) => WidgetInfo::selected(accesskit::Role::Button, enabled, on, self.label),
            None => WidgetInfo::labeled(accesskit::Role::Button, enabled, self.label),
        });
        let active = response.hovered() || response.is_pointer_button_down_on();
        let color = match self.on {
            Some(true) => HIGHLIGHT,
            Some(false) if !active => theme::DIM,
            None if response.is_pointer_button_down_on() => HIGHLIGHT,
            _ => PRIMARY,
        };
        if self.round {
            let fill = if active {
                theme::BUTTON_HOVER
            } else {
                theme::BUTTON
            };
            ui.painter()
                .circle_filled(rect.center(), self.size / 2.0, fill);
        }
        let share = match (self.round, self.filled) {
            (true, true) => 0.42,
            (true, false) => 0.5,
            _ => 0.62,
        };
        let inner = Rect::from_center_size(rect.center(), rect.size() * share);
        if self.filled {
            self.icon.paint_filled(ui.painter(), inner, color);
        } else {
            self.icon.paint(ui.painter(), inner, color);
        }
        focus_ring(ui, &response, rect);
        response.on_hover_text(self.label)
    }
}

/// The wide button of the phone app. Inside dense rows `ui.button` gives the same look at its natural width.
pub fn wide_button(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Button::new(text).min_size(vec2(154.0, 36.0)))
}

fn toggle_info(response: &Response, enabled: bool, on: bool, label: &str) {
    response.widget_info(|| WidgetInfo::selected(accesskit::Role::Switch, enabled, on, label));
}

fn paint_switch(ui: &Ui, center: Pos2, id: Id, on: bool) {
    let how_on = ui.ctx().animate_bool(id, on);
    glow(ui.painter(), center, 7.0 + 8.0 * how_on, 0.4 + 0.6 * how_on);
}

/// Only the glowing dot, for a card that names what it switches; `label` is for screen readers.
pub fn switch_dot(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    toggle_info(&response, ui.is_enabled(), *on, label);
    fill_state(ui, &response, rect);
    paint_switch(ui, rect.center(), response.id, *on);
    focus_ring(ui, &response, rect);
    response
}

/// A setting: the dot, its name and an optional description that wraps.
pub fn switch(ui: &mut Ui, on: &mut bool, title: &str, description: &str) -> Response {
    const TEXT_X: f32 = MARGIN + 24.0;
    let width = ui.available_width();
    let text_width = (width - TEXT_X - MARGIN).max(0.0);
    let name = theme::light(theme::BODY_SIZE);
    let title_text = one_line(ui, title, name, PRIMARY, text_width);
    let small = theme::light(theme::SMALL_SIZE);
    let description_text =
        ui.painter()
            .layout(description.to_owned(), small, SECONDARY, text_width);
    let mut height = title_text.size().y + 14.0;
    if !description.is_empty() {
        height += description_text.size().y;
    }
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    toggle_info(&response, ui.is_enabled(), *on, title);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_description(description);
    });
    fill_state(ui, &response, rect);
    let title_at = rect.min + vec2(TEXT_X, 7.0);
    let center = pos2(
        rect.left() + MARGIN + 4.0,
        title_at.y + title_text.size().y / 2.0,
    );
    paint_switch(ui, center, response.id, *on);
    let description_at = title_at + vec2(0.0, title_text.size().y);
    ui.painter().galley(title_at, title_text, PRIMARY);
    if !description.is_empty() {
        ui.painter()
            .galley(description_at, description_text, SECONDARY);
    }
    focus_ring(ui, &response, rect);
    response
}

/// The position and volume slider: a thin line with a glowing dot.
///
/// The value belongs to the caller. While the user drags, `preview` holds the value under the pointer;
/// `committed` holds the new value once, on release, key press or a screen reader's request.
pub struct GlowSlider<'a> {
    label: &'a str,
    value: f32,
    max: f32,
    step: f32,
    width: Option<f32>,
    edge_line: bool,
    describe: Option<&'a dyn Fn(f32) -> String>,
}

pub struct SliderOutput {
    pub response: Response,
    pub preview: Option<f32>,
    pub committed: Option<f32>,
}

impl<'a> GlowSlider<'a> {
    /// A slider from 0 to `max`. An arrow key moves it by a hundredth, see [`Self::step`].
    pub fn new(label: &'a str, value: f32, max: f32) -> Self {
        Self {
            label,
            value: value.clamp(0.0, max.max(0.0)),
            max: max.max(0.0),
            step: max / 100.0,
            width: None,
            edge_line: false,
            describe: None,
        }
    }

    pub fn step(mut self, step: f32) -> Self {
        self.step = step;
        self
    }

    /// The available width by default.
    pub fn width(mut self, width: f32) -> Self {
        self.width = Some(width);
        self
    }

    /// The thin progress line along the top edge of the player bar, without a dot until it is touched.
    pub fn edge_line(mut self) -> Self {
        self.edge_line = true;
        self
    }

    /// Text of a value, such as "1:05", shown while dragging and read by screen readers.
    pub fn describe(mut self, describe: &'a dyn Fn(f32) -> String) -> Self {
        self.describe = Some(describe);
        self
    }

    pub fn show(self, ui: &mut Ui) -> SliderOutput {
        let width = self.width.unwrap_or_else(|| ui.available_width());
        let height = if self.edge_line { 10.0 } else { 34.0 };
        let (rect, mut response) =
            ui.allocate_exact_size(vec2(width, height), Sense::click_and_drag());
        let line = if self.edge_line {
            Rect::from_min_size(rect.min, vec2(width, theme::LINE))
        } else {
            Rect::from_center_size(rect.center(), vec2((width - 28.0).max(1.0), 0.0))
        };
        let enabled = ui.is_enabled() && self.max > 0.0;
        let mut committed = None;
        let mut preview = None;
        if enabled {
            // The release frame may lack a pointer position, so the last one is remembered.
            let last_id = response.id.with("preview");
            let pointed = response.interact_pointer_pos().map(|pointer| {
                ((pointer.x - line.left()) / line.width()).clamp(0.0, 1.0) * self.max
            });
            if response.is_pointer_button_down_on() || response.dragged() {
                preview = pointed;
                if let Some(value) = pointed {
                    ui.data_mut(|data| data.insert_temp(last_id, value));
                }
            } else {
                let last = ui.data_mut(|data| data.remove_temp::<f32>(last_id));
                let cancelled = ui.input(|input| input.key_pressed(Key::Escape));
                if (response.clicked() || response.drag_stopped()) && !cancelled {
                    committed = pointed.or(last);
                }
            }
            committed = committed.or_else(|| self.keyboard(ui, &response));
        }
        if committed.is_some() {
            response.mark_changed();
        }
        let shown = preview.or(committed).unwrap_or(self.value);
        self.declare(ui, &response, enabled, shown);
        self.paint(ui, &response, line, shown);
        if let (Some(value), Some(describe)) = (preview, self.describe) {
            let x = line.left() + line.width() * value / self.max;
            let text = one_line(
                ui,
                &describe(value),
                theme::light(theme::BODY_SIZE),
                PRIMARY,
                200.0,
            );
            let size = text.size() + vec2(16.0, 6.0);
            let screen = ui.ctx().content_rect().shrink(4.0);
            let half = size.x / 2.0;
            let x = x.min(screen.right() - half).max(screen.left() + half);
            let bubble = Align2::CENTER_BOTTOM.anchor_size(pos2(x, line.center().y - 16.0), size);
            // Above everything: the bubble of the player bar's line reaches out of its panel.
            let layer = egui::LayerId::new(Order::Tooltip, response.id);
            let painter = ui.ctx().layer_painter(layer);
            painter.rect_filled(bubble, theme::RADIUS, theme::MENU);
            painter.galley(bubble.min + vec2(8.0, 3.0), text, PRIMARY);
        }
        focus_ring(ui, &response, rect);
        SliderOutput {
            response,
            preview,
            committed,
        }
    }

    fn keyboard(&self, ui: &Ui, response: &Response) -> Option<f32> {
        use accesskit::{Action, ActionData};
        let mut delta = 0.0;
        let mut target = None;
        if response.has_focus() {
            ui.memory_mut(|memory| {
                let filter = EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                };
                memory.set_focus_lock_filter(response.id, filter);
            });
            ui.input_mut(|input| {
                for (key, steps) in [
                    (Key::ArrowRight, 1.0),
                    (Key::ArrowUp, 1.0),
                    (Key::ArrowLeft, -1.0),
                    (Key::ArrowDown, -1.0),
                    (Key::PageUp, 10.0),
                    (Key::PageDown, -10.0),
                ] {
                    delta += steps * input.count_and_consume_key(Modifiers::NONE, key) as f32;
                }
                if input.consume_key(Modifiers::NONE, Key::Home) {
                    target = Some(0.0);
                }
                if input.consume_key(Modifiers::NONE, Key::End) {
                    target = Some(self.max);
                }
            });
        }
        ui.input(|input| {
            let count = |action| input.num_accesskit_action_requests(response.id, action) as f32;
            delta += count(Action::Increment) - count(Action::Decrement);
            for request in input.accesskit_action_requests(response.id, Action::SetValue) {
                if let Some(ActionData::NumericValue(value)) = request.data {
                    target = Some(value as f32);
                }
            }
        });
        if delta != 0.0 {
            target = Some(self.value + delta * self.step);
        }
        target
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, self.max))
    }

    fn declare(&self, ui: &Ui, response: &Response, enabled: bool, value: f32) {
        response.widget_info(|| WidgetInfo::slider(enabled, value.into(), self.label));
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_min_numeric_value(0.0);
            node.set_max_numeric_value(self.max.into());
            node.set_numeric_value_step(self.step.into());
            if let Some(describe) = self.describe {
                node.set_value(describe(value));
            }
            if enabled {
                node.add_action(accesskit::Action::SetValue);
                node.add_action(accesskit::Action::Increment);
                node.add_action(accesskit::Action::Decrement);
            }
        });
    }

    fn paint(&self, ui: &Ui, response: &Response, line: Rect, value: f32) {
        let painter = ui.painter();
        let share = if self.max > 0.0 {
            value / self.max
        } else {
            0.0
        };
        let knob = pos2(line.left() + line.width() * share, line.center().y);
        let touched =
            response.hovered() || response.has_focus() || response.is_pointer_button_down_on();
        if self.edge_line {
            painter.rect_filled(line, 0.0, HIGHLIGHT.gamma_multiply(0.25));
            painter.rect_filled(line.with_max_x(knob.x), 0.0, HIGHLIGHT);
            if touched && self.max > 0.0 {
                glow(painter, knob, 10.0, 1.0);
            }
            return;
        }
        let faint = Stroke::new(1.0, Color32::WHITE.gamma_multiply(0.35));
        painter.hline(line.x_range(), knob.y, faint);
        // The played part glows: a bright core that fades out above and below.
        let mut mesh = Mesh::default();
        for (offset, alpha) in [
            (-4.5, 0.0),
            (-1.4, 0.35),
            (-0.7, 1.0),
            (0.7, 1.0),
            (1.4, 0.35),
            (4.5, 0.0),
        ] {
            let color = Color32::WHITE.gamma_multiply(alpha);
            mesh.colored_vertex(pos2(line.left(), knob.y + offset), color);
            mesh.colored_vertex(pos2(knob.x, knob.y + offset), color);
        }
        for i in [0, 2, 4, 6, 8] {
            mesh.add_triangle(i, i + 1, i + 2);
            mesh.add_triangle(i + 1, i + 2, i + 3);
        }
        painter.add(mesh);
        if self.max > 0.0 {
            glow(painter, knob, if touched { 18.0 } else { 15.0 }, 1.0);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Text fields, tabs and choices

/// The large search line. Escape clears it.
pub fn search_field(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    let size = vec2(ui.available_width(), 46.0);
    let (_, rect) = ui.allocate_space(size);
    let inner = rect.shrink2(vec2(MARGIN, 0.0));
    let icon = Align2::LEFT_CENTER.align_size_within_rect(Vec2::splat(25.0), inner);
    Icon::Search.paint(ui.painter(), icon, SECONDARY);
    let clear = Align2::RIGHT_CENTER.align_size_within_rect(Vec2::splat(32.0), inner);
    let field = inner.with_min_x(icon.right() + 12.0);
    let field = field.with_max_x(clear.left() - 4.0);
    let font = theme::light(theme::LARGE_SIZE);
    let mut response = ui.put(
        field,
        TextEdit::singleline(text)
            .hint_text(
                egui::RichText::new(hint)
                    .color(SECONDARY)
                    .font(font.clone()),
            )
            .font(font)
            .frame(Frame::NONE)
            .align(Align2::LEFT_CENTER)
            .desired_width(field.width()),
    );
    let line = Stroke::new(1.0, theme::DIM);
    let line = if response.has_focus() {
        Stroke::new(1.0, HIGHLIGHT)
    } else if response.hovered() {
        line
    } else {
        Stroke::NONE
    };
    ui.painter()
        .hline(field.x_range(), rect.bottom() - 6.0, line);
    if !text.is_empty() {
        let button = IconButton::new(Icon::Close, tr("Clear search")).size(32.0);
        let escape = response.lost_focus() && ui.input(|input| input.key_pressed(Key::Escape));
        if ui.put(clear, button).clicked() || escape {
            text.clear();
            response.mark_changed();
        }
    }
    response
}

/// A labelled single-line field with the thin line of the phone app under it.
pub fn text_field(
    ui: &mut Ui,
    label: &str,
    text: &mut String,
    hint: &str,
    password: bool,
) -> Response {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let response = ui.add(
            TextEdit::singleline(text)
                .hint_text(egui::RichText::new(hint).color(theme::DIM))
                .password(password)
                .frame(Frame::NONE)
                .margin(Margin::symmetric(0, 5))
                .desired_width(f32::INFINITY),
        );
        let (line, label_color) = if response.has_focus() {
            (Stroke::new(1.5, HIGHLIGHT), HIGHLIGHT)
        } else {
            (Stroke::new(1.0, theme::DIM), SECONDARY)
        };
        let rect = response.rect;
        ui.painter().hline(rect.x_range(), rect.bottom(), line);
        ui.add_space(3.0);
        let caption = ui.label(egui::RichText::new(label).small().color(label_color));
        response.labelled_by(caption.id)
    })
    .inner
}

/// Equally wide tabs. Returns the clicked one, also when it is already open.
pub fn tabs(ui: &mut Ui, labels: &[&str], selected: usize) -> Option<usize> {
    let mut clicked = None;
    let width = ui.available_width() / labels.len().max(1) as f32;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (i, label) in labels.iter().enumerate() {
            let (rect, response) = ui.allocate_exact_size(vec2(width, 42.0), Sense::click());
            let on = i == selected;
            response.widget_info(|| WidgetInfo::labeled(accesskit::Role::Tab, true, *label));
            ui.ctx()
                .accesskit_node_builder(response.id, |node| node.set_selected(on));
            fill_state(ui, &response, rect);
            let color = if on { HIGHLIGHT } else { PRIMARY };
            let font = theme::light(theme::BODY_SIZE);
            text_at(ui, rect, Align2::CENTER_CENTER, label, font, color);
            if on {
                let line = rect.with_min_y(rect.bottom() - theme::LINE);
                ui.painter().rect_filled(line, 0.0, HIGHLIGHT);
            }
            focus_ring(ui, &response, rect);
            if response.clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

pub fn sidebar_item(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    let size = vec2(ui.available_width(), 42.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(accesskit::Role::Tab, true, label));
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_selected(selected));
    if selected {
        ui.painter().rect_filled(rect, 0.0, theme::CARD);
        let line = rect.with_max_x(rect.left() + theme::LINE);
        ui.painter().rect_filled(line, 0.0, HIGHLIGHT);
    }
    fill_state(ui, &response, rect);
    let color = if selected { HIGHLIGHT } else { PRIMARY };
    let inner = rect.shrink2(vec2(MARGIN, 0.0));
    let place = Align2::LEFT_CENTER.align_size_within_rect(Vec2::splat(21.0), inner);
    icon.paint(ui.painter(), place, color);
    let text = inner.with_min_x(place.right() + 12.0);
    let font = theme::light(theme::BODY_SIZE);
    text_at(ui, text, Align2::LEFT_CENTER, label, font, color);
    focus_ring(ui, &response, rect);
    response
}

/// A setting with a list of choices: its name and the cyan current value, on two lines when they do not fit
/// on one. The response is marked as changed when the user picks another choice.
pub fn combo(ui: &mut Ui, label: &str, options: &[&str], selected: &mut usize) -> Response {
    let width = ui.available_width();
    let inner_width = (width - 2.0 * MARGIN).max(0.0);
    let font = theme::light(theme::BODY_SIZE);
    let value = options.get(*selected).copied().unwrap_or_default();
    let name = one_line(ui, label, font.clone(), PRIMARY, inner_width);
    let value_text = one_line(ui, value, font, HIGHLIGHT, inner_width);
    let fits = name.size().x + GAP + value_text.size().x <= inner_width;
    let offset = if fits {
        vec2(name.size().x + GAP, 0.0)
    } else {
        vec2(0.0, name.size().y)
    };
    let height = offset.y + value_text.size().y + 18.0;
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(accesskit::Role::ComboBox, enabled, label));
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_value(value));
    fill_state(ui, &response, rect);
    focus_ring(ui, &response, rect);
    let origin = rect.min + vec2(MARGIN, 9.0);
    ui.painter().galley(origin, name, PRIMARY);
    ui.painter().galley(origin + offset, value_text, HIGHLIGHT);
    let popup = Popup::menu(&response).frame(menu_frame()).gap(2.0);
    popup.show(|ui| {
        ui.set_min_width(220.0);
        ui.spacing_mut().item_spacing.y = 0.0;
        ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            for (i, option) in options.iter().enumerate() {
                if menu_entry(ui, option, i == *selected).clicked() && i != *selected {
                    *selected = i;
                    response.mark_changed();
                }
            }
        });
    });
    response
}

// ---------------------------------------------------------------------------------------------------------
// Menus, dialogs and notices

fn menu_frame() -> Frame {
    Frame::new()
        .fill(theme::MENU)
        .corner_radius(theme::RADIUS)
        .shadow(egui::Shadow {
            offset: [0, 4],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(110),
        })
}

fn menu_entry(ui: &mut Ui, label: &str, current: bool) -> Response {
    let font = theme::light(theme::BODY_SIZE);
    let wide = one_line(ui, label, font.clone(), PRIMARY, 420.0).size().x + 2.0 * MARGIN;
    // The first, invisible pass finds the width of the widest entry.
    let width = if ui.is_sizing_pass() {
        wide
    } else {
        wide.max(ui.available_width())
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 38.0), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(accesskit::Role::MenuItem, enabled, label));
    fill_state(ui, &response, rect);
    let active = current || response.is_pointer_button_down_on();
    let color = if active { HIGHLIGHT } else { PRIMARY };
    let inner = rect.shrink2(vec2(MARGIN / 2.0, 0.0));
    text_at(ui, inner, Align2::CENTER_CENTER, label, font, color);
    focus_ring(ui, &response, rect);
    if response.clicked() {
        ui.close();
    }
    response
}

/// One centred entry of a [`context_menu`] or [`menu_button`]. True when it was chosen.
pub fn menu_item(ui: &mut Ui, label: &str) -> bool {
    menu_entry(ui, label, false).clicked()
}

fn show_menu(popup: Popup, add_items: impl FnOnce(&mut Ui)) {
    popup.frame(menu_frame()).show(|ui| {
        ui.set_min_width(200.0);
        ui.spacing_mut().item_spacing.y = 0.0;
        add_items(ui);
    });
}

/// The teal menu of a row: right click, long touch, or the menu key and Shift+F10 on the focused row.
pub fn context_menu(response: &Response, add_items: impl FnOnce(&mut Ui)) {
    let ctx = &response.ctx;
    let id = Popup::default_response_id(response);
    let by_key = response.has_focus()
        && ctx.input_mut(|input| {
            input.consume_key(Modifiers::SHIFT, Key::F10)
                || input.consume_key(Modifiers::NONE, Key::Menu)
        });
    let mut popup = Popup::context_menu(response);
    if by_key {
        popup = popup.open_memory(SetOpenCommand::Bool(true));
    }
    // A menu opened by key has no pointer position to stay at.
    let without_pointer = Popup::is_id_open(ctx, id) && Popup::position_of_id(ctx, id).is_none();
    if by_key || (without_pointer && !response.secondary_clicked()) {
        popup = popup.at_position(response.rect.center());
    }
    show_menu(popup, add_items);
}

/// The same menu behind an icon button, for the actions of a page.
pub fn menu_button(ui: &mut Ui, button: IconButton, add_items: impl FnOnce(&mut Ui)) -> Response {
    let response = ui.add(button);
    show_menu(Popup::menu(&response), add_items);
    response
}

/// A modal question. `add_contents` returns whether it can be accepted now. The result is `Some(true)` for
/// accept, by the button or Enter, and `Some(false)` for cancel, Escape or a click outside.
/// An empty `cancel` leaves only the accept button.
pub fn dialog(
    ctx: &Context,
    title: &str,
    accept: &str,
    cancel: &str,
    add_contents: impl FnOnce(&mut Ui) -> bool,
) -> Option<bool> {
    let frame = Frame::popup(&ctx.global_style())
        .fill(theme::DIALOG)
        .inner_margin(Margin::same(20));
    let area = Modal::default_area(Id::unique(("dialog", title)))
        .role(accesskit::Role::Dialog)
        .accessible_name(title);
    let modal = Modal::new(area.layer().id)
        .area(area)
        .frame(frame)
        .backdrop_color(Color32::from_black_alpha(150));
    let shown = modal.show(ctx, |ui| {
        let screen = ui.ctx().content_rect().size();
        ui.set_width((screen.x - 60.0).min(420.0));
        let heading = egui::RichText::new(title).size(theme::LARGE_SIZE + 2.0);
        ui.label(heading.color(HIGHLIGHT));
        ui.add_space(6.0);
        let ready = ScrollArea::vertical()
            .max_height((screen.y - 200.0).max(80.0))
            .show(ui, add_contents)
            .inner;
        ui.add_space(12.0);
        let mut result = None;
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            let accept = egui::RichText::new(accept).font(theme::semibold(theme::BODY_SIZE));
            let button = egui::Button::new(accept).min_size(vec2(110.0, 36.0));
            if ui.add_enabled(ready, button).clicked() {
                result = Some(true);
            }
            let button = egui::Button::new(cancel).min_size(vec2(110.0, 36.0));
            if !cancel.is_empty() && ui.add(button).clicked() {
                result = Some(false);
            }
        });
        // Enter in a text field drops its focus; on a focused button it already counted as a click.
        let enter = ui.input(|input| input.key_pressed(Key::Enter));
        if ready && enter && ui.memory(|memory| memory.focused().is_none()) {
            result = Some(true);
        }
        result
    });
    let close = shown.should_close().then_some(false);
    shown.inner.or(close)
}

fn notice<R>(
    ctx: &Context,
    id: &str,
    bottom: f32,
    text: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    let shown = Area::new(Id::unique(id))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -bottom - 14.0))
        .role(accesskit::Role::Alert)
        .accessible_name(text)
        .show(ctx, |ui| menu_frame().show(ui, add_contents).inner);
    ctx.accesskit_node_builder(shown.response.id, |node| {
        node.set_live(accesskit::Live::Polite);
    });
    shown
}

/// Short messages, shown one after the other for four seconds each.
#[derive(Debug, Default)]
pub struct Toasts {
    waiting: VecDeque<String>,
    since: Option<f64>,
}

impl Toasts {
    const SECONDS: f64 = 4.0;

    pub fn push(&mut self, text: impl Into<String>) {
        self.waiting.push_back(text.into());
    }

    /// Call once per frame. `bottom` is the height of the player bar, which stays uncovered.
    pub fn show(&mut self, ctx: &Context, bottom: f32) {
        let Some(text) = self.waiting.front() else {
            return;
        };
        let now = ctx.input(|input| input.time);
        let left = Self::SECONDS - (now - *self.since.get_or_insert(now));
        if left <= 0.0 {
            self.waiting.pop_front();
            self.since = None;
            ctx.request_repaint();
            return;
        }
        notice(ctx, "toast", bottom, text, |ui| {
            Frame::new()
                .inner_margin(Margin::symmetric(18, 10))
                .show(ui, |ui| ui.label(text));
        });
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Countdown {
    /// Time ran out: do it now.
    Finished,
    Undone,
}

/// Announces an action and carries it out only after five seconds, unless the user takes it back.
/// Keep it until [`Self::show`] returns a result.
#[derive(Debug)]
pub struct UndoBar {
    text: String,
    since: Option<f64>,
}

impl UndoBar {
    const SECONDS: f64 = 5.0;

    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            since: None,
        }
    }

    /// Call once per frame, with the height of the player bar.
    pub fn show(&mut self, ctx: &Context, bottom: f32) -> Option<Countdown> {
        let now = ctx.input(|input| input.time);
        let left = Self::SECONDS - (now - *self.since.get_or_insert(now));
        if left <= 0.0 {
            return Some(Countdown::Finished);
        }
        ctx.request_repaint();
        let undone = notice(ctx, "undo", bottom, &self.text, |ui| {
            ui.set_width(380.0);
            ui.spacing_mut().item_spacing.y = 0.0;
            let undone = ui
                .horizontal(|ui| {
                    ui.set_height(48.0);
                    ui.add_space(MARGIN);
                    let button = |ui: &mut Ui| ui.button(tr("Undo")).clicked();
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(8.0);
                        let undone = button(ui);
                        ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                            let seconds = left.ceil();
                            let text = format!("{} · {seconds:.0} s", self.text);
                            ui.add(egui::Label::new(text).truncate());
                        });
                        undone
                    })
                    .inner
                })
                .inner;
            let (_, line) = ui.allocate_space(vec2(ui.available_width(), theme::LINE + 1.0));
            let share = (left / Self::SECONDS) as f32;
            ui.painter()
                .rect_filled(line, 0.0, HIGHLIGHT.gamma_multiply(0.25));
            let rest = line.with_max_x(line.left() + line.width() * share);
            ui.painter().rect_filled(rest, 0.0, HIGHLIGHT);
            undone
        });
        undone.inner.then_some(Countdown::Undone)
    }
}

// ---------------------------------------------------------------------------------------------------------
// Lists

/// Draws only the visible rows of a list of any length. `row` draws row `index` and returns its response.
/// Arrow keys, Page Up, Page Down, Home and End move the focus through all rows.
/// `scroll_to` brings a row into view; pass it for one frame only.
pub fn virtual_list(
    ui: &mut Ui,
    id_salt: &str,
    count: usize,
    row_height: f32,
    scroll_to: Option<usize>,
    row: impl FnMut(&mut Ui, usize) -> Response,
) {
    list_rows(ui, id_salt, count, row_height, scroll_to, None, row);
}

/// The list; `keep` names a row that is drawn even when it is out of view.
fn list_rows(
    ui: &mut Ui,
    id_salt: &str,
    count: usize,
    row_height: f32,
    scroll_to: Option<usize>,
    keep: Option<usize>,
    mut row: impl FnMut(&mut Ui, usize) -> Response,
) {
    let focused_id = ui.make_persistent_id((id_salt, "focused row"));
    let focused = ui
        .data(|data| data.get_temp::<(Id, usize)>(focused_id))
        .filter(|(id, _)| ui.memory(|memory| memory.has_focus(*id)));
    let page = ((ui.available_height() / row_height) as usize).max(1);
    let target = focused
        .and_then(|(_, index)| list_key(ui, index, page))
        .map(|index| index.min(count.saturating_sub(1)));

    ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink(false)
        .show_viewport(ui, |ui, viewport| {
            ui.set_height(count as f32 * row_height);
            let (top, columns) = (ui.max_rect().top(), ui.max_rect().x_range());
            let row_rect = |index: usize| {
                let y = top + index as f32 * row_height;
                Rect::from_x_y_ranges(columns, y..=y + row_height)
            };
            if let Some(index) = scroll_to.filter(|index| *index < count) {
                ui.scroll_to_rect(row_rect(index), Some(Align::Center));
            }
            if let Some(index) = target {
                ui.scroll_to_rect(row_rect(index), None);
            }
            let first = ((viewport.min.y / row_height).max(0.0) as usize).min(count);
            let last = ((viewport.max.y / row_height).ceil().max(0.0) as usize).min(count);
            let outside = |index: &usize| *index < count && !(first..last).contains(index);
            // The focused row stays alive while it is scrolled out of view, so the focus is not lost.
            let mut extra = [target, focused.map(|(_, index)| index), keep]
                .into_iter()
                .flatten()
                .filter(outside)
                .collect::<Vec<_>>();
            extra.sort_unstable();
            extra.dedup();
            for index in (first..last).chain(extra) {
                // An id of its own: one that depends on the first visible row would drop the focus.
                let builder = UiBuilder::new()
                    .scope_id(focused_id.with(index))
                    .max_rect(row_rect(index))
                    .layout(egui::Layout::top_down(Align::Min));
                let mut row_ui = ui.new_child(builder);
                row_ui.spacing_mut().item_spacing = Vec2::ZERO;
                let response = row(&mut row_ui, index);
                if target == Some(index) {
                    response.request_focus();
                }
                if response.has_focus() {
                    // Reached with Tab; the arrow keys have scrolled already.
                    let by_tab = |via| via != egui::FocusDirection::None;
                    if response.gained_focus() && response.focused_via().is_some_and(by_tab) {
                        ui.scroll_to_rect(row_rect(index), None);
                    }
                    let filter = EventFilter {
                        vertical_arrows: true,
                        ..Default::default()
                    };
                    ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, filter));
                    ui.data_mut(|data| data.insert_temp(focused_id, (response.id, index)));
                }
            }
        });
}

/// The row that a pressed navigation key leads to from row `index`.
fn list_key(ui: &Ui, index: usize, page: usize) -> Option<usize> {
    ui.input_mut(|input| {
        let mut pressed = |key| input.consume_key(Modifiers::NONE, key);
        if pressed(Key::ArrowDown) {
            Some(index + 1)
        } else if pressed(Key::ArrowUp) {
            Some(index.saturating_sub(1))
        } else if pressed(Key::PageDown) {
            Some(index + page)
        } else if pressed(Key::PageUp) {
            Some(index.saturating_sub(page))
        } else if pressed(Key::Home) {
            Some(0)
        } else if pressed(Key::End) {
            Some(usize::MAX)
        } else {
            None
        }
    })
}

/// A [`virtual_list`] with a grip at the end of each row. Dragging the grip shows where the row will land;
/// with the keyboard, the arrow keys move the row of the focused grip. Returns `(from, to)`: take the row at
/// `from` out and insert it so that it ends up at index `to`.
pub fn reorder_list(
    ui: &mut Ui,
    id_salt: &str,
    count: usize,
    row_height: f32,
    scroll_to: Option<usize>,
    mut row: impl FnMut(&mut Ui, usize) -> Response,
) -> Option<(usize, usize)> {
    const GRIP: f32 = 22.0;
    const EDGE: f32 = 36.0;
    let list_id = ui.make_persistent_id((id_salt, "reorder"));
    let grip_id = |index: usize| list_id.with(index);
    let dragged = ui.ctx().dragged_id().or_else(|| ui.ctx().drag_stopped_id());
    let from = ui
        .data(|data| data.get_temp::<usize>(list_id))
        .filter(|index| dragged == Some(grip_id(*index)));
    let mut moved = None;
    // Where the dragged row would be inserted, counted in gaps between rows.
    let mut slot = None;
    let visible = ui.available_rect_before_wrap();
    list_rows(ui, id_salt, count, row_height, scroll_to, from, |ui, i| {
        let rect = ui.max_rect();
        let (content, end) = rect.split_left_right_at_x(rect.right() - GRIP - MARGIN);
        let grip = end.with_min_x(end.left() - 6.0);
        let handle = ui.interact(grip, grip_id(i), Sense::click_and_drag());
        let label = tr("Drag to reorder");
        handle.widget_info(|| WidgetInfo::labeled(accesskit::Role::Button, true, label));
        if handle.drag_started() {
            ui.data_mut(|data| data.insert_temp(list_id, i));
        }
        if handle.has_focus() {
            let filter = EventFilter {
                vertical_arrows: true,
                ..Default::default()
            };
            ui.memory_mut(|memory| memory.set_focus_lock_filter(handle.id, filter));
            let to = ui.input_mut(|input| {
                if input.consume_key(Modifiers::NONE, Key::ArrowUp) {
                    i.checked_sub(1)
                } else if input.consume_key(Modifiers::NONE, Key::ArrowDown) {
                    Some(i + 1).filter(|to| *to < count)
                } else {
                    None
                }
            });
            if let Some(to) = to {
                moved = Some((i, to));
                ui.memory_mut(|memory| memory.request_focus(grip_id(to)));
                ui.scroll_to_rect(
                    rect.translate(vec2(0.0, (to as f32 - i as f32) * row_height)),
                    None,
                );
            }
        }
        if from == Some(i) {
            ui.painter().rect_filled(rect, 0.0, theme::SELECTED);
            if let Some(pointer) = ui.input(|input| input.pointer.latest_pos()) {
                let top = rect.top() - i as f32 * row_height;
                let gap = ((pointer.y - top) / row_height).round().max(0.0);
                slot = Some(((gap as usize).min(count), top));
                // Scrolls on while the pointer waits at the upper or lower edge.
                let above = (visible.top() + EDGE - pointer.y).max(0.0);
                let below = (pointer.y - visible.bottom() + EDGE).max(0.0);
                if above + below > 0.0 && !handle.drag_stopped() {
                    let speed = (above - below).clamp(-EDGE, EDGE) * 0.35;
                    ui.scroll_with_delta_animation(
                        vec2(0.0, speed),
                        egui::style::ScrollAnimation::none(),
                    );
                    ui.ctx().request_repaint();
                }
            }
        }
        let icon = Align2::LEFT_CENTER.align_size_within_rect(Vec2::splat(GRIP), end);
        let color = if handle.hovered() || handle.dragged() {
            HIGHLIGHT
        } else {
            SECONDARY
        };
        Icon::Grip.paint(ui.painter(), icon, color);
        focus_ring(ui, &handle, grip);
        handle.on_hover_and_drag_cursor(egui::CursorIcon::Grab);
        let mut row_ui = ui.new_child(UiBuilder::new().max_rect(content));
        row(&mut row_ui, i)
    });
    if let (Some(from), Some((slot, top))) = (from, slot) {
        let to = if slot > from { slot - 1 } else { slot };
        if ui.ctx().drag_stopped_id().is_some() {
            // Escape also ends a drag, without moving the row.
            let cancelled = ui.input(|input| input.key_pressed(Key::Escape));
            moved = (to != from && !cancelled).then_some((from, to));
        } else if to != from {
            let y =
                (top + slot as f32 * row_height).clamp(visible.top() + 1.0, visible.bottom() - 1.0);
            let stroke = Stroke::new(theme::LINE, HIGHLIGHT);
            let painter = ui.painter_at(visible);
            painter.hline(visible.x_range().shrink(MARGIN / 2.0), y, stroke);
            glow(&painter, pos2(visible.left() + MARGIN / 2.0, y), 9.0, 1.0);
        }
    }
    moved
}
