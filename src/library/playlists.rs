//! Playlists. Entries of sources that are switched off are hidden, but they stay in the playlist.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use directories::UserDirs;

use super::files::shown_path;
use super::{Library, LibraryEvent, cached};
use crate::i18n::{tr, tr_args};
use crate::m3u::{M3uEntry, build_m3u8, m3u_file_name, sftp_uri};
use crate::model::TrackRef;
use crate::playback::PlayerLibrary;
use crate::playlists::{PlaylistEntry, PlaylistStore};
use crate::settings::write_atomic;
use crate::tags::file_stem;

#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistRow {
    pub id: i64,
    pub name: String,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistEntryRow {
    /// For [`Library::remove_from_playlist`] and [`Library::move_playlist_entry`]; hidden entries leave gaps.
    pub position: usize,
    pub track: TrackRef,
    pub duration_secs: u32,
    /// False when the track is not in the library.
    pub available: bool,
}

impl Library {
    /// By name. A playlist with nothing but hidden entries is not listed.
    pub fn playlists(&self) -> Arc<Vec<PlaylistRow>> {
        cached(&mut self.cache.borrow_mut().playlists, "", || {
            let Some(store) = &self.playlists else {
                return Vec::new();
            };
            let any_off = !self.settings.disabled_folders.is_empty()
                || self.settings.sources.iter().any(|s| !s.enabled);
            let rows = store.playlists().unwrap_or_default().into_iter();
            rows.filter_map(|playlist| {
                let mut count = playlist.count;
                if any_off && count > 0 {
                    count = self.stored_entries(playlist.id, false).len();
                    if count == 0 {
                        return None;
                    }
                }
                Some(PlaylistRow {
                    id: playlist.id,
                    name: playlist.name,
                    count,
                })
            })
            .collect()
        })
    }

    pub fn playlist_name(&self, id: i64) -> Option<String> {
        self.playlists.as_ref()?.name(id).ok()?
    }

    pub fn playlist_entries(&self, id: i64) -> Arc<Vec<PlaylistEntryRow>> {
        cached(
            &mut self.cache.borrow_mut().entries,
            &id.to_string(),
            || self.entry_rows(id, false),
        )
    }

    /// The entries with their positions.
    fn stored_entries(&self, id: i64, with_hidden: bool) -> Vec<(usize, PlaylistEntry)> {
        let store = self.playlists.as_ref();
        let entries = store.and_then(|store| store.entries(id).ok());
        let entries = entries.unwrap_or_default().into_iter().enumerate();
        entries
            .filter(|(_, e)| with_hidden || !self.is_switched_off(&e.track.source, &e.track.path))
            .collect()
    }

    fn entry_rows(&self, id: i64, with_hidden: bool) -> Vec<PlaylistEntryRow> {
        let row = |(position, mut entry): (usize, PlaylistEntry)| {
            let available = self.refresh(&mut entry);
            let track = &mut entry.track;
            if track.title.is_empty() {
                track.title = file_stem(&shown_path(&track.source, &track.path)).to_owned();
            }
            PlaylistEntryRow {
                position,
                track: entry.track,
                duration_secs: entry.duration_secs,
                available,
            }
        };
        let entries = self.stored_entries(id, with_hidden);
        entries.into_iter().map(row).collect()
    }

    /// Takes the tags from the library; false when the track is not there.
    fn refresh(&self, entry: &mut PlaylistEntry) -> bool {
        let Some(track) = self.view.track(&entry.track.source, &entry.track.path) else {
            return false;
        };
        entry.track.title.clone_from(&track.title);
        entry.track.artist.clone_from(&track.artist);
        entry.duration_secs = track.duration_secs;
        true
    }

    /// The new playlist's id, `None` when the name is empty or it cannot be stored.
    pub fn create_playlist(&mut self, name: &str) -> Option<i64> {
        let id = self.playlists.as_ref()?.create(name).ok()??;
        self.emit(LibraryEvent::PlaylistsChanged);
        Some(id)
    }

    pub fn rename_playlist(&mut self, id: i64, name: &str) -> bool {
        self.edit_playlists(|store| store.rename(id, name))
    }

    pub fn delete_playlist(&mut self, id: i64) -> bool {
        self.edit_playlists(|store| store.remove(id))
    }

    /// Appends the tracks as given. For selected artists or albums that may overlap, use [`super::unique_items`] first.
    pub fn add_to_playlist(&mut self, id: i64, items: &[TrackRef]) -> bool {
        let entries = items.iter().filter(|item| !item.path.is_empty());
        let entries: Vec<_> = entries
            .map(|item| {
                let mut entry = PlaylistEntry {
                    track: item.clone(),
                    duration_secs: 0,
                };
                self.refresh(&mut entry);
                entry
            })
            .collect();
        self.edit_playlists(|store| store.append(id, &entries))
    }

    pub fn remove_from_playlist(&mut self, id: i64, position: usize) -> bool {
        self.edit_playlists(|store| store.remove_at(id, position))
    }

    /// Moves the entry so that it takes the position `to`.
    pub fn move_playlist_entry(&mut self, id: i64, from: usize, to: usize) -> bool {
        self.edit_playlists(|store| store.move_entry(id, from, to))
    }

    fn edit_playlists(
        &mut self,
        edit: impl FnOnce(&mut PlaylistStore) -> rusqlite::Result<bool>,
    ) -> bool {
        let changed = self
            .playlists
            .as_mut()
            .is_some_and(|store| edit(store).unwrap_or(false));
        if changed {
            self.emit(LibraryEvent::PlaylistsChanged);
        }
        changed
    }

    /// Where exported playlists go: "Shellbeat" in the user's documents.
    pub fn export_directory() -> Option<PathBuf> {
        let documents = UserDirs::new()?.document_dir()?.to_owned();
        Some(documents.join("Shellbeat"))
    }

    /// Writes an M3U8 file, also with hidden entries, and returns its path. The error is ready to show.
    pub fn export_playlist(&self, id: i64, folder: &Path) -> Result<PathBuf, String> {
        let name = self.playlist_name(id);
        let name = name.ok_or_else(|| tr("Playlist not found").to_owned())?;
        let entries = self.entry_rows(id, true).into_iter().filter_map(|entry| {
            let track = entry.track;
            let location = if track.source.is_empty() {
                track.path
            } else {
                let source = self.settings.source(&track.source)?; // removed: its address is unknown
                sftp_uri(&source.host, source.port, &track.path)
            };
            Some(M3uEntry {
                location,
                title: track.title,
                artist: track.artist,
                duration_secs: entry.duration_secs,
            })
        });
        let text = build_m3u8(&entries.collect::<Vec<_>>());
        fs::create_dir_all(folder).map_err(|_| {
            let folder = folder.display().to_string();
            tr_args("Could not create the folder %1", &[&folder])
        })?;
        let target = folder.join(m3u_file_name(&name));
        write_atomic(&target, text.as_bytes())
            .map_err(|_| tr("Could not write the file").to_owned())?;
        Ok(target)
    }
}
