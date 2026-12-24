//! Playlists in the library SQLite file, next to the scan cache.
//!
//! Entries refer to tracks by source id and path, so local and SFTP tracks can be mixed and an entry can outlive its
//! track. Positions stay contiguous (0..n). Use one `PlaylistStore` per thread.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Result, params};

use crate::database::connect;
use crate::model::TrackRef;

#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistInfo {
    pub id: i64,
    pub name: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaylistEntry {
    /// `orig` is not stored.
    pub track: TrackRef,
    /// Snapshot, used when the track is not in the library.
    pub duration_secs: u32,
}

pub struct PlaylistStore {
    connection: Connection,
}

/// Methods that return `Ok(false)` or `Ok(None)` changed nothing: the name was empty, or there is no such playlist or
/// position.
impl PlaylistStore {
    pub fn open(path: &Path) -> Result<Self> {
        let connection = connect(path)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS playlists (id INTEGER PRIMARY KEY AUTOINCREMENT, \
             name TEXT NOT NULL, created INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS playlist_items (playlist INTEGER NOT NULL \
             REFERENCES playlists(id) ON DELETE CASCADE, position INTEGER NOT NULL, \
             source TEXT NOT NULL, path TEXT NOT NULL, title TEXT NOT NULL, artist TEXT NOT NULL, \
             duration INTEGER NOT NULL, PRIMARY KEY (playlist, position));",
        )?;
        Ok(Self { connection })
    }

    /// All playlists by name, ignoring case.
    pub fn playlists(&self) -> Result<Vec<PlaylistInfo>> {
        let mut query = self.connection.prepare(
            "SELECT p.id, p.name, (SELECT COUNT(*) FROM playlist_items i WHERE i.playlist = p.id) \
             FROM playlists p ORDER BY p.name COLLATE NOCASE, p.id",
        )?;
        let rows = query.query_map([], |row| {
            Ok(PlaylistInfo {
                id: row.get(0)?,
                name: row.get(1)?,
                count: row.get::<_, i64>(2)? as usize,
            })
        })?;
        rows.collect()
    }

    /// The id of the new playlist.
    pub fn create(&self, name: &str) -> Result<Option<i64>> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(None);
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        self.connection.execute(
            "INSERT INTO playlists (name, created) VALUES (?, ?)",
            params![name, now.map_or(0, |time| time.as_secs() as i64)],
        )?;
        Ok(Some(self.connection.last_insert_rowid()))
    }

    pub fn rename(&self, id: i64, name: &str) -> Result<bool> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(false);
        }
        let changed = self.connection.execute(
            "UPDATE playlists SET name = ? WHERE id = ?",
            params![name, id],
        )?;
        Ok(changed == 1)
    }

    /// Deletes the playlist and, through the foreign key, its entries.
    pub fn remove(&self, id: i64) -> Result<bool> {
        let changed = self
            .connection
            .execute("DELETE FROM playlists WHERE id = ?", [id])?;
        Ok(changed == 1)
    }

    pub fn name(&self, id: i64) -> Result<Option<String>> {
        name(&self.connection, id)
    }

    pub fn entries(&self, id: i64) -> Result<Vec<PlaylistEntry>> {
        entries(&self.connection, id)
    }

    pub fn append(&mut self, id: i64, added: &[PlaylistEntry]) -> Result<bool> {
        let transaction = self.connection.transaction()?;
        if name(&transaction, id)?.is_none() {
            return Ok(false);
        }
        let count = transaction.query_row(
            "SELECT COUNT(*) FROM playlist_items WHERE playlist = ?",
            [id],
            |row| row.get(0),
        )?;
        insert(&transaction, id, count, added)?;
        transaction.commit()?;
        Ok(true)
    }

    pub fn remove_at(&mut self, id: i64, position: usize) -> Result<bool> {
        self.edit(id, |list| {
            let found = position < list.len();
            if found {
                list.remove(position);
            }
            found
        })
    }

    /// Moves the entry at `from` so that it ends up at index `to`.
    pub fn move_entry(&mut self, id: i64, from: usize, to: usize) -> Result<bool> {
        self.edit(id, |list| {
            let found = from < list.len() && to < list.len();
            if found {
                let entry = list.remove(from);
                list.insert(to, entry);
            }
            found
        })
    }

    /// Rewrites all positions of one playlist, which is simple and fast enough for the sizes involved.
    fn edit(
        &mut self,
        id: i64,
        change: impl FnOnce(&mut Vec<PlaylistEntry>) -> bool,
    ) -> Result<bool> {
        let transaction = self.connection.transaction()?;
        let mut list = entries(&transaction, id)?;
        if !change(&mut list) {
            return Ok(false);
        }
        transaction.execute("DELETE FROM playlist_items WHERE playlist = ?", [id])?;
        insert(&transaction, id, 0, &list)?;
        transaction.commit()?;
        Ok(true)
    }
}

fn name(connection: &Connection, id: i64) -> Result<Option<String>> {
    connection
        .query_row("SELECT name FROM playlists WHERE id = ?", [id], |row| {
            row.get(0)
        })
        .optional()
}

fn entries(connection: &Connection, id: i64) -> Result<Vec<PlaylistEntry>> {
    let mut query = connection.prepare(
        "SELECT source, path, title, artist, duration FROM playlist_items WHERE playlist = ? \
         ORDER BY position",
    )?;
    let rows = query.query_map([id], |row| {
        Ok(PlaylistEntry {
            track: TrackRef {
                source: row.get(0)?,
                path: row.get(1)?,
                title: row.get(2)?,
                artist: row.get(3)?,
                orig: 0,
            },
            duration_secs: row.get(4)?,
        })
    })?;
    rows.collect()
}

