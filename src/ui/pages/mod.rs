//! The pages of the application and the way between them.

mod album;
pub mod dialogs;
mod library;
pub mod lyrics;
mod queue;
mod selection;
pub mod server_form;
pub mod settings;
pub mod setup;
#[cfg(test)]
mod setup_tests;
pub mod sources;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{
    Align, Context, Frame, Label, Layout, Margin, Rect, RichText, Ui, UiBuilder, Vec2, pos2, vec2,
};

use super::context::{PageContext, Request};
use super::icons::Icon;
use super::shell::Page;
use super::theme::{MARGIN, SECONDARY};
use super::widgets::{self, Art, Countdown, IconButton, UndoBar, menu_item};
use crate::covers::CoverRequest;
use crate::i18n::tr;
use crate::library::{Library, LibraryEvent};
use crate::model::TrackRef;
pub use library::library_status;
use selection::Selection;
use settings::SettingsPage;
use sources::SourcesPage;

/// Pages to go back to; older ones are forgotten.
const MAX_HISTORY: usize = 64;

#[derive(Debug, Clone, PartialEq)]
enum View {
    Page(Page),
    Artist {
        id: String,
        label: String,
    },
    /// Title and artist are kept for an album that a rescan takes away.
    Album {
        key: String,
        labels: [String; 2],
    },
    Playlist {
        id: i64,
        name: String,
    },
}

/// A visited page. egui keeps the scroll position under its `salt`.
#[derive(Debug, Clone)]
struct Entry {
    view: View,
    salt: String,
    /// The result of an export, under the header.
    note: String,
}

/// What an undo bar announces.
#[derive(Debug, Clone)]
enum Pending {
    ClearQueue,
    /// Shown row and its track.
    RemoveQueued(usize, TrackRef),
    /// Playlist and position.
    RemoveEntry(i64, usize),
    DeletePlaylist(i64),
}

#[derive(Debug, Clone, Copy)]
enum NameFor {
    NewPlaylist,
    Rename(i64),
    /// A playlist with every entry of the queue.
    Queue,
}

struct NameDialog {
    purpose: NameFor,
    name: String,
    opened: bool,
}

pub struct Pages {
    stack: Vec<Entry>,
    serial: u64,
    filter: String,
    /// Albums are shown as a grid of covers.
    pub grid: bool,
    /// Where playlists are exported to.
    pub export_folder: Option<PathBuf>,
    selection: Selection,
    to_top: bool,
    focus_search: bool,
    pending: Option<(UndoBar, Pending)>,
    naming: Option<NameDialog>,
    sources: SourcesPage,
    settings: SettingsPage,
}

impl Default for Pages {
    fn default() -> Self {
        let mut pages = Self {
            stack: Vec::new(),
            serial: 0,
            filter: String::new(),
            grid: false,
            export_folder: Library::export_directory(),
            selection: Selection::default(),
            to_top: false,
            focus_search: false,
            pending: None,
            naming: None,
            sources: SourcesPage::default(),
            settings: SettingsPage::default(),
        };
        pages.open(Page::default());
        pages
    }
}

impl Pages {
    // ---- navigation

    /// Opens a page of the sidebar; the open one goes back to its top.
    pub fn open(&mut self, page: Page) {
        if self.view() == Some(&View::Page(page)) {
            self.to_top = true;
        } else {
            self.push(View::Page(page), format!("{page:?}"));
        }
    }

    /// An artist with a single album opens that album: the artist's page would only list it.
    pub fn open_artist(&mut self, artist: &str, library: &Library) {
        let albums = library.artist_albums(artist);
        if let [album] = albums.as_slice() {
            return self.open_album(&album.key, library);
        }
        let label = library.artist_label(artist);
        let id = artist.to_owned();
        self.open_new(View::Artist { id, label });
    }

    pub fn open_album(&mut self, key: &str, library: &Library) {
        let labels = library
            .album(key)
            .map(|album| [album.label.clone(), album.artist_label.clone()]);
        let labels = labels.unwrap_or_default();
        let key = key.to_owned();
        self.open_new(View::Album { key, labels });
    }

    pub fn open_playlist(&mut self, id: i64, library: &Library) {
        let name = library.playlist_name(id).unwrap_or_default();
        self.open_new(View::Playlist { id, name });
    }

    fn open_new(&mut self, view: View) {
        if self.view() != Some(&view) {
            self.serial += 1;
            self.push(view, format!("visit {}", self.serial));
        }
    }

    fn push(&mut self, view: View, salt: String) {
        self.to_top = false;
        self.stack.push(Entry {
            view,
            salt,
            note: String::new(),
        });
        if self.stack.len() > MAX_HISTORY {
            self.stack.remove(0);
        }
    }

    fn view(&self) -> Option<&View> {
        self.stack.last().map(|entry| &entry.view)
    }

