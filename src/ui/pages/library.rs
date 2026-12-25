//! The library: artists, albums and playlists with the search.

use eframe::egui::Ui;

use super::selection::{Media, MediaList};
use super::{Entry, Pages, header, more_button, note, playable_entries, tool};
use crate::i18n::{tr, tr_args, tr_n};
use crate::library::Library;
use crate::ui::context::{PageContext, Request};
use crate::ui::icons::Icon;
use crate::ui::shell::Page;
use crate::ui::widgets::{self, IconButton, menu_item};

const TABS: [Page; 3] = [Page::Artists, Page::Albums, Page::Playlists];

/// Such as "32 tracks · 1 sources", or what the library is doing.
pub fn library_status(library: &Library) -> String {
    if library.indexing_scan() {
        tr("Updating library…").to_owned()
    } else if library.scanning() {
        tr("Scanning sources…").to_owned()
    } else {
        let tracks = library.track_count().to_string();
        let sources = library.active_source_count().to_string();
        tr_args("%1 tracks · %2 sources", &[&tracks, &sources])
    }
}

impl Pages {
    pub(super) fn library_page(
        &mut self,
        ui: &mut Ui,
        cx: &mut PageContext,
        entry: &Entry,
        page: Page,
    ) {
        let selectable = page != Page::Playlists;
        let status = library_status(cx.library);
        header(ui, tr("Library"), &status, |ui| {
            if !self.selection.active {
                more_button(ui, |ui| {
                    if cx.library.download().is_some() && menu_item(ui, tr("Track download status"))
                    {
                        cx.requests.push(Request::ShowDownload);
                    }
                    if page == Page::Playlists && menu_item(ui, tr("New playlist")) {
                        self.ask_new_playlist();
                    }
                    if cx.library.track_count() > 0 && menu_item(ui, tr("Shuffle all")) {
                        cx.player.play_shuffled(cx.library.all_items(), cx.library);
                    }
                    if self.selection.has_rows() && menu_item(ui, tr("Select multiple")) {
                        self.selection.active = true;
                    }
                });
                if page == Page::Playlists && tool(ui, Icon::Add, tr("New playlist")) {
                    self.ask_new_playlist();
                }
                if page == Page::Albums {
                    self.grid_button(ui);
                }
            }
            if cx.library.scanning() {
                widgets::spinner(ui, 20.0);
            }
        });
        if selectable {
            let field = widgets::search_field(ui, &mut self.filter, tr("Artist, album or track"));
            if std::mem::take(&mut self.focus_search) {
                field.request_focus();
            }
            self.to_top |= field.changed();
        }
        let labels = TABS.map(Page::title);
        let open = TABS.iter().position(|tab| *tab == page).unwrap_or(0);
        if let Some(tab) = widgets::tabs(ui, &labels, open) {
            cx.requests.push(Request::OpenPage(TABS[tab]));
        }

        let library = &*cx.library;
        let (artists, albums, playlists);
        let count = match page {
            Page::Artists => {
                artists = library.artists(&self.filter);
                self.selection.follow(&artists);
                self.count_line(ui, library, tr_n("%n artist(s)", artists.len()), true);
                if !artists.is_empty() {
                    let list = self.media_list(&entry.salt, artists.len(), false);
                    let media = |i: usize| Media {
                        cover: Some(artists[i].cover.clone()),
                        title: artists[i].label.clone(),
                        subtitle: [
                            tr_n("%n album(s)", artists[i].albums),
                            tr_n("%n track(s)", artists[i].tracks),
                        ]
                        .join(" · "),
                    };
                    let items = |library: &Library, i: usize| library.artist_items(&artists[i].id);
                    if let Some(i) = list.show(ui, cx, media, items) {
                        let id = artists[i].id.clone();
                        cx.requests.push(Request::OpenArtist(id));
                    }
                }
                artists.len()
            }
            Page::Albums => {
                albums = library.albums(&self.filter);
                self.selection.follow(&albums);
                self.count_line(ui, library, tr_n("%n album(s)", albums.len()), true);
                if !albums.is_empty() {
                    let list = self.media_list(&entry.salt, albums.len(), true);
                    let media = |i: usize| {
                        let album = &albums[i];
                        let detail = match album.year {
                            ..=0 => tr_n("%n track(s)", album.tracks),
                            year => year.to_string(),
                        };
                        Media {
                            cover: Some(album.cover.clone()),
                            title: album.label.clone(),
                            subtitle: [album.artist_label.as_str(), &detail].join(" · "),
                        }
                    };
                    let items = |library: &Library, i: usize| library.album_items(&albums[i].key);
                    if let Some(i) = list.show(ui, cx, media, items) {
                        let key = albums[i].key.clone();
                        cx.requests.push(Request::OpenAlbum(key));
                    }
                }
                albums.len()
            }
            _ => {
                playlists = library.playlists();
                self.selection = Default::default();
                let text = tr_n("%n playlist(s)", playlists.len());
                self.count_line(ui, library, text, false);
                if !playlists.is_empty() {
                    let list = MediaList {
                        selection: None,
                        ..self.media_list(&entry.salt, playlists.len(), false)
                    };
                    let media = |i: usize| Media {
                        cover: None,
                        title: playlists[i].name.clone(),
                        subtitle: tr_n("%n track(s)", playlists[i].count),
                    };
                    let items =
                        |library: &Library, i: usize| playable_entries(library, playlists[i].id);
                    if let Some(i) = list.show(ui, cx, media, items) {
                        cx.requests.push(Request::OpenPlaylist(playlists[i].id));
                    }
                }
                playlists.len()
            }
        };
        let library = &*cx.library;
        if count == 0 && !library.scanning() {
            let (text, hint) = if page == Page::Playlists {
                ("No playlists yet", "Choose New playlist to create one")
            } else if library.track_count() > 0 {
                ("Nothing matches", "")
            } else if library.active_source_count() > 0 {
                (
                    "No supported music files found",
                    "Open Sources to add music",
                )
            } else if library.source_count() > 0 {
                ("All sources are switched off", "Open Sources to add music")
            } else {
                ("No music sources yet", "Open Sources to add music")
            };
            widgets::empty_state(ui, tr(text), tr(hint));
        }
    }

    pub(super) fn grid_button(&mut self, ui: &mut Ui) {
        let button = IconButton::new(Icon::Grid, tr("Show as a grid"));
        if ui.add(button.toggle(self.grid)).clicked() {
            self.grid = !self.grid;
        }
    }

    pub(super) fn media_list<'a>(
        &'a mut self,
        salt: &'a str,
        count: usize,
        grid: bool,
    ) -> MediaList<'a> {
        MediaList {
            salt,
            count,
            grid: grid && self.grid,
            to_top: std::mem::take(&mut self.to_top),
            selection: Some(&mut self.selection),
        }
    }

    fn count_line(&self, ui: &mut Ui, library: &Library, mut text: String, filtered: bool) {
        if filtered && !self.filter.is_empty() {
            text += " · ";
            text += &tr_args("matching “%1”", &[&self.filter]);
        }
        note(ui, &text);
        let unavailable = library.unavailable_folders();
        if unavailable > 0 {
            let count = unavailable.to_string();
            note(ui, &tr_args("Unavailable folders: %1", &[&count]));
        }
    }
}