fn insert(connection: &Connection, id: i64, first: i64, entries: &[PlaylistEntry]) -> Result<()> {
    let mut query = connection.prepare(
        "INSERT INTO playlist_items (playlist, position, source, path, title, artist, duration) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )?;
    for (position, entry) in (first..).zip(entries) {
        let track = &entry.track;
        query.execute(params![
            id,
            position,
            track.source,
            track.path,
            track.title,
            track.artist,
            entry.duration_secs
        ])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::model::Track;

    fn entry(source: &str, path: &str, title: &str) -> PlaylistEntry {
        PlaylistEntry {
            track: TrackRef {
                source: source.into(),
                path: path.into(),
                title: title.into(),
                artist: "Artist".into(),
                orig: 0,
            },
            duration_secs: 100,
        }
    }

    fn paths(store: &PlaylistStore, id: i64) -> Vec<String> {
        let entries = store.entries(id).unwrap();
        entries.into_iter().map(|entry| entry.track.path).collect()
    }

    #[test]
    fn playlists_are_edited_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("library.sqlite");
        let mut store = PlaylistStore::open(&file).unwrap();
        assert!(store.playlists().unwrap().is_empty());
        assert_eq!(store.create("  ").unwrap(), None);
        let a = store.create(" Road trip ").unwrap().unwrap();
        let b = store.create("alpha").unwrap().unwrap();
        let names = |store: &PlaylistStore| -> Vec<(String, usize)> {
            let lists = store.playlists().unwrap();
            lists.into_iter().map(|p| (p.name, p.count)).collect()
        };
        assert_eq!(
            names(&store),
            [("alpha".into(), 0), ("Road trip".into(), 0)]
        );

        // Local and SFTP entries mix; duplicates are allowed.
        let added = [
            entry("", "/m/1.mp3", "One"),
            entry("src-1", "/srv/2.flac", "Two"),
            entry("", "/m/3.mp3", "Three"),
            entry("", "/m/1.mp3", "One"),
        ];
        assert!(store.append(a, &added).unwrap());
        assert_eq!(store.entries(a).unwrap(), added);
        assert!(!store.append(9999, &added).unwrap());

        assert!(store.move_entry(a, 0, 2).unwrap());
        assert_eq!(
            paths(&store, a),
            ["/srv/2.flac", "/m/3.mp3", "/m/1.mp3", "/m/1.mp3"]
        );
        assert!(store.move_entry(a, 3, 0).unwrap());
        assert_eq!(
            paths(&store, a),
            ["/m/1.mp3", "/srv/2.flac", "/m/3.mp3", "/m/1.mp3"]
        );
        assert_eq!(store.entries(a).unwrap()[1].track.source, "src-1");
        assert!(!store.move_entry(a, 0, 9).unwrap() && !store.move_entry(a, 9, 0).unwrap());
        assert!(store.move_entry(a, 1, 1).unwrap());

        // Positions stay contiguous, so appending after a removal still works.
        assert!(store.remove_at(a, 0).unwrap());
        assert!(!store.remove_at(a, 3).unwrap());
        assert!(store.append(a, &[entry("", "/m/9.mp3", "")]).unwrap());
        assert_eq!(
            paths(&store, a),
            ["/srv/2.flac", "/m/3.mp3", "/m/1.mp3", "/m/9.mp3"]
        );
        assert_eq!(names(&store)[1].1, 4);

        assert!(store.rename(a, "Trip").unwrap());
        assert_eq!(store.name(a).unwrap().as_deref(), Some("Trip"));
        assert!(!store.rename(a, "").unwrap() && !store.rename(9999, "x").unwrap());
        assert!(store.remove(a).unwrap() && !store.remove(a).unwrap());
        assert!(store.entries(a).unwrap().is_empty() && store.name(a).unwrap().is_none());

        // An entry does not depend on the library.
        let gone = [entry("removed-source", "/gone.mp3", "Gone")];
        assert!(store.append(b, &gone).unwrap());
        drop(store);
        let store = PlaylistStore::open(&file).unwrap();
        assert_eq!(names(&store), [("alpha".into(), 1)]);
        assert_eq!(store.entries(b).unwrap(), gone);
    }

    /// The scan cache and the playlists share one file; writes from both at once must all succeed.
    #[test]
    fn shared_file_takes_writes_from_two_threads() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shared.sqlite");
        let mut store = PlaylistStore::open(&file).unwrap();
        let id = store.create("Shared").unwrap().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut database = Database::open(&file).unwrap();
                for round in 0..40 {
                    let batch: Vec<Track> = (0..50)
                        .map(|i| Track {
                            path: format!("/m/{i}.mp3"),
                            ..Track::default()
                        })
                        .collect();
                    let source = format!("srv{round}");
                    database.replace_source_tracks(&source, &batch).unwrap();
                }
            });
            for i in 0..40 {
                let added = [entry("", &format!("/p/{i}.mp3"), "")];
                assert!(store.append(id, &added).unwrap());
            }
        });
        assert_eq!(store.entries(id).unwrap().len(), 40);
        let database = Database::open(&file).unwrap();
        assert_eq!(database.load_tracks().unwrap().len(), 2000);
    }
}