    pub fn back(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
        }
    }

    /// Escape ends a selection before it leaves the page.
    pub fn escape(&mut self) {
        if self.selection.active {
            self.selection.cancel();
        } else {
            self.back();
        }
    }

    pub fn select_all(&mut self) {
        self.selection.select_all();
    }

    pub fn search(&mut self) {
        if !matches!(self.view(), Some(View::Page(Page::Artists | Page::Albums))) {
            self.open(Page::Artists);
        }
        self.focus_search = true;
    }

    /// The sidebar entry that the open page belongs to.
    pub fn section(&self) -> Page {
        for (depth, entry) in self.stack.iter().rev().enumerate() {
            match entry.view {
                View::Page(page) if depth == 0 => return page,
                View::Page(page @ (Page::Artists | Page::Albums)) => return page,
                View::Artist { .. } => return Page::Artists,
                View::Playlist { .. } if depth == 0 => return Page::Playlists,
                View::Album { .. } => {}
                _ => break,
            }
        }
        Page::Albums
    }

    // ---- drawing

    pub fn show(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        let Some(entry) = self.stack.last().cloned() else {
            return;
        };
        match &entry.view {
            View::Page(page @ (Page::Artists | Page::Albums | Page::Playlists)) => {
                self.library_page(ui, cx, &entry, *page);
            }
            View::Artist { id, label } => self.artist_page(ui, cx, &entry, id, label),
            View::Album { key, labels } => self.album_page(ui, cx, &entry, key, labels),
            other => {
                self.selection = Selection::default();
                match other {
                    View::Playlist { id, name } => {
                        let current = cx.library.playlist_name(*id);
                        let name = current.as_deref().unwrap_or(name);
                        self.playlist_page(ui, cx, &entry, *id, name);
                    }
                    View::Page(Page::Sources) => self.sources.show(ui, cx),
                    View::Page(Page::Settings) => self.settings.show(ui, cx),
                    _ => self.queue_page(ui, cx, &entry),
                }
            }
        }
    }

    pub fn event(&mut self, event: &LibraryEvent) {
        self.sources.event(event);
        self.settings.event(event);
    }

    /// The name dialog and the undo bar, above everything. `bottom` is the height of the player bar.
    pub fn show_notices(&mut self, ctx: &Context, cx: &mut PageContext, bottom: f32) {
        let ended = (self.pending.as_mut()).and_then(|(bar, _)| bar.show(ctx, bottom));
        match ended {
            Some(Countdown::Finished) => self.finish_pending(cx),
            Some(Countdown::Undone) => self.pending = None,
            None => {}
        }
        self.name_dialog(ctx, cx);
    }

    /// True while the undo bar is on the screen.
    pub fn announcing(&self) -> bool {
        self.pending.is_some()
    }

    fn back_button(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        if self.stack.len() > 1 && tool(ui, Icon::Back, tr("Back")) {
            cx.requests.push(Request::Back);
        }
    }

    // ---- names

    fn ask_new_playlist(&mut self) {
        self.ask_name(NameFor::NewPlaylist, String::new());
    }

    fn ask_name(&mut self, purpose: NameFor, name: String) {
        self.naming = Some(NameDialog {
            purpose,
            name,
            opened: false,
        });
    }

    fn name_dialog(&mut self, ctx: &Context, cx: &mut PageContext) {
        let Some(dialog) = &mut self.naming else {
            return;
        };
        let title = match dialog.purpose {
            NameFor::Rename(_) => tr("Rename playlist"),
            _ => tr("New playlist"),
        };
        let accepted = widgets::dialog(ctx, title, tr("Save"), tr("Cancel"), |ui| {
            let name = &mut dialog.name;
            let field = widgets::text_field(ui, tr("Name"), name, tr("Playlist name"), false);
            if !std::mem::replace(&mut dialog.opened, true) {
                field.request_focus();
            }
            !name.trim().is_empty()
        });
        let Some(accepted) = accepted else {
            return;
        };
        let name = dialog.name.trim().to_owned();
        let purpose = dialog.purpose;
        self.naming = None;
        if !accepted {
            return;
        }
        let saved = match purpose {
            NameFor::NewPlaylist => cx.library.create_playlist(&name).is_some(),
            NameFor::Rename(id) => cx.library.rename_playlist(id, &name),
            NameFor::Queue => {
                let id = cx.library.create_playlist(&name);
                id.is_some_and(|id| cx.library.add_to_playlist(id, cx.player.items()))
            }
        };
        if !saved {
            cx.toasts.push(tr("The playlist could not be saved"));
        }
    }

    // ---- announced removals

    /// Carries `pending` out after the countdown. An earlier one that still waits is carried out now.
    fn announce(&mut self, cx: &mut PageContext, text: &str, pending: Pending) {
        self.finish_pending(cx);
        self.pending = Some((UndoBar::new(text), pending));
    }

    pub fn finish_pending(&mut self, cx: &mut PageContext) {
        let Some((_, pending)) = self.pending.take() else {
            return;
        };
        match pending {
            Pending::ClearQueue => {
                cx.player.clear_queue(cx.library);
                if self.view() == Some(&View::Page(Page::Queue)) {
                    self.back();
                }
            }
            Pending::RemoveQueued(row, track) => {
                // Playback goes on during the countdown, so the queue may have changed.
                let is_it = |&index: &usize| {
                    let item = &cx.player.items()[index];
                    item.source == track.source && item.path == track.path
                };
                let rows = cx.player.visible_rows();
                let row = if rows.get(row).is_some_and(is_it) {
                    Some(row)
                } else {
                    rows.iter().position(is_it)
                };
                if let Some(row) = row {
                    cx.player.remove_visible(row, cx.library);
                }
            }
            Pending::RemoveEntry(id, position) => {
                if !cx.library.remove_from_playlist(id, position) {
                    cx.toasts.push(tr("The playlist could not be saved"));
                }
            }
            Pending::DeletePlaylist(id) => {
                if cx.library.delete_playlist(id) {
                    self.stack.retain(
                        |entry| !matches!(entry.view, View::Playlist { id: i, .. } if i == id),
                    );
                    if self.stack.is_empty() {
                        self.open(Page::Playlists);
                    }
                } else {
                    cx.toasts.push(tr("The playlist could not be saved"));
                }
            }
        }
    }
}

