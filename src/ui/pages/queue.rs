//! The play queue and the page of one playlist: numbered tracks that can be moved and removed.

use eframe::egui::{Key, Response, Ui};

use super::{
    Entry, NameFor, Pages, Pending, download_entry, entry as menu_entry, header, more_button, note,
    playable_entries, tool,
};
use crate::i18n::{tr, tr_args, tr_n};
use crate::model::TrackRef;
use crate::playback::PlayerLibrary;
use crate::ui::context::{PageContext, Request};
use crate::ui::icons::Icon;
use crate::ui::theme::TRACK_ROW;
use crate::ui::widgets::{self, Lead, RowState, menu_item};

struct Line {
    track: TrackRef,
    current: bool,
    available: bool,
    /// Whether the menu offers to move the entry behind the current one.
    play_next: bool,
}

enum RowAction {
    Open(usize),
    PlayNext(usize),
    /// From and to, as shown.
    Move(usize, usize),
    Remove(usize),
}

impl Pages {
    pub(super) fn queue_page(&mut self, ui: &mut Ui, cx: &mut PageContext, entry: &Entry) {
        let count = cx.player.visible_rows().len();
        header(ui, tr("Queue"), &tr_n("%n track(s)", count), |ui| {
            more_button(ui, |ui| {
                if menu_entry(ui, count > 0, tr("Save as playlist…")) {
                    self.ask_name(NameFor::Queue, String::new());
                }
                if menu_entry(ui, count > 0, tr("Clear queue")) {
                    self.announce(cx, tr("Clearing queue"), Pending::ClearQueue);
                }
            });
        });
        if count == 0 {
            let hint = "Use Play next or Add to queue from a track, album or artist";
            return widgets::empty_state(ui, tr("The queue is empty"), tr(hint));
        }
        let current = cx.player.current_index();
        let rows = cx.player.visible_rows();
        let current_row = current.and_then(|index| rows.binary_search(&index).ok());
        let line = |cx: &PageContext, row: usize| {
            let index = cx.player.visible_rows()[row];
            let track = cx.player.items()[index].clone();
            Line {
                current: Some(index) == current,
                available: cx.library.is_available(&track.source, &track.path),
                play_next: current_row.is_some_and(|at| row != at && row != at + 1),
                track,
            }
        };
        match self.track_rows(ui, cx, entry, count, line) {
            Some(RowAction::Open(row)) => {
                cx.player.jump_to_visible(row, cx.library);
                cx.requests.push(Request::Back);
            }
            Some(RowAction::PlayNext(row)) => cx.player.play_next_visible(row, cx.library),
            Some(RowAction::Move(from, to)) => cx.player.move_visible(from, to, cx.library),
            Some(RowAction::Remove(row)) => {
                let track = cx.player.items()[cx.player.visible_rows()[row]].clone();
                self.announce(cx, tr("Removing"), Pending::RemoveQueued(row, track));
            }
            None => {}
        }
    }

    pub(super) fn playlist_page(
        &mut self,
        ui: &mut Ui,
        cx: &mut PageContext,
        entry: &Entry,
        id: i64,
        name: &str,
    ) {
        let entries = cx.library.playlist_entries(id);
        let count = entries.len();
        let playable = entries.iter().any(|entry| entry.available);
        header(ui, name, &tr_n("%n track(s)", count), |ui| {
            self.back_button(ui, cx);
            let mut play = false;
            let mut shuffle = false;
            more_button(ui, |ui| {
                play = menu_entry(ui, playable, tr("Play"));
                shuffle = menu_entry(ui, playable, tr("Shuffle"));
                if menu_item(ui, tr("Rename")) {
                    self.ask_name(NameFor::Rename(id), name.to_owned());
                }
                if menu_entry(ui, count > 0, tr("Export as M3U8")) {
                    self.export(cx, id);
                }
                if menu_item(ui, tr("Delete playlist")) {
                    self.announce(cx, tr("Deleting playlist"), Pending::DeletePlaylist(id));
                }
            });
            if playable {
                play |= tool(ui, Icon::Play, tr("Play playlist"));
                shuffle |= tool(ui, Icon::Shuffle, tr("Shuffle playlist"));
            }
            if play {
                cx.player
                    .play_queue(playable_entries(cx.library, id), 0, cx.library);
            } else if shuffle {
                cx.player
                    .play_shuffled(playable_entries(cx.library, id), cx.library);
            }
        });
        if !entry.note.is_empty() {
            note(ui, &entry.note);
        }
        if count == 0 {
            let hint = "Add tracks from a track, album or artist menu";
            return widgets::empty_state(ui, tr("This playlist is empty"), tr(hint));
        }
        let line = |cx: &PageContext, row: usize| {
            let entry = &entries[row];
            Line {
                track: entry.track.clone(),
                current: (cx.player).is_current(&entry.track.source, &entry.track.path),
                available: entry.available,
                play_next: false,
            }
        };
        match self.track_rows(ui, cx, entry, count, line) {
            Some(RowAction::Open(row)) if entries[row].available => {
                let start = entries[..row].iter().filter(|entry| entry.available);
                let start = start.count();
                let items = playable_entries(cx.library, id);
                cx.player.play_queue(items, start, cx.library);
            }
            Some(RowAction::Move(from, to)) => {
                let (from, to) = (entries[from].position, entries[to].position);
                if !cx.library.move_playlist_entry(id, from, to) {
                    cx.toasts.push(tr("The playlist could not be saved"));
                }
            }
            Some(RowAction::Remove(row)) => {
                let position = entries[row].position;
                self.announce(cx, tr("Removing"), Pending::RemoveEntry(id, position));
            }
            _ => {}
        }
    }

