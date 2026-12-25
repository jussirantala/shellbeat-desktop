//! SQLite cache of scan results. The file is shared with the playlists; use one `Database` per thread.

use std::path::{MAIN_SEPARATOR, Path};
use std::time::Duration;

use rusqlite::{Connection, Result, TransactionBehavior, params};

use crate::model::Track;

/// Bump it when tag reading changes: the old rows stay visible, and the next scan reads their files again.
const SCHEMA_VERSION: i64 = 1;

/// Opens the shared library file. WAL lets a reader and the scan's writer work at the same time. Write transactions take
/// their lock at the start, so they wait for the busy timeout instead of failing halfway.
pub(crate) fn connect(path: &Path) -> Result<Connection> {
    let mut connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(10))?;
    // Not fatal: without WAL the connections only wait for each other more often.
    let _ = connection.pragma_update(None, "journal_mode", "WAL");
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.set_transaction_behavior(TransactionBehavior::Immediate);
    // Tags are stored as JSON, so a new `Track` field needs no migration.
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS tracks (source TEXT NOT NULL, path TEXT NOT NULL, \
         track TEXT NOT NULL, PRIMARY KEY (source, path))",
    )?;
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < SCHEMA_VERSION {
        let transaction = connection.transaction()?;
        transaction.execute(
            "UPDATE tracks SET track = json_set(track, '$.has_audio_properties', json('false')) WHERE json_valid(track)",
            [],
        )?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.commit()?;
    }
    Ok(connection)
}

pub struct Database {
    connection: Connection,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let connection = connect(path)?;
        Ok(Self { connection })
    }

    /// The tracks of every source, ordered by source and path. An unreadable row is left out; the next scan replaces it.
    pub fn load_tracks(&self) -> Result<Vec<Track>> {
        let mut query = self
            .connection
            .prepare("SELECT source, path, track FROM tracks ORDER BY source, path")?;
        let rows = query.query_map([], |row| {
            let (source_id, path) = (row.get(0)?, row.get(1)?);
            let track = serde_json::from_str(&row.get::<_, String>(2)?).ok();
            Ok(track.map(|track| Track {
                source_id,
                path,
                ..track
            }))
        })?;
        rows.filter_map(Result::transpose).collect()
    }

    /// Makes `tracks` the only tracks of the source; local files use the empty source id.
    pub fn replace_source_tracks(&mut self, source_id: &str, tracks: &[Track]) -> Result<()> {
        let transaction = self.connection.transaction()?;
        transaction.execute("DELETE FROM tracks WHERE source = ?", [source_id])?;
        {
            let mut insert = transaction
                .prepare("INSERT OR REPLACE INTO tracks (source, path, track) VALUES (?, ?, ?)")?;
            for track in tracks {
                let json = serde_json::to_string(track)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
                insert.execute(params![source_id, track.path, json])?;
            }
        }
        transaction.commit()
    }

    pub fn remove_source(&self, source_id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM tracks WHERE source = ?", [source_id])?;
        Ok(())
    }

    /// Removes the local tracks below the folder.
    pub fn remove_folder(&self, path: &str) -> Result<()> {
        let mut prefix = path.to_owned();
        if !prefix.ends_with(MAIN_SEPARATOR) {
            prefix.push(MAIN_SEPARATOR);
        }
        self.connection.execute(
            "DELETE FROM tracks WHERE source = '' AND substr(path, 1, length(?1)) = ?1",
            [prefix],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(source: &str, path: &str) -> Track {
        Track {
            source_id: source.into(),
            path: path.into(),
            title: "Title".into(),
            artist: "A, B".into(),
            artist_values: vec!["A".into(), "B".into()],
            artist_mbids: vec!["11111111-2222-3333-4444-555555555555".into()],
            year: 2006,
            duration_secs: 120,
            bitrate: 320_000,
            has_audio_properties: true,
            size: 5_000_000_000,
            mtime: 1_700_000_000,
            ..Track::default()
        }
    }

    #[test]
    fn an_older_tag_reader_makes_files_be_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("library.sqlite");
        let mut database = Database::open(&file).unwrap();
        let song = track("", "/a.mp3");
        let tracks = [song.clone(), track("", "/broken.mp3")];
        database.replace_source_tracks("", &tracks).unwrap();
        let read = |file: &Path| Database::open(file).unwrap().load_tracks().unwrap();
        assert!(read(&file).iter().all(|track| track.has_audio_properties));
        let old =
            "UPDATE tracks SET track = '{' WHERE path = '/broken.mp3'; PRAGMA user_version = 0";
        database.connection.execute_batch(old).unwrap();
        let expected = Track {
            has_audio_properties: false,
            ..song
        };
        assert_eq!(read(&file), [expected]);
    }

    fn paths(database: &Database) -> Vec<String> {
        let tracks = database.load_tracks().unwrap();
        tracks.into_iter().map(|track| track.path).collect()
    }

    #[test]
    fn stores_replaces_and_removes_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("library.sqlite");
        let mut database = Database::open(&file).unwrap();
        assert!(database.load_tracks().unwrap().is_empty());
        let separator = MAIN_SEPARATOR;
        let inside = format!("{separator}m{separator}Ä_%{separator}1.mp3");
        let sibling = format!("{separator}m{separator}Ä_%2{separator}1.mp3");
        // Rows come back sorted by path, and '\\' sorts after '2' while '/' sorts before it.
        let mut local = [track("", &inside), track("", &sibling)];
        local.sort_by(|a, b| a.path.cmp(&b.path));
        let remote = [track("srv", &inside)];
        database.replace_source_tracks("", &local).unwrap();
        database.replace_source_tracks("srv", &remote).unwrap();

        let reopened = Database::open(&file).unwrap();
        let all = [local.as_slice(), &remote].concat();
        assert_eq!(reopened.load_tracks().unwrap(), all);

        // Only local tracks inside the folder go, not a sibling with the same prefix.
        let folder = format!("{separator}m{separator}Ä_%");
        database.remove_folder(&folder).unwrap();
        assert_eq!(paths(&database), [sibling.as_str(), &inside]);
        database
            .replace_source_tracks("srv", &[track("srv", "/new.mp3")])
            .unwrap();
        assert_eq!(paths(&database), [sibling.as_str(), "/new.mp3"]);
        database.remove_source("srv").unwrap();
        assert_eq!(paths(&database), [sibling]);
    }

    #[test]
    fn unreadable_rows_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut database = Database::open(&dir.path().join("library.sqlite")).unwrap();
        database
            .replace_source_tracks("", &[track("", "/a.mp3")])
            .unwrap();
        database
            .connection
            .execute("INSERT INTO tracks VALUES ('', '/b.mp3', 'broken')", [])
            .unwrap();
        assert_eq!(paths(&database), ["/a.mp3"]);
    }
}