// ---- parts shared by the pages

/// The title of a page at the right and its buttons at the left.
fn header(ui: &mut Ui, title: &str, subtitle: &str, tools: impl FnOnce(&mut Ui)) {
    let all = ui.available_rect_before_wrap();
    let left = Rect::from_min_size(
        all.min + vec2(MARGIN - 8.0, 13.0),
        vec2(all.width() * 0.6, 36.0),
    );
    let builder = UiBuilder::new()
        .id_salt("tools")
        .max_rect(left)
        .layout(Layout::left_to_right(Align::Center));
    let mut row = ui.new_child(builder);
    row.spacing_mut().item_spacing = Vec2::ZERO;
    tools(&mut row);
    let title_rect = all.with_min_x(row.min_rect().right());
    let mut child = ui.new_child(UiBuilder::new().id_salt("title").max_rect(title_rect));
    let bottom = widgets::page_header(&mut child, title, subtitle)
        .rect
        .bottom();
    ui.advance_cursor_after_rect(Rect::from_min_max(all.min, pos2(all.right(), bottom)));
}

/// The menu of a page: what the phone app has in its pull-down menu.
fn more_button(ui: &mut Ui, add_items: impl FnOnce(&mut Ui)) {
    widgets::menu_button(
        ui,
        IconButton::new(Icon::More, tr("More actions")),
        add_items,
    );
}

fn tool(ui: &mut Ui, icon: Icon, label: &str) -> bool {
    ui.add(IconButton::new(icon, label)).clicked()
}

/// A menu entry that can be disabled.
pub(super) fn entry(ui: &mut Ui, enabled: bool, label: &str) -> bool {
    ui.add_enabled_ui(enabled, |ui| menu_item(ui, label)).inner
}

/// Small text over the width of the page.
fn note(ui: &mut Ui, text: &str) {
    let margin = Margin {
        bottom: 4,
        ..Margin::symmetric(MARGIN as i8, 0)
    };
    Frame::new().inner_margin(margin).show(ui, |ui| {
        ui.add(Label::new(RichText::new(text).small().color(SECONDARY)).wrap());
    });
}

fn cover_art(cx: &mut PageContext, cover: &Arc<CoverRequest>) -> Art {
    cx.covers
        .get(cx.library, cover)
        .map_or(Art::Icon(Icon::Note), Art::Image)
}

/// The entries of a playlist that are in the library.
fn playable_entries(library: &Library, id: i64) -> Vec<TrackRef> {
    let entries = library.playlist_entries(id);
    let playable = entries.iter().filter(|entry| entry.available);
    playable.map(|entry| entry.track.clone()).collect()
}

/// The menu of a track, album, artist or playlist. A single track can also be downloaded.
fn media_menu(
    ui: &mut Ui,
    cx: &mut PageContext,
    items: impl Fn(&Library) -> Vec<TrackRef>,
    track: Option<&TrackRef>,
) {
    if menu_item(ui, tr("Play")) {
        cx.player.play_queue(items(cx.library), 0, cx.library);
    }
    if menu_item(ui, tr("Play next")) {
        cx.player.play_next(items(cx.library), cx.library);
    }
    if menu_item(ui, tr("Add to queue")) {
        cx.player.add_to_queue(items(cx.library), cx.library);
    }
    if menu_item(ui, tr("Add to playlist…")) {
        cx.requests.push(Request::AddToPlaylist(items(cx.library)));
    }
    if let Some(track) = track {
        download_entry(ui, cx, track);
    }
}

/// Only for tracks that can be downloaded, and disabled while another download runs.
pub(super) fn download_entry(ui: &mut Ui, cx: &mut PageContext, track: &TrackRef) {
    if cx.library.can_download(&track.source, &track.path)
        && entry(ui, !cx.library.downloading(), tr("Download"))
    {
        cx.requests.push(Request::Download {
            source: track.source.clone(),
            path: track.path.clone(),
        });
    }
}