    fn export(&mut self, cx: &PageContext, id: i64) {
        let Some(folder) = &self.export_folder else {
            return;
        };
        let note = match cx.library.export_playlist(id, folder) {
            Ok(path) => tr_args("Exported to %1", &[&path.display().to_string()]),
            Err(error) => tr_args("Export failed: %1", &[&error]),
        };
        if let Some(entry) = self.stack.last_mut() {
            entry.note = note;
        }
    }

    fn track_rows(
        &mut self,
        ui: &mut Ui,
        cx: &mut PageContext,
        entry: &Entry,
        count: usize,
        line: impl Fn(&PageContext, usize) -> Line,
    ) -> Option<RowAction> {
        // The rows stay as they are until a removal is carried out or undone.
        if matches!(
            self.pending,
            Some((_, Pending::RemoveQueued(..) | Pending::RemoveEntry(..)))
        ) {
            ui.disable();
        }
        let mut action = None;
        let row = |ui: &mut Ui, row: usize| -> Response {
            let line = line(cx, row);
            let state = RowState {
                current: line.current,
                selected: false,
                unavailable: !line.available,
            };
            let number = (row + 1).to_string();
            let lead = if line.current {
                let running = cx.player.playing();
                Lead::Equaliser { running }
            } else {
                Lead::Text(&number)
            };
            let track = &line.track;
            let title = if track.title.is_empty() {
                &track.path
            } else {
                &track.title
            };
            let subtitle = if line.available {
                &track.artist
            } else {
                tr("Not in the library")
            };
            let response = widgets::track_row(ui, lead, title, subtitle, "", state);
            if response.clicked() {
                action = Some(RowAction::Open(row));
            }
            let delete = |input: &eframe::egui::InputState| {
                input.key_pressed(Key::Delete) || input.key_pressed(Key::Backspace)
            };
            if response.has_focus() && ui.is_enabled() && ui.input(delete) {
                action = Some(RowAction::Remove(row));
            }
            widgets::context_menu(&response, |ui| {
                download_entry(ui, cx, track);
                if line.play_next && menu_item(ui, tr("Play next")) {
                    action = Some(RowAction::PlayNext(row));
                }
                if row > 0 && menu_item(ui, tr("Move up")) {
                    action = Some(RowAction::Move(row, row - 1));
                }
                if row + 1 < count && menu_item(ui, tr("Move down")) {
                    action = Some(RowAction::Move(row, row + 1));
                }
                if menu_item(ui, tr("Remove")) {
                    action = Some(RowAction::Remove(row));
                }
            });
            response
        };
        let scroll_to = std::mem::take(&mut self.to_top).then_some(0);
        if count > 1 {
            let moved = widgets::reorder_list(ui, &entry.salt, count, TRACK_ROW, scroll_to, row);
            action = moved.map(|(from, to)| RowAction::Move(from, to)).or(action);
        } else {
            widgets::virtual_list(ui, &entry.salt, count, TRACK_ROW, scroll_to, row);
        }
        action
    }
}
