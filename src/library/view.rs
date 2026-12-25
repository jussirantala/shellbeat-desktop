//! What the lists show: the visible tracks with their artists and albums. Built on a worker thread, then only read.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::covers::{CoverRequest, folder_len};
use crate::grouping;
use crate::i18n::tr;
use crate::index::{AlbumIndex, album_credit, duplicate_winners, enabled_tracks};
use crate::model::{Track, TrackRef};

#[derive(Debug, Clone, PartialEq)]
pub struct ArtistRow {
    /// Group id for the other calls that take an artist.
    pub id: String,
    pub label: String,
    /// While filtering, only what matches is counted.
    pub albums: usize,
    pub tracks: usize,
    pub cover: Arc<CoverRequest>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlbumRow {
    pub key: String,
    pub label: String,
    pub artist_label: String,
    /// 0 when unknown.
    pub year: i32,
    pub tracks: usize,
    pub duration_secs: u64,
    pub cover: Arc<CoverRequest>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackRow {
    pub track: TrackRef,
    /// 0 when unknown.
    pub number: u32,
    pub duration_secs: u32,
}

#[derive(Default)]
pub(super) struct View {
    pub tracks: Vec<Track>,
    /// Tracks of enabled sources, before duplicates are hidden.
    pub enabled_tracks: usize,
    pub index: AlbumIndex,
    pub artists: Arc<Vec<ArtistRow>>,
    pub albums: Arc<Vec<AlbumRow>>,
    album_positions: HashMap<String, usize>,
    /// Source id and path to the row; a hidden duplicate has the row of the copy that is shown.
    rows: HashMap<String, HashMap<String, usize>>,
}

/// Everything a view depends on.
pub(super) struct ViewInput {
    pub local: Arc<Vec<Track>>,
    pub remote: Arc<Vec<Track>>,
    pub disabled_folders: Vec<String>,
    pub disabled_sources: HashSet<String>,
    pub hide_duplicates: bool,
}

impl View {
    pub fn build(input: &ViewInput) -> Self {
        let enabled =
            |tracks| enabled_tracks(tracks, &input.disabled_folders, &input.disabled_sources);
        let mut all = enabled(&input.local);
        all.extend(enabled(&input.remote));
        let winners = if input.hide_duplicates {
            duplicate_winners(&all)
        } else {
            (0..all.len()).collect()
        };
        let mut visible = vec![0; all.len()];
        let mut count = 0;
        for (i, &winner) in winners.iter().enumerate() {
            visible[i] = count;
            count += usize::from(winner == i);
        }
        let mut view = Self {
            enabled_tracks: all.len(),
            tracks: Vec::with_capacity(count),
            ..Self::default()
        };
        for (i, track) in all.into_iter().enumerate() {
            let row = visible[winners[i]];
            if let Some(paths) = view.rows.get_mut(&track.source_id) {
                paths.insert(track.path.clone(), row);
            } else {
                let paths = HashMap::from([(track.path.clone(), row)]);
                view.rows.insert(track.source_id.clone(), paths);
            }
            if winners[i] == i {
                view.tracks.push(track);
            }
        }
        view.index = AlbumIndex::rebuild(&view.tracks);
        let keys = view.index.keys();
        view.albums = Arc::new(keys.iter().map(|key| view.album_row(key)).collect());
        view.album_positions = keys.iter().cloned().zip(0..).collect();
        view.artists = Arc::new(view.artist_rows(None));
        view
    }

    fn album_row(&self, key: &str) -> AlbumRow {
        let rows = self.index.rows(key);
        let groups = self.index.artists();
        let duration = |&row: &usize| u64::from(self.tracks[row].duration_secs);
        AlbumRow {
            key: key.to_owned(),
            label: or_unknown(self.index.album_label(key), "Unknown album"),
            artist_label: or_unknown(groups.label(groups.credit(rows[0])), "Unknown artist"),
            year: self.index.album_year(key),
            tracks: rows.len(),
            duration_secs: rows.iter().map(duration).sum(),
            cover: Arc::new(self.cover_request(key, rows)),
        }
    }

    /// The first track of every folder is asked first (folder artwork is per folder), then more tracks in album order
    /// for embedded pictures.
    fn cover_request(&self, key: &str, rows: &[usize]) -> CoverRequest {
        const MAX_FOLDERS: usize = 8;
        const MAX_MEMBERS: usize = 12;
        let mut folders = HashSet::new();
        let (mut chosen, mut rest) = (Vec::new(), Vec::new());
        for &row in rows {
            let t = &self.tracks[row];
            let folder = (&t.source_id, &t.path[..folder_len(&t.source_id, &t.path)]);
            if folders.len() < MAX_FOLDERS && folders.insert(folder) {
                chosen.push(row);
            } else if rest.len() < MAX_MEMBERS {
                rest.push(row);
            }
        }
        chosen.extend(rest);
        chosen.truncate(MAX_MEMBERS);
        let first = &self.tracks[rows[0]];
        CoverRequest {
            album_key: key.to_owned(),
            members: chosen
                .into_iter()
                .map(|row| &self.tracks[row])
                .map(|t| (t.source_id.clone(), t.path.clone()))
                .collect(),
            artist: album_credit(first).to_owned(),
            album: first.album.clone(),
        }
    }

    /// The rows of all artists, or of those with a matching track. A row that matches in full is reused.
    fn artist_rows(&self, needle: Option<&str>) -> Vec<ArtistRow> {
        #[derive(Default)]
        struct Found<'a> {
            albums: HashSet<&'a str>,
            tracks: usize,
            first: usize,
        }
        let groups = self.index.artists();
        let mut found: HashMap<&str, Found> = HashMap::new();
        for row in 0..self.tracks.len() {
            if needle.is_some_and(|needle| !self.index.matches(row, needle)) {
                continue;
            }
            for id in groups.performers(row) {
                let artist = found.entry(id).or_insert_with(|| Found {
                    first: row,
                    ..Found::default()
                });
                artist.albums.insert(self.index.key_for_row(row));
                artist.tracks += 1;
            }
        }
        let row = |id: &str, artist: &Found| ArtistRow {
            id: id.to_owned(),
            label: or_unknown(groups.label(id), "Unknown artist"),
            albums: artist.albums.len(),
            tracks: artist.tracks,
            cover: self.albums[self.album_positions[self.index.key_for_row(artist.first)]]
                .cover
                .clone(),
        };
        if needle.is_some() {
            let rows = self.artists.iter().filter_map(|full| {
                let artist = found.get(full.id.as_str())?;
                Some(if artist.tracks == full.tracks {
                    full.clone()
                } else {
                    row(&full.id, artist)
                })
            });
            rows.collect()
        } else {
            let rows = groups.listed().iter();
            rows.filter_map(|id| Some(row(id, found.get(id.as_str())?)))
                .collect()
        }
    }

    pub fn filtered_artists(&self, filter: &str) -> Vec<ArtistRow> {
        self.artist_rows(Some(&grouping::key(filter)))
    }

    pub fn filtered_albums(&self, filter: &str) -> Vec<AlbumRow> {
        let needle = grouping::key(filter);
        let matches = |album: &&AlbumRow| {
            let mut rows = self.index.rows(&album.key).iter();
            rows.any(|&row| self.index.matches(row, &needle))
        };
        self.albums.iter().filter(matches).cloned().collect()
    }

    pub fn album(&self, key: &str) -> Option<&AlbumRow> {
        Some(&self.albums[*self.album_positions.get(key)?])
    }

    pub fn artist_albums(&self, artist: &str) -> Vec<AlbumRow> {
        let keys = self.index.keys_for_artist(artist).iter();
        keys.filter_map(|key| self.album(key)).cloned().collect()
    }

    pub fn album_tracks(&self, key: &str) -> Vec<TrackRow> {
        let rows = self.index.rows(key).iter().map(|&row| &self.tracks[row]);
        rows.map(|track| TrackRow {
            track: track_ref(track),
            number: track.number,
            duration_secs: track.duration_secs,
        })
        .collect()
    }

    pub fn row_of(&self, source: &str, path: &str) -> Option<usize> {
        self.rows.get(source)?.get(path).copied()
    }

    pub fn track(&self, source: &str, path: &str) -> Option<&Track> {
        self.row_of(source, path).map(|row| &self.tracks[row])
    }

    pub fn items(&self, rows: &[usize]) -> Vec<TrackRef> {
        rows.iter()
            .map(|&row| track_ref(&self.tracks[row]))
            .collect()
    }
}

pub(super) fn or_unknown(label: &str, unknown: &str) -> String {
    if label.is_empty() { tr(unknown) } else { label }.to_owned()
}

pub(super) fn track_ref(track: &Track) -> TrackRef {
    TrackRef {
        source: track.source_id.clone(),
        path: track.path.clone(),
        title: track.title.clone(),
        artist: track.artist.clone(),
        orig: 0,
    }
}

/// The tracks without repetitions, for a selection of several rows that may overlap.
pub fn unique_items(items: Vec<TrackRef>) -> Vec<TrackRef> {
    let mut seen = HashSet::new();
    let mut result = items;
    result.retain(|item| seen.insert((item.source.clone(), item.path.clone())));
    result
}
