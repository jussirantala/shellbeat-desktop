//! Lists of artists, albums and playlists, and the multiple selection of rows.

use std::any::Any;
use std::collections::BTreeSet;
use std::sync::Arc;

use eframe::egui::{Align, Layout, Modifiers, Response, RichText, Ui, UiBuilder, vec2};

use super::{cover_art, media_menu};
use crate::covers::CoverRequest;
use crate::i18n::{tr, tr_args};
use crate::library::{Library, unique_items};
use crate::model::TrackRef;
use crate::ui::context::{PageContext, Request};
use crate::ui::icons::Icon;
use crate::ui::theme::{HIGHLIGHT, MARGIN, MEDIA_ROW};
use crate::ui::widgets::{self, Art, RowState};

const BAR: f32 = 52.0;
const TILE: f32 = 156.0;

/// The rows picked in one list. It ends when the list changes.
#[derive(Default)]
pub struct Selection {
    pub active: bool,
    rows: BTreeSet<usize>,
    /// Where a range selected with Shift starts.
    anchor: Option<usize>,
    list: Option<Arc<dyn Any + Send + Sync>>,
    count: usize,
}

impl Selection {
    /// Call on every frame with the list that is shown.
    pub fn follow<T: Send + Sync + 'static>(&mut self, list: &Arc<Vec<T>>) {
        let same = |old: &Arc<dyn Any + Send + Sync>| {
            std::ptr::addr_eq(Arc::as_ptr(old), Arc::as_ptr(list))
        };
        if !self.list.as_ref().is_some_and(same) {
            *self = Self {
                count: list.len(),
                list: Some(list.clone()),
                ..Self::default()
            };
        }
    }

    pub fn has_rows(&self) -> bool {
        self.count > 0
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.rows.clear();
    }

    pub fn select_all(&mut self) {
        self.active = self.count > 0;
        self.rows = (0..self.count).collect();
    }

    pub fn contains(&self, row: usize) -> bool {
        self.rows.contains(&row)
    }

    /// False when the click should open the row instead.
    pub fn click(&mut self, modifiers: Modifiers, row: usize) -> bool {
        if modifiers.shift {
            let from = self.anchor.unwrap_or(row);
            self.rows.extend(from.min(row)..=from.max(row));
        } else if modifiers.command || self.active {
            if !self.rows.remove(&row) {
                self.rows.insert(row);
            }
        } else {
            self.anchor = Some(row);
            return false;
        }
        self.active = true;
        self.anchor = Some(row);
        true
    }

    /// Draws the bar under the list while rows are selected, and returns the room that is left for the list.
    pub fn bar(
        &mut self,
        ui: &mut Ui,
        cx: &mut PageContext,
        items: impl Fn(&Library, usize) -> Vec<TrackRef>,
    ) -> Ui {
        let all = ui.available_rect_before_wrap();
        let height = if self.active { BAR } else { 0.0 };
        let (list, bar) = all.split_top_bottom_at_y(all.bottom() - height);
        let list = ui.new_child(UiBuilder::new().id_salt("list").max_rect(list));
        if !self.active {
            return list;
        }
        let layout = Layout::right_to_left(Align::Center);
        let builder = UiBuilder::new()
            .id_salt("selection bar")
            .max_rect(bar.shrink2(vec2(MARGIN, 0.0)))
            .layout(layout);
        let mut ui = ui.new_child(builder);
        if ui.button(tr("Cancel")).clicked() {
            self.cancel();
        }
        let add = eframe::egui::Button::new(tr("Add to playlist…"));
        if ui.add_enabled(!self.rows.is_empty(), add).clicked() {
            let picked = self.rows.iter().flat_map(|&row| items(cx.library, row));
            let picked = unique_items(picked.collect());
            if !picked.is_empty() {
                cx.requests.push(Request::AddToPlaylist(picked));
                self.cancel();
            }
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            let count = self.rows.len().to_string();
            let text = tr_args("Selected: %1", &[&count]);
            ui.label(RichText::new(text).color(HIGHLIGHT));
        });
        list
    }
}

/// What a row of a media list shows; without a cover it is a playlist.
pub struct Media {
    pub cover: Option<Arc<CoverRequest>>,
    pub title: String,
    pub subtitle: String,
}

pub struct MediaList<'a> {
    pub salt: &'a str,
    pub count: usize,
    pub grid: bool,
    pub to_top: bool,
    /// None when the rows cannot be selected.
    pub selection: Option<&'a mut Selection>,
}

impl MediaList<'_> {
    /// Returns the row to open.
    pub fn show(
        self,
        ui: &mut Ui,
        cx: &mut PageContext,
        media: impl Fn(usize) -> Media,
        items: impl Fn(&Library, usize) -> Vec<TrackRef>,
    ) -> Option<usize> {
        let mut selection = self.selection;
        let mut list;
        let ui = match &mut selection {
            Some(selection) => {
                list = selection.bar(ui, cx, &items);
                &mut list
            }
            None => ui,
        };
        let mut opened = None;
        let mut cell = |ui: &mut Ui, index: usize, width: Option<f32>| -> Response {
            let row = media(index);
            let art = match &row.cover {
                Some(cover) => cover_art(cx, cover),
                None => Art::Icon(Icon::Playlist),
            };
            let state = RowState {
                selected: selection.as_ref().is_some_and(|s| s.contains(index)),
                ..RowState::default()
            };
            let response = match width {
                Some(width) => {
                    widgets::media_tile(ui, width, art, &row.title, &row.subtitle, state)
                }
                None => widgets::media_row(ui, art, &row.title, &row.subtitle, state),
            };
            if response.clicked() {
                let modifiers = ui.input(|input| input.modifiers);
                let selected = selection.as_mut().map(|s| s.click(modifiers, index));
                if selected != Some(true) {
                    opened = Some(index);
                }
            }
            if !selection.as_ref().is_some_and(|s| s.active) {
                widgets::context_menu(&response, |ui| {
                    media_menu(ui, cx, |library| items(library, index), None);
                });
            }
            response
        };
        let scroll_to = self.to_top.then_some(0);
        if !self.grid {
            widgets::virtual_list(ui, self.salt, self.count, MEDIA_ROW, scroll_to, |ui, i| {
                cell(ui, i, None)
            });
            return opened;
        }
        let inset = MARGIN - 6.0;
        let room = ui.available_width() - 2.0 * inset;
        let columns = ((room / TILE) as usize).max(1);
        let width = room / columns as f32;
        let salt = [self.salt, "grid"].join(" ");
        let lines = self.count.div_ceil(columns);
        // The arrow keys move between the lines of the grid and stay in the column of the focused tile.
        let column_id = ui.make_persistent_id((&salt, "column"));
        let column = ui.data(|data| data.get_temp::<usize>(column_id));
        let column = column.unwrap_or(0);
        widgets::virtual_list(ui, &salt, lines, width + 48.0, scroll_to, |ui, line| {
            let first = line * columns;
            let tiles = first..(first + columns).min(self.count);
            let layout = Layout::left_to_right(Align::Min);
            ui.with_layout(layout, |ui| {
                ui.add_space(inset);
                let responses: Vec<_> = tiles.map(|i| cell(ui, i, Some(width))).collect();
                let focused = responses.iter().position(Response::has_focus);
                if let Some(focused) = focused {
                    ui.data_mut(|data| data.insert_temp(column_id, focused));
                }
                let shown = focused.unwrap_or(column).min(responses.len() - 1);
                responses.into_iter().nth(shown).expect("a line has a tile")
            })
            .inner
        });
        opened
    }
}
