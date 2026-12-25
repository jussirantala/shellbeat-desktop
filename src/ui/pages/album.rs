//! The albums of one artist, and the tracks of one album.

use eframe::egui::{
    Align, Label, Layout, RichText, Sense, TextWrapMode, Ui, UiBuilder, Vec2, text::LayoutJob, vec2,
};

use super::selection::Media;
use super::{Entry, Pages, cover_art, entry as menu_entry, header, media_menu, more_button, tool};
use crate::i18n::{tr, tr_n};
use crate::library::Library;
use crate::model::TrackRef;
use crate::playback::format_time;
use crate::ui::context::{PageContext, Request};
use crate::ui::icons::Icon;
use crate::ui::theme::{self, GAP, HIGHLIGHT, MARGIN, SECONDARY};
use crate::ui::widgets::{self, Art, Lead, RowState, menu_item};

impl Pages {
    pub(super) fn artist_page(
        &mut self,
        ui: &mut Ui,
        cx: &mut PageContext,
        entry: &Entry,
        artist: &str,
        label: &str,
    ) {
        let albums = cx.library.artist_albums(artist);
        self.selection.follow(&albums);
        header(ui, label, &tr_n("%n album(s)", albums.len()), |ui| {
            self.back_button(ui, cx);
            if self.selection.active {
                return;
            }
            let any = !albums.is_empty();
            let mut play = false;
            let mut shuffle = false;
            more_button(ui, |ui| {
                play = menu_entry(ui, any, tr("Play all"));
                shuffle = menu_entry(ui, any, tr("Shuffle all"));
                if any && menu_item(ui, tr("Select multiple")) {
                    self.selection.active = true;
                }
            });
            if any {
                play |= tool(ui, Icon::Play, tr("Play all"));
                shuffle |= tool(ui, Icon::Shuffle, tr("Shuffle all"));
                self.grid_button(ui);
            }
            if play {
                let items = cx.library.artist_items(artist);
                cx.player.play_queue(items, 0, cx.library);
            } else if shuffle {
                let items = cx.library.artist_items(artist);
                cx.player.play_shuffled(items, cx.library);
            }
        });
        if albums.is_empty() {
            return widgets::empty_state(ui, tr("No albums"), "");
        }
        let media = |i: usize| {
            let tracks = tr_n("%n track(s)", albums[i].tracks);
            Media {
                cover: Some(albums[i].cover.clone()),
                title: albums[i].label.clone(),
                subtitle: match albums[i].year {
                    ..=0 => tracks,
                    year => format!("{year} · {tracks}"),
                },
            }
        };
        let items = |library: &Library, i: usize| library.album_items(&albums[i].key);
        let list = self.media_list(&entry.salt, albums.len(), true);
        if let Some(i) = list.show(ui, cx, media, items) {
            let key = albums[i].key.clone();
            cx.requests.push(Request::OpenAlbum(key));
        }
    }

    pub(super) fn album_page(
        &mut self,
        ui: &mut Ui,
        cx: &mut PageContext,
        entry: &Entry,
        key: &str,
        labels: &[String; 2],
    ) {
        let tracks = cx.library.tracks(key);
        self.selection.follow(&tracks);
        let any = !tracks.is_empty();
        let all = |library: &Library| library.album_items(key);
        header(ui, tr("Album"), "", |ui| {
            self.back_button(ui, cx);
            if self.selection.active {
                return;
            }
            let mut play = false;
            let mut shuffle = false;
            more_button(ui, |ui| {
                play = menu_entry(ui, any, tr("Play album"));
                shuffle = menu_entry(ui, any, tr("Shuffle album"));
                if menu_entry(ui, any, tr("Add to queue")) {
                    cx.player.add_to_queue(all(cx.library), cx.library);
                }
                if menu_entry(ui, any, tr("Add to playlist…")) {
                    cx.requests.push(Request::AddToPlaylist(all(cx.library)));
                }
                if any && menu_item(ui, tr("Select multiple")) {
                    self.selection.active = true;
                }
            });
            if any {
                play |= tool(ui, Icon::Play, tr("Play album"));
                shuffle |= tool(ui, Icon::Shuffle, tr("Shuffle album"));
            }
            if play {
                cx.player.play_queue(all(cx.library), 0, cx.library);
            } else if shuffle {
                cx.player.play_shuffled(all(cx.library), cx.library);
            }
        });
        album_summary(ui, cx, key, labels, tracks.len());

        let items = |_: &Library, i: usize| -> Vec<TrackRef> { vec![tracks[i].track.clone()] };
        let ui = &mut self.selection.bar(ui, cx, items);
        let scroll_to = std::mem::take(&mut self.to_top).then_some(0);
        let selection = &mut self.selection;
        let mut play = None;
        let row_height = theme::TRACK_ROW;
        widgets::virtual_list(
            ui,
            &entry.salt,
            tracks.len(),
            row_height,
            scroll_to,
            |ui, i| {
                let row = &tracks[i];
                let state = RowState {
                    current: cx.player.is_current(&row.track.source, &row.track.path),
                    selected: selection.contains(i),
                    unavailable: false,
                };
                let number = match row.number {
                    0 => "–".to_owned(),
                    number => format!("{number:02}"),
                };
                let lead = if state.current {
                    let running = cx.player.playing();
                    Lead::Equaliser { running }
                } else {
                    Lead::Text(&number)
                };
                let length = match row.duration_secs {
                    0 => String::new(),
                    seconds => format_time(u64::from(seconds) * 1000),
                };
                let response = widgets::track_row(ui, lead, &row.track.title, "", &length, state);
                if response.clicked() && !selection.click(ui.input(|input| input.modifiers), i) {
                    play = Some(i);
                }
                if !selection.active {
                    widgets::context_menu(&response, |ui| {
                        let track = || vec![row.track.clone()];
                        media_menu(ui, cx, |_| track(), Some(&row.track));
                    });
                }
                response
            },
        );
        if let Some(i) = play {
            cx.player.play_queue(all(cx.library), i, cx.library);
        }
    }
}

/// Cover, title, artist and length above the tracks.
fn album_summary(
    ui: &mut Ui,
    cx: &mut PageContext,
    key: &str,
    [title, artist]: &[String; 2],
    count: usize,
) {
    let album = cx.library.album(key).cloned();
    let side = (ui.available_height() * 0.24).clamp(94.0, 160.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), side), Sense::hover());
    let rect = rect.shrink2(vec2(MARGIN, 0.0));
    let (cover, text) = rect.split_left_right_at_x(rect.left() + side);
    let art = match &album {
        Some(album) => cover_art(cx, &album.cover),
        None => Art::Icon(Icon::Note),
    };
    art.paint(ui.painter(), cover);
    ui.add_space(MARGIN);

    let mut details = Vec::new();
    if let Some(album) = &album {
        details.extend((album.year > 0).then(|| album.year.to_string()));
    }
    details.push(tr_n("%n track(s)", count));
    if let Some(album) = &album {
        let seconds = album.duration_secs;
        details.extend((seconds > 0).then(|| format_time(seconds * 1000)));
    }
    let font = theme::light(theme::LARGE_SIZE);
    let width = text.width() - 2.0 * GAP;
    let mut job = LayoutJob::simple(title.clone(), font, HIGHLIGHT, width);
    job.wrap.max_rows = 3;
    let title = ui.painter().layout_job(job);
    let height = title.size().y + 48.0;
    let place = Align::Center.align_size_within_range(height, text.y_range());
    let text = text.with_min_x(text.left() + 2.0 * GAP);
    let builder = UiBuilder::new()
        .max_rect(text.with_min_y(place.min.max(text.top())))
        .layout(Layout::top_down(Align::Min));
    let mut ui = ui.new_child(builder);
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    ui.style_mut().wrap_mode = Some(TextWrapMode::Truncate);
    ui.label(title);
    ui.label(artist);
    let details = RichText::new(details.join(" · ")).small().color(SECONDARY);
    ui.add(Label::new(details));
}
