use std::fs;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use tempfile::TempDir;

use super::*;
use crate::audio::tests::wav;
use crate::audio::{AudioPlayer, Feed, OutputDevice, OutputFormat, OutputStream};
use crate::database::Database;
use crate::model::{ScanMode, SftpSource};
use crate::playback::{Command, PlaybackPlan, Player, PlayerLibrary};
use crate::settings::{MemorySecrets, SecretKind, has_key, key_file_path, new_id};
use crate::source_connect::Address;
use crate::ssh::test_server::{PASS, TestServer, USER};

const LONG: Duration = Duration::from_secs(20);

struct Rig {
    library: Library,
    events: Vec<LibraryEvent>,
    woken: mpsc::Receiver<()>,
    secrets: Arc<MemorySecrets>,
    dir: TempDir,
}

/// Port 1 of this computer: nothing listens there, so connecting fails at once.
fn server(host: &str) -> SftpSource {
    SftpSource {
        id: new_id(),
        name: host.into(),
        host: host.into(),
        port: 1,
        user: "u".into(),
        root: "/m".into(),
        ..Default::default()
    }
}

fn track(path: &str, title: &str, artist: &str, album: &str, album_artist: &str) -> Track {
    Track {
        path: path.into(),
        title: title.into(),
        artist: artist.into(),
        album: album.into(),
        album_artist: album_artist.into(),
        number: 1,
        year: 2006,
        duration_secs: 120,
        has_audio_properties: true,
        ..Default::default()
    }
}

fn open(dir: TempDir, secrets: Arc<MemorySecrets>) -> Rig {
    let (sender, woken) = mpsc::channel();
    let sender = Mutex::new(sender);
    let library = Library::open(LibraryConfig {
        data_dir: dir.path().join("data"),
        cache_dir: dir.path().join("cache"),
        secrets: secrets.clone(),
        wake: Arc::new(move || {
            let _ = sender.lock().unwrap().send(());
        }),
    });
    let mut rig = Rig {
        library: library.unwrap(),
        events: Vec::new(),
        woken,
        secrets,
        dir,
    };
    rig.settle();
    rig
}

/// A library whose last run knew these sources and tracks.
fn rig(sources: Vec<SftpSource>, tracks: &[(&str, &[Track])]) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let settings = Settings {
        source_status: tracks
            .iter()
            .map(|(id, _)| (id.to_string(), SourceStatus::default()))
            .collect(),
        sources,
        ..Default::default()
    };
    settings.save(&data).unwrap();
    let mut database = Database::open(&database_path(&data)).unwrap();
    for (source, tracks) in tracks {
        database.replace_source_tracks(source, tracks).unwrap();
    }
    open(dir, Arc::default())
}

impl Rig {
    fn wait_until(&mut self, what: impl Fn(&Library, &[LibraryEvent]) -> bool) {
        let deadline = Instant::now() + LONG;
        loop {
            let events = self.library.poll();
            self.events.extend(events);
            if what(&self.library, &self.events) {
                return;
            }
            let _ = self.woken.recv_timeout(Duration::from_millis(50));
            assert!(Instant::now() < deadline, "{:?}", self.events);
        }
    }

    fn settle(&mut self) {
        self.wait_until(|library, _| !library.scanning() && !library.indexing);
    }

    fn restart(self) -> Rig {
        let Rig {
            library,
            secrets,
            dir,
            ..
        } = self;
        drop(library);
        open(dir, secrets)
    }

    fn switch(&mut self, id: &str, on: bool) {
        self.library.set_source_enabled(id, on);
        self.settle();
    }

    fn test(&mut self, draft: &SourceDraft) -> TestResult {
        self.events.clear();
        self.library.test_connection(draft).unwrap();
        assert!(self.library.testing());
        self.wait_until(|library, _| !library.testing());
        let finished = self.events.drain(..).find_map(|event| match event {
            LibraryEvent::TestFinished(result) => Some(*result),
            _ => None,
        });
        finished.unwrap()
    }
}

fn paths(items: &[TrackRef]) -> Vec<&str> {
    items.iter().map(|item| item.path.as_str()).collect()
}

fn track_paths(library: &Library, album: &str) -> Vec<String> {
    let rows = library.tracks(album);
    rows.iter().map(|row| row.track.path.clone()).collect()
}

fn entry_paths(library: &Library, playlist: i64) -> Vec<String> {
    let rows = library.playlist_entries(playlist);
    rows.iter().map(|row| row.track.path.clone()).collect()
}

fn item(source: &str, path: &str) -> TrackRef {
    TrackRef {
        source: source.into(),
        path: path.into(),
        ..Default::default()
    }
}

#[test]
fn browsing_downloads_and_playlists_follow_the_sources_that_are_on() {
    let (main, copy) = (server("127.0.0.1"), server("127.0.0.1"));
    let (main_id, copy_id) = (main.id.clone(), copy.id.clone());
    let (main_id, copy_id) = (main_id.as_str(), copy_id.as_str());
    let mix = |path, title, artist, credit| track(path, title, artist, "The Mix", credit);
    let best = Track {
        bitrate: 32,
        ..mix(
            "/mix/CD 1/1.mp3",
            "Opening song",
            "Singer",
            "Various Artists",
        )
    };
    let duplicate = Track {
        bitrate: 24,
        ..best.clone()
    };
    let second = Track {
        album: "THE MIX".into(),
        ..mix(
            "/mix/Disc 2/2.mp3",
            "Final song",
            "Guest",
            "Various Artists",
        )
    };
    let release = Track {
        year: 2010, // a known different year keeps the release apart
        ..mix(
            "/different-mix/1.mp3",
            "Opening song",
            "Singer",
            "Various Artists",
        )
    };
    let stone = |path: &str, size| Track {
        year: 0,
        duration_secs: 0,
        number: 0,
        size,
        ..track(
            path,
            "Tell It Like It Is",
            "Aaron Neville",
            "The Rolling Stone Magazines 50",
            "",
        )
    };
    let stones = [
        "/upload/Classic Soul/Tell It Like It Is.mp3",
        "/upload/The 500 Greatest/381 - Tell It Like It Is.mp3",
    ];
    let tracks = [
        track("/later/1.mp3", "Another song", "Singer", "Z Album", ""),
        second,
        mix("/other/1.mp3", "Different song", "Band", ""),
        best,
        release,
        mix("/explicit/1.mp3", "Explicit credit song", "Lead", "Lead"),
        mix("/no-credit/1.mp3", "No credit song", "Solo", ""),
        stone(stones[0], 4_352_000),
        stone(stones[1], 4_432_246),
        track("/hits/a/1.mp3", "Hit A", "Hitter A", "Greatest Hits", ""),
        track("/hits/b/1.mp3", "Hit B", "Hitter B", "Greatest Hits", ""),
    ];
    let mut rig = rig(
        vec![main, copy],
        &[(main_id, &tracks), (copy_id, &[duplicate])],
    );
    let lib = &rig.library;
    assert_eq!((lib.track_count(), lib.duplicates_hidden()), (10, 2));
    assert_eq!((lib.source_count(), lib.active_source_count()), (2, 2));

    // Albums and artists.
    let found = lib.albums("Final song");
    assert_eq!(found.len(), 1);
    let key = found[0].key.clone();
    assert_eq!((found[0].tracks, found[0].year), (2, 2006));
    assert_eq!(found[0].duration_secs, 240);
    assert_eq!(found[0].artist_label, "Various Artists");
    assert_eq!(
        track_paths(lib, &key),
        ["/mix/CD 1/1.mp3", "/mix/Disc 2/2.mp3"]
    );
    assert_eq!(lib.artist_albums("Guest"), found);
    assert_eq!(lib.albums("The Mix").len(), 5);
    assert_eq!(lib.albums("Opening song").len(), 2);
    assert!(Arc::ptr_eq(
        &lib.albums("The Mix"),
        &lib.albums(" The Mix ")
    ));
    let singer = lib.artists("  SINGER ");
    assert_eq!((singer.len(), singer[0].tracks), (1, 3));
    assert_eq!((singer[0].label.as_str(), singer[0].albums), ("Singer", 3));
    assert_eq!(
        lib.artist_albums(&singer[0].id),
        lib.artist_albums("sInGeR")
    );
    assert_eq!(lib.artist_label(&singer[0].id), "Singer");
    assert!(lib.artist_albums("No such artist").is_empty());
    let artist = lib.artist_items("Singer");
    assert_eq!(
        paths(&artist),
        ["/different-mix/1.mp3", "/mix/CD 1/1.mp3", "/later/1.mp3"]
    );
    assert_eq!(lib.all_items().len(), 10);
    // A hidden copy leads to the one that is shown.
    let info = lib.track_info(copy_id, "/mix/CD 1/1.mp3").unwrap();
    assert_eq!((info.album_key.as_str(), info.bitrate), (key.as_str(), 32));
    let neville = lib.artist_albums("Aaron Neville");
    assert_eq!((neville.len(), neville[0].tracks), (1, 1));
    let hidden = lib.track_info(main_id, stones[1]).unwrap();
    assert_eq!(hidden.album_key, neville[0].key);
    assert_eq!(
        lib.cover_for_track(main_id, stones[1]),
        Some(neville[0].cover.clone())
    );
    assert_ne!(
        lib.artist_albums("Hitter A")[0].key,
        lib.artist_albums("Hitter B")[0].key
    );

    // Playlists keep what is added on purpose; overlapping selections can be made unique first.
    let album = lib.album_items(&key);
    let overlapping = [album.clone(), artist.clone()].concat();
    assert_eq!(unique_items(overlapping).len(), 4);
    let list = rig.library.create_playlist("Group selections").unwrap();
    assert!(rig.library.add_to_playlist(list, &album));
    assert!(rig.library.add_to_playlist(list, &artist));
    let expected = [
        "/mix/CD 1/1.mp3",
        "/mix/Disc 2/2.mp3",
        "/different-mix/1.mp3",
        "/mix/CD 1/1.mp3",
        "/later/1.mp3",
    ];
    assert_eq!(entry_paths(&rig.library, list), expected);

    // Downloads.
    let folder = rig.dir.path().to_owned();
    let first = "/mix/CD 1/1.mp3";
    assert!(rig.library.can_download(main_id, first));
    assert!(!rig.library.can_download("removed", first));
    assert!(!rig.library.can_download(main_id, "/missing.mp3"));
    let missing = folder.join("missing");
    assert_eq!(
        rig.library.download_track(main_id, first, &missing, false),
        Err("Choose a writable download folder.".into())
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir(&missing).unwrap();
        fs::set_permissions(&missing, fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(
            rig.library.download_track(main_id, first, &missing, false),
            Err("Choose a writable download folder.".into())
        );
    }

    // Switched off: hidden at once, without a scan.
    rig.library.set_source_enabled(main_id, false);
    assert!(!rig.library.scanning() && !rig.library.can_download(main_id, first));
    rig.settle();
    assert_eq!(rig.library.albums("").len(), 1);
    assert!(
        rig.library
            .download_track(main_id, first, &folder, false)
            .is_err()
    );
    assert!(rig.library.download().is_none());
    let copy_key = rig.library.albums("")[0].key.clone();
    assert!(rig.library.tracks(&key).is_empty());
    let copied = rig.library.album_items(&copy_key);
    assert!(rig.library.add_to_playlist(list, &copied));
    let entries = rig.library.playlist_entries(list);
    assert_eq!((entries.len(), entries[0].position), (1, expected.len()));
    assert!(rig.library.is_switched_off(main_id, first));
    assert!(!rig.library.is_switched_off(copy_id, first));
    assert!(!rig.library.is_switched_off("removed", "/x"));
    rig.switch(main_id, true);
    assert_eq!(entry_paths(&rig.library, list).len(), expected.len() + 1);

    // Playlists with only hidden entries are not listed, but nothing is lost.
    let count = |library: &Library, id| {
        let rows = library.playlists();
        rows.iter().find(|row| row.id == id).map(|row| row.count)
    };
    let mut create = |name: &str, items: &[TrackRef]| {
        let id = rig.library.create_playlist(name).unwrap();
        assert!(rig.library.add_to_playlist(id, items));
        id
    };
    let empty = create("Nothing in it", &[]);
    let only_main = create("Only main", &[item(main_id, "/other/1.mp3")]);
    let gone = create("Missing file", &[item(copy_id, "/gone/missing.mp3")]);
    let mixed = create(
        "Mixed",
        &[
            item(main_id, "/other/1.mp3"),
            item(copy_id, first),
            item(main_id, "/explicit/1.mp3"),
            item(copy_id, "/gone/missing.mp3"),
        ],
    );
    assert_eq!(count(&rig.library, mixed), Some(4));
    rig.switch(main_id, false);
    let lib = &mut rig.library;
    assert_eq!(count(lib, only_main), None);
    assert_eq!(count(lib, empty), Some(0));
    assert_eq!(count(lib, gone), Some(1));
    assert_eq!(count(lib, mixed), Some(2));
    assert_eq!(lib.playlist_name(only_main).as_deref(), Some("Only main"));
    assert_ne!(lib.create_playlist("Only main"), Some(only_main));
    assert_eq!(lib.create_playlist("  "), None);
    let shown = lib.playlist_entries(mixed);
    assert_eq!((shown[0].position, shown[1].position), (1, 3));
    assert!(shown[0].available && !shown[1].available);
    assert_eq!(shown[1].track.title, "missing");
    assert!(lib.move_playlist_entry(mixed, 3, 1));
    assert_eq!(entry_paths(lib, mixed), ["/gone/missing.mp3", first]);
    assert!(lib.remove_from_playlist(mixed, 1));
    assert_eq!(entry_paths(lib, mixed), [first]);
    let file = lib
        .export_playlist(mixed, &folder.join("Shellbeat"))
        .unwrap();
    assert_eq!(file.file_name().unwrap(), "Mixed.m3u8");
    let text = fs::read_to_string(file).unwrap();
    assert_eq!(text.matches("#EXTINF:").count(), 3);
    assert!(text.contains("sftp://127.0.0.1:1/other/1.mp3"));
    assert_eq!(
        lib.export_playlist(99, &folder),
        Err("Playlist not found".into())
    );
    assert!(lib.rename_playlist(mixed, "Renamed") && lib.delete_playlist(mixed));

    rig.switch(main_id, true);
    assert_eq!(count(&rig.library, only_main), Some(1));
    rig.library.set_hide_duplicates(false);
    rig.settle();
    assert_eq!(rig.library.duplicates_hidden(), 0);
    assert_eq!(rig.library.tracks(&key).len(), 2);
}

#[test]
fn local_folders_are_scanned_cached_and_copied() {
    let copy = SftpSource {
        enabled: false,
        ..server("127.0.0.1")
    };
    let copy_id = copy.id.clone();
    let song = track("/mix/1.mp3", "Opening song", "Singer", "The Mix", "");
    let mut rig = rig(vec![copy], &[(&copy_id, &[song])]);
    assert_eq!(rig.library.track_count(), 0);
    let music = rig.dir.path().join("music");
    let downloads = rig.dir.path().join("downloads");
    fs::create_dir_all(&music).unwrap();
    fs::create_dir_all(&downloads).unwrap();
    let content = wav(8000, 1, 8000, |_, _| 0);
    let file = music.join("Synthetic scan track.wav");
    fs::write(&file, &content).unwrap();

    // A change while the index of the scan is being built must win over that index.
    assert!(!rig.library.add_folder(&rig.dir.path().join("missing")));
    assert!(rig.library.add_folder(&music));
    assert!(rig.library.scanning() && !rig.library.add_folder(&downloads));
    rig.wait_until(|library, _| library.indexing_scan());
    rig.library.set_source_enabled(&copy_id, true);
    rig.settle();
    assert_eq!(rig.library.track_count(), 2);
    assert!(rig.library.is_available(&copy_id, "/mix/1.mp3"));
    let folders = rig.library.local_folders();
    let row = &folders[0];
    assert!(row.available && row.enabled && row.tracks == 1 && row.last_scan.len() == 16);
    let folder = row.path.clone();
    let path = canonical_path(&file).unwrap();
    assert_eq!(rig.library.track_info("", &path).unwrap().format, "WAV");

    assert_eq!(
        rig.library.download_track("", &path, &downloads, false),
        Ok(())
    );
    assert_eq!(
        rig.library.download_track("", &path, &downloads, false),
        Err("Another track is already downloading.".into())
    );
    rig.wait_until(|library, _| !library.downloading());
    let download = rig.library.download().unwrap();
    assert_eq!(download.state, DownloadState::Saved);
    let saved = downloads.join(&download.file_name);
    assert_eq!(fs::read(saved).unwrap(), content);
    rig.library
        .download_track("", &path, &downloads, false)
        .unwrap();
    rig.wait_until(|library, _| !library.downloading());
    let state = &rig.library.download().unwrap().state;
    assert!(matches!(state, DownloadState::Failed(why) if why.contains("already exists")));

    // Off and on again needs no scan; off survives a restart.
    rig.library.set_folder_enabled(&folder, false);
    assert!(rig.library.is_switched_off("", &path));
    rig.settle();
    assert_eq!(rig.library.track_count(), 1);
    rig.library.set_folder_enabled(&folder, true);
    assert!(!rig.library.scanning());
    rig.settle();
    assert_eq!(rig.library.track_count(), 2);

    rig.library.set_quality_preset(4);
    rig.library.set_quality_preset(5);
    rig.library.set_volume(0.5);
    let mut rig = rig.restart();
    assert_eq!(rig.library.settings().quality_preset, 4);
    assert_eq!(rig.library.settings().volume, 0.5);
    assert_eq!(rig.library.track_count(), 2);
    assert!(rig.library.servers()[0].last_scan.is_empty()); // no server work at the start

    // Removing during a scan happens at its end, and a file that is gone disappears.
    fs::remove_file(&file).unwrap();
    rig.library.rescan();
    rig.settle();
    assert!(!rig.library.is_available("", &path));
    let error = &rig.library.servers()[0].error;
    assert!(error.starts_with("Connection failed: "), "{error}");
    rig.library.rescan();
    rig.library.remove_folder(&folder);
    rig.library.remove_source(&copy_id);
    assert_eq!(rig.library.source_count(), 2);
    rig.wait_until(|library, _| library.source_count() == 0);
    rig.settle();
    assert_eq!(rig.restart().library.track_count(), 0);
}

fn draft(library: &Library, id: &str) -> SourceDraft {
    library.source_draft(id)
}

#[test]
fn servers_are_checked_saved_and_forgotten() {
    let main = SftpSource {
        alt_host: "127.0.0.1".into(),
        alt_port: 2,
        use_key: true,
        ..server("localhost")
    };
    let other = SftpSource {
        port: 2,
        ..server("127.0.0.1")
    };
    let (id, other_id) = (main.id.clone(), other.id.clone());
    let song = track("/m/song.mp3", "Song", "Artist", "Album", "");
    let mut rig = rig(vec![main, other], &[(&id, &[song])]);
    let data = rig.dir.path().join("data");
    let lib = &mut rig.library;

    // The source line names the address in use.
    let label = |library: &Library| library.track_info(&id, "/m/song.mp3").unwrap().source_label;
    assert_eq!(label(lib), "SFTP · localhost");
    lib.access
        .preference
        .worked(&id, Address::Alternative, false);
    assert_eq!(label(lib), "SFTP · localhost · Alternative address");
    lib.access.preference.worked(&id, Address::Main, false);

    let new = draft(lib, "");
    assert!(!new.existing && new.port == "22" && !new.id.is_empty());
    let good = draft(lib, &id);
    assert!(good.existing && good.alternative == "127.0.0.1:2");
    let bad = |change: fn(&mut SourceDraft)| {
        let mut draft = good.clone();
        change(&mut draft);
        draft
    };
    for (draft, error) in [
        (bad(|d| d.host = "user@server".into()), "Enter a host name"),
        (bad(|d| d.host = "host name".into()), "Enter a host name"),
        (bad(|d| d.host = "[::1]".into()), "Enter a host name"),
        (bad(|d| d.port = "0".into()), "The port must be"),
        (bad(|d| d.port = "65536".into()), "The port must be"),
        (bad(|d| d.user = " ".into()), "Enter a user name"),
        (bad(|d| d.root = String::new()), "Enter the remote music"),
        (
            bad(|d| d.alternative = "a b".into()),
            "Enter the alternative",
        ),
        (
            bad(|d| d.alternative = "a:99999".into()),
            "Enter the alternative",
        ),
        (bad(|d| d.id = "../x".into()), "Invalid source"),
        (good.clone(), "Import a private key file"),
    ] {
        let result = lib.save_source(&draft).unwrap_err();
        assert!(result.starts_with(error), "{result}");
    }

    // A key login, then a password login, which removes the key.
    let key = rig.dir.path().join("key");
    fs::write(&key, "junk").unwrap();
    assert!(
        lib.import_key(&id, &key)
            .unwrap_err()
            .starts_with("Key import failed: ")
    );
    fs::create_dir_all(data.join("keys")).unwrap();
    fs::write(key_file_path(&data, &id).unwrap(), "not a real key").unwrap();
    let mut form = good.clone();
    form.passphrase = "one".into();
    form.root = "/m/".into();
    assert_eq!(lib.save_source(&form), Ok(()));
    let scanned = |library: &Library| {
        library
            .servers()
            .iter()
            .map(|s| s.scanning)
            .collect::<Vec<_>>()
    };
    assert!(lib.scanning() && scanned(lib) == [true, false]);
    assert_eq!(
        lib.save_source(&form),
        Err("Wait for the scan to finish".into())
    );
    rig.settle();
    let rows = rig.library.servers();
    assert!(
        !rows[0].error.is_empty() && rows[1].error.is_empty(),
        "only the edited server"
    );
    assert_eq!(scanned(&rig.library), [false, false]);
    let stored = |rig: &Rig, kind| rig.secrets.get(&id, kind).unwrap();
    assert_eq!(stored(&rig, SecretKind::Passphrase).as_deref(), Some("one"));
    assert!(draft(&rig.library, &id).has_passphrase);
    form.passphrase.clear(); // empty keeps the stored one
    form.name = "Another name".into();
    let scanned_well = |rig: &mut Rig| {
        let status = &mut rig.library.settings.source_status;
        status.get_mut(&id).unwrap().error.clear();
    };
    rig.library.save_source(&form).unwrap();
    assert!(rig.library.scanning(), "the last scan failed");
    rig.settle();
    scanned_well(&mut rig);
    rig.library.save_source(&form).unwrap();
    assert!(!rig.library.scanning(), "the files are the same");
    assert_eq!(rig.library.servers()[0].name, "Another name");
    assert!(stored(&rig, SecretKind::Passphrase).is_some() && has_key(&data, &id));
    form.use_key = false;
    form.password = "two".into(); // check:allow-secret (test value)
    rig.library.save_source(&form).unwrap();
    assert!(!rig.library.scanning(), "only the login changed");
    assert_eq!(stored(&rig, SecretKind::Password).as_deref(), Some("two"));
    assert!(stored(&rig, SecretKind::Passphrase).is_none() && !has_key(&data, &id));
    form.password.clear();

    // Pins go with the last server that uses the address.
    let pin =
        |library: &Library, host, port| library.trusted_host_key(host, port).map(str::to_owned);
    rig.library.trust_host("localhost", 1, "SHA256:key");
    rig.library.trust_host("127.0.0.1", 2, "SHA256:key");
    rig.library.trust_host("127.0.0.1", 2, "bogus");
    form.alternative = "LOCALHOST:1".into(); // the main address is no alternative
    form.host = "LOCALHOST".into();
    rig.library.save_source(&form).unwrap();
    rig.settle();
    assert_eq!(draft(&rig.library, &id).alternative, "");
    assert_eq!(
        pin(&rig.library, "localhost", 1).as_deref(),
        Some("SHA256:key")
    );
    assert_eq!(
        pin(&rig.library, "127.0.0.1", 2).as_deref(),
        Some("SHA256:key")
    );
    form.host = "127.0.0.1".into();
    form.alternative.clear();
    form.name.clear();
    rig.library.save_source(&form).unwrap();
    rig.settle();
    assert_eq!(pin(&rig.library, "localhost", 1), None);
    assert!(rig.library.is_available(&id, "/m/song.mp3"));
    assert_eq!(rig.library.servers()[0].name, "127.0.0.1");
    rig.library.remove_source(&other_id);
    assert_eq!(pin(&rig.library, "127.0.0.1", 2), None);
    rig.settle();

    // Editing does not switch a server on, and removing one removes everything.
    rig.switch(&id, false);
    scanned_well(&mut rig);
    rig.library.save_source(&form).unwrap();
    assert!(!rig.library.servers()[0].enabled && !rig.library.scanning());
    rig.switch(&id, true);
    assert_eq!(rig.library.servers()[0].error, "", "nothing to scan");
    rig.switch(&id, false);
    form.root = "/m/rock".into();
    rig.library.save_source(&form).unwrap();
    assert!(!rig.library.scanning());
    rig.library.set_source_enabled(&id, true);
    assert!(rig.library.scanning(), "it was changed while it was off");
    rig.settle();
    rig.library.remove_source(&id);
    rig.settle();
    assert_eq!(stored(&rig, SecretKind::Password), None);
    assert_eq!(rig.library.track_count(), 0);
}

/// Plays into nothing.
#[derive(Default)]
struct Silent(Mutex<Option<Feed>>);

struct SilentStream;

impl OutputStream for SilentStream {
    fn run(&mut self, _: bool) -> bool {
        true
    }
}

impl OutputDevice for Silent {
    fn open(&self, feed: Feed) -> Option<(OutputFormat, Box<dyn OutputStream>)> {
        *self.0.lock().unwrap() = Some(feed);
        let format = OutputFormat {
            rate: 48_000,
            channels: 2,
        };
        Some((format, Box::new(SilentStream)))
    }
}

#[test]
fn a_server_from_the_first_test_to_playing_and_switching_off() {
    let encoder = Arc::new(AtomicUsize::new(10)); // the exit status of the ffmpeg check
    let status = encoder.clone();
    let ssh = TestServer::start(move |command, _| {
        let check = command.contains("-encoders");
        let status = if check {
            status.load(Ordering::SeqCst)
        } else {
            127
        };
        Some((Vec::new(), status as u32))
    });
    let other = TestServer::start(|_, _| None);
    let song = wav(48_000, 2, 48_000, |frame, _| {
        if frame % 64 < 32 { 8000 } else { -8000 }
    });
    ssh.add("/music/Album/Song.wav", song.clone());
    ssh.add("/music/Album/Two.wav", wav(8000, 1, 8000, |_, _| 0));
    ssh.add("/music/Album/Song.lrc", "[00:00.50]First line");
    let mut rig = rig(Vec::new(), &[]);

    // Test, trust and add.
    let mut form = draft(&rig.library, "");
    form.host = "127.0.0.1".into();
    form.port = ssh.port.to_string();
    form.user = USER.into();
    form.root = "/music".into();
    form.password = PASS.into();
    form.alternative = format!("127.0.0.1:{}", other.port);
    let id = form.id.clone();
    let result = rig.test(&form);
    assert!(!result.ok && result.needs_trust && result.fingerprint == ssh.fingerprint);
    assert!(!result.alternative.unwrap().ok);
    assert!(ssh.logins().is_empty() && other.logins().is_empty());
    rig.library
        .trust_host(&result.host, result.port, &result.fingerprint);
    let result = rig.test(&form);
    assert!(result.ok, "{}", result.message);
    assert!(result.message.contains("SFTP fallback will be used"));
    let alternative = result.alternative.unwrap();
    assert!(alternative.mismatch && !alternative.ok);
    assert_eq!(alternative.fingerprint, other.fingerprint);
    assert_eq!(alternative.main_key, ssh.fingerprint);
    assert!(other.logins().is_empty());
    form.root = "/nowhere".into();
    let result = rig.test(&form);
    assert_eq!(
        result.message,
        "Connected, but the music folder was not found."
    );
    form.root = "/music".into();
    form.alternative.clear();
    rig.library.save_source(&form).unwrap();
    rig.settle();
    let row = rig.library.servers()[0].clone();
    assert_eq!((row.tracks, row.error.as_str()), (2, ""));
    assert!(row.mode_label.contains("SFTP fallback") && !row.last_scan.is_empty());
    assert!(rig.events.contains(&LibraryEvent::SourceProgress));

    // Stream it into a silent output.
    let path = "/music/Album/Song.wav";
    let device = Arc::new(Silent::default());
    let mut player = Player::new(AudioPlayer::with_output(device.clone()));
    let items = rig.library.all_items();
    player.play_queue(items, 0, &mut rig.library);
    let mut block = vec![0.0f32; 960];
    let mut heard = false;
    let deadline = Instant::now() + LONG;
    while !heard {
        assert!(Instant::now() < deadline, "{:?}", player.play_state());
        player.tick(Instant::now(), &mut rig.library);
        if let Some(feed) = &*device.0.lock().unwrap() {
            feed.fill(&mut block, Duration::ZERO);
            heard = block.iter().any(|sample| sample.abs() > 0.01);
        }
        thread::sleep(Duration::from_millis(1));
    }
    player.command(Command::Stop, &mut rig.library);

    // Lyrics and a copy of the file.
    rig.library.request_lyrics(&id, path);
    let found = |events: &[LibraryEvent]| {
        events.iter().any(|event| {
            matches!(event, LibraryEvent::LyricsReady { path: p, result, .. }
                if p == path && result.lyrics.is_some())
        })
    };
    rig.wait_until(|_, events| found(events));
    let folder = rig.dir.path().to_owned();
    rig.library
        .download_track(&id, path, &folder, false)
        .unwrap();
    rig.wait_until(|library, _| !library.downloading());
    assert_eq!(fs::read(folder.join("Song.wav")).unwrap(), song);

    // Data saver: no encoder, consent, and an encoder after a new check.
    rig.library.set_quality_mode(QualityMode::DataSaver);
    let plan = |rig: &Rig| rig.library.playback_plan(&id, path);
    assert_eq!(plan(&rig), PlaybackPlan::CheckEncoder);
    let checked = |library: &Library, _: &[LibraryEvent]| {
        library.encoder_state(&id) != EncoderState::Checking
    };
    rig.library.check_encoder(&id);
    rig.wait_until(checked);
    assert!(
        matches!(plan(&rig), PlaybackPlan::AskOriginal { reason, .. } if reason == "ffmpeg not found")
    );
    rig.library.allow_original(&id);
    assert!(matches!(plan(&rig), PlaybackPlan::Original { .. }));
    rig.library.originals_allowed.clear();
    encoder.store(0, Ordering::SeqCst);
    rig.library.check_encoder(&id);
    rig.wait_until(checked);
    assert_eq!(rig.library.servers()[0].encoder, EncoderState::Available);
    assert!(matches!(
        plan(&rig),
        PlaybackPlan::Transcode { kbps: 96, .. }
    ));

    // The server presents another key than the pinned one: nothing is sent to it.
    rig.library
        .trust_host("127.0.0.1", ssh.port, &other.fingerprint);
    let logins = ssh.logins().len();
    let result = rig.test(&form);
    assert!(result.changed_key && !result.ok);
    assert_eq!(result.trusted_key, other.fingerprint);
    assert_eq!(result.fingerprint, ssh.fingerprint);
    rig.library.rescan();
    rig.settle();
    assert!(!rig.library.servers()[0].error.is_empty());
    assert_eq!(ssh.logins().len(), logins);
    assert_eq!(rig.library.track_count(), 2); // the older index stays

    // The main address is gone or another machine: the alternative with the trusted key is used, with a warning.
    rig.library
        .trust_host("127.0.0.1", other.port, &ssh.fingerprint);
    form.port = other.port.to_string();
    form.alternative = format!("127.0.0.1:{}", ssh.port);
    form.password.clear();
    assert!(draft(&rig.library, &id).has_password);
    rig.library.save_source(&form).unwrap();
    rig.settle();
    let row = rig.library.servers()[0].clone();
    assert_eq!(row.error, "");
    assert!(
        row.warning
            .starts_with("WARNING: the main address (127.0.0.1:")
    );
    assert!(other.logins().is_empty());
    let changed = LibraryEvent::SourceAddressChanged(id.clone());
    assert!(rig.events.contains(&changed));
    let label = rig.library.track_info(&id, path).unwrap().source_label;
    assert!(label.ends_with("Alternative address"));

    // Off: nothing connects any more.
    rig.switch(&id, false);
    let logins = ssh.logins().len();
    rig.library.rescan();
    rig.library.check_encoder(&id);
    assert!(!rig.library.scanning());
    assert!(crate::covers::FileAccess::list(&rig.library.covers.files, &id, "/music").is_none());
    assert!(rig.library.open_original(&id, path).is_none());
    assert_eq!(ssh.logins().len(), logins);
}

#[test]
fn an_edit_scans_only_when_it_changes_what_is_found() {
    let before = SftpSource {
        alt_host: "vpn.example".into(),
        ..server("Server.example")
    };
    let changed = |change: fn(&mut SftpSource)| {
        let mut after = before.clone();
        change(&mut after);
        sources::needs_rescan(&before, &after)
    };
    let same: [fn(&mut SftpSource); 5] = [
        |_| {},
        |s| s.name = "Renamed".into(),
        |s| s.use_key = true,
        |s| s.host = "SERVER.example".into(),
        |s| s.alt_port = s.port, // the main port spelled out
    ];
    let other: [fn(&mut SftpSource); 8] = [
        |s| s.host = "other.example".into(),
        |s| s.port = 2222,
        |s| s.user = "you".into(),
        |s| s.root = "/m/rock".into(),
        |s| s.scan_mode = ScanMode::SftpOnly,
        |s| s.alt_host = "other-vpn.example".into(),
        |s| s.alt_port = 2200,
        |s| s.alt_host.clear(),
    ];
    assert!(!same.into_iter().any(changed) && other.into_iter().all(changed));
}

#[test]
fn one_new_server_leaves_the_rest_alone_and_converts_a_track() {
    let converted = b"ID3\x03\0\0\0\0\0\0TIT2\0\0\0\x02\0\0\0A\xff\xfb\x90\0some sound";
    let ssh = TestServer::start(move |command, _| {
        Some(if command.contains("-encoders") {
            (
                Vec::new(),
                if command.contains("libmp3lame") {
                    0
                } else {
                    11
                },
            )
        } else if command.contains("libmp3lame -b:a 160k") {
            // The cover does not fit into an MP3.
            match command.contains("attached_pic") {
                true => (Vec::new(), 1),
                false => (converted.to_vec(), 0),
            }
        } else {
            (Vec::new(), 127)
        })
    });
    ssh.add("/music/Album/Song.wav", wav(8000, 1, 8000, |_, _| 0));
    ssh.add("/music/Album/Done.mp3", "no audio");
    let old = server("127.0.0.1");
    let song = track("/m/song.mp3", "Old song", "Artist", "Album", "");
    let old_id = old.id.clone();
    let mut rig = rig(vec![old], &[(&old_id, &[song])]);
    let music = rig.dir.path().join("music");
    fs::create_dir(&music).unwrap();
    assert!(rig.library.add_folder(&music));
    rig.settle();
    let old_error = rig.library.servers()[0].error.clone();
    assert!(!old_error.is_empty(), "adding a folder scans everything");
    rig.library.settings.source_status.clear();
    fs::write(music.join("new.wav"), wav(8000, 1, 8000, |_, _| 0)).unwrap();

    let mut form = draft(&rig.library, "");
    form.host = "127.0.0.1".into();
    form.port = ssh.port.to_string();
    form.user = USER.into();
    form.root = "/music".into();
    form.password = PASS.into();
    let id = form.id.clone();
    rig.library
        .trust_host("127.0.0.1", ssh.port, &ssh.fingerprint);
    rig.library.save_source(&form).unwrap();
    rig.settle();
    let rows = rig.library.servers();
    assert_eq!((rows[0].error.as_str(), rows[1].tracks), ("", 2));
    assert!(rig.library.is_available(&old_id, "/m/song.mp3"));
    assert!(rig.library.local.is_empty(), "the folders were not read");

    // Rows that could not be stored are not lost by the scan of another server.
    let mut database = Database::open(&rig.library.database()).unwrap();
    database.replace_source_tracks(&old_id, &[]).unwrap();
    form.root = "/music/".into();
    rig.library.save_source(&form).unwrap();
    rig.settle();
    assert!(rig.library.is_available(&old_id, "/m/song.mp3"));
    form.root = "/music".into();
    rig.library.save_source(&form).unwrap();
    rig.settle();

    // The formats of a track, and the conversion.
    let path = "/music/Album/Song.wav";
    let formats = rig.library.download_formats(&id, path);
    assert!(formats.checking && formats.mp3.is_none());
    let folder = rig.dir.path().to_owned();
    assert_eq!(
        rig.library.download_track(&id, path, &folder, true),
        Err("This server cannot convert this track to MP3.".into())
    );
    rig.library.check_mp3_encoder(&id, path);
    rig.wait_until(|library, _| library.codec_state(&id, Codec::Mp3) != EncoderState::Checking);
    assert_eq!(rig.library.encoder_state(&id), EncoderState::Unknown);
    // A failed check counts for a while.
    let key = (id.clone(), Codec::Mp3);
    let failed = |ago| Encoder {
        state: EncoderState::Failed(String::new()),
        checked_at: Instant::now()
            .checked_sub(Duration::from_secs(ago))
            .unwrap(),
    };
    rig.library.encoders.insert(key.clone(), failed(0));
    rig.library.check_mp3_encoder(&id, path);
    assert!(!rig.library.download_formats(&id, path).checking);
    rig.library.encoders.insert(key, failed(31));
    rig.library.check_mp3_encoder(&id, path);
    assert!(rig.library.download_formats(&id, path).checking);
    rig.wait_until(|library, _| library.codec_state(&id, Codec::Mp3) != EncoderState::Checking);
    let logins = ssh.logins().len();
    rig.library.check_mp3_encoder(&id, path); // known now
    let formats = rig.library.download_formats(&id, path);
    assert_eq!(formats.original, "Original (WAV, 128 kbps)");
    assert_eq!(formats.mp3.as_deref(), Some("MP3 (160 kbps)"));
    let done = rig.library.download_formats(&id, "/music/Album/Done.mp3");
    assert!(done.mp3.is_none() && !done.checking && done.original == "Original (MP3)");
    rig.library
        .download_track(&id, path, &folder, true)
        .unwrap();
    rig.wait_until(|library, _| !library.downloading());
    let download = rig.library.download().unwrap();
    assert_eq!(
        (&download.state, download.mp3),
        (&DownloadState::Saved, true)
    );
    let mut expected = converted.to_vec();
    expected[9] = 12; // the size that the server could not write
    assert_eq!(fs::read(folder.join("Song.mp3")).unwrap(), expected);
    assert_eq!(ssh.logins().len(), logins + 1, "one login for both runs");

    // A new login only changes the next connection; what was learned about the server is asked again.
    rig.library.save_source(&form).unwrap();
    assert!(!rig.library.scanning());
    assert!(rig.library.download_formats(&id, path).checking);
}

#[test]
fn covers_share_one_session_and_the_latest_request_is_first() {
    let ssh = TestServer::start(|_, _| None);
    let mut png = std::io::Cursor::new(Vec::new());
    RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0]))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let mut source = SftpSource {
        user: USER.into(),
        port: ssh.port,
        ..server("127.0.0.1")
    };
    let id = source.id.clone();
    let album = |n: usize| {
        track(
            &format!("/m/{n}/1.mp3"),
            &format!("Song {n}"),
            "Artist",
            &format!("Album {n}"),
            "",
        )
    };
    let tracks: Vec<Track> = (0..6).map(album).collect();
    for n in 1..6 {
        ssh.add(&format!("/m/{n}/cover.png"), png.get_ref().clone());
    }
    ssh.add("/m/0/1.mp3", "junk");
    source.scan_mode = ScanMode::SftpOnly;
    let mut rig = rig(vec![source], &[(&id, &tracks)]);
    rig.library.set_online_covers(false);
    rig.library
        .trust_host("127.0.0.1", ssh.port, &ssh.fingerprint);
    let load = |rig: &mut Rig| {
        let albums = rig.library.albums("");
        for album in albums.iter() {
            rig.library.request_cover(&album.cover);
        }
        rig.wait_until(|library, _| library.ready_covers.len() == albums.len());
        let covers = rig.library.take_covers();
        covers.iter().filter(|(_, image)| image.is_some()).count()
    };
    // Without a password none is tried.
    rig.secrets.remove(&id, SecretKind::Password).unwrap();
    assert_eq!(load(&mut rig), 0);
    assert_eq!(ssh.logins().len(), 0);
    rig.library.covers.files.forget(&id);
    rig.library.covers.covers.retry_missing();
    // One failed login is enough for all of them.
    rig.secrets
        .set(&id, SecretKind::Password, "wrong") // check:allow-secret (test value)
        .unwrap();
    assert_eq!(load(&mut rig), 0);
    assert_eq!(ssh.logins().len(), 1);
    rig.secrets.set(&id, SecretKind::Password, PASS).unwrap();
    rig.library.covers.files.forget(&id);
    rig.library.covers.covers.retry_missing();
    assert_eq!(load(&mut rig), 5);
    assert_eq!(ssh.logins().len(), 2);
    let cover = rig.library.albums("Album 1")[0].cover.clone();
    assert!(rig.library.cover_file(&cover).is_some());

    // The order, with one worker at a time.
    let (started, names) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Arc::new(Mutex::new(wait));
    let pool = CoverPool::start(
        Covers::new(&rig.dir.path().join("cache")),
        Files::new(rig.library.access.clone(), Arc::default()),
        false,
        Box::new(|_, _| unreachable!()),
        Arc::default(),
        move |(request, _)| {
            let _ = started.send(request.album_key.clone());
            let _ = wait.lock().unwrap().recv();
        },
    );
    let request = |key: &str| {
        pool.request(&Arc::new(CoverRequest {
            album_key: key.into(),
            members: Vec::new(),
            artist: String::new(),
            album: String::new(),
        }));
    };
    let next = || names.recv_timeout(LONG).unwrap();
    for key in ["1", "2", "3", "4"] {
        request(key);
        next(); // all workers are busy now
    }
    for key in ["5", "6", "7", "5"] {
        request(key);
    }
    let order = [(); 3].map(|()| {
        go.send(()).unwrap();
        next()
    });
    assert_eq!(order, ["5", "7", "6"]);
    pool.stop();
}

#[test]
fn a_slow_online_lookup_does_not_hold_up_the_files() {
    let rig = rig(Vec::new(), &[]);
    let folder = rig.dir.path().join("album");
    fs::create_dir(&folder).unwrap();
    RgbImage::new(8, 8).save(folder.join("cover.png")).unwrap();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let (started, covers) = mpsc::channel();
    let pool = CoverPool::start(
        Covers::new(&rig.dir.path().join("cache")),
        Files::new(rig.library.access.clone(), Arc::default()),
        true,
        Box::new(move |_, _| {
            let _ = wait.lock().unwrap().recv();
            crate::online::CoverLookup::NotFound
        }),
        Arc::default(),
        move |(request, image)| drop(started.send((request.album_key.clone(), image.is_some()))),
    );
    let request = |key: &str, members| {
        pool.request(&Arc::new(CoverRequest {
            album_key: key.into(),
            members,
            artist: "Artist".into(),
            album: key.into(),
        }));
    };
    for key in ["1", "2", "3", "4", "5"] {
        request(key, Vec::new());
    }
    let song = folder.join("song.mp3").to_str().unwrap().replace('\\', "/");
    request("local", vec![(String::new(), song)]);
    assert_eq!(covers.recv_timeout(LONG).unwrap(), ("local".into(), true));
    drop(go);
    for _ in 0..5 {
        assert!(!covers.recv_timeout(LONG).unwrap().1);
    }
    pool.stop();
}

#[test]
fn queue_positions_are_an_overlay() {
    let mut rig = rig(Vec::new(), &[]);
    let lib = &mut rig.library;
    let mut state = crate::queue::QueueState {
        items: ["a.mp3", "b.mp3", "c.mp3"]
            .map(|path| item("", path))
            .into(),
        index: Some(0),
        ..Default::default()
    };
    lib.save_queue(&state, true);
    (state.index, state.position_ms, state.shuffle) = (Some(2), 12_345, true);
    lib.save_queue(&state, false);
    assert_eq!(lib.load_queue(), state);
}

#[test]
fn a_file_name_cannot_leave_the_download_folder() {
    for (path, name) in [
        ("/m/It.is. a song.flac", "It.is. a song.mp3"),
        ("/m.x/noext", "noext.mp3"),
        ("/m/.flac", ".flac.mp3"),
    ] {
        assert_eq!(download_name("id", path, true), name);
        assert_eq!(
            download_name("id", path, false),
            crate::tags::file_name(path)
        );
    }
    let mut rig = rig(Vec::new(), &[]);
    assert!(files::is_plain_name("Song: one.mp3") != cfg!(windows));
    for name in ["", ".", "..", "a/b", "a\0b", "a/"] {
        assert!(!files::is_plain_name(name), "{name:?}");
    }
    // Shutting down twice is fine.
    rig.library.shutdown();
}

#[test]
fn a_large_library_opens_and_filters_fast() {
    let source = server("127.0.0.1");
    let id = source.id.clone();
    let tracks: Vec<Track> = (0..25_000)
        .map(|n| Track {
            number: n % 12 + 1,
            ..track(
                &format!("/m/{}/{}/{n:05}.mp3", n / 120, n / 12),
                &format!("Song number {n}"),
                &format!("Artist {}", n / 120),
                &format!("Album {}", n / 12),
                "",
            )
        })
        .collect();
    let started = Instant::now();
    let mut rig = rig(vec![source], &[(&id, &tracks)]);
    let opened = started.elapsed(); // with writing the test's cache
    let lib = &rig.library;
    assert_eq!(lib.track_count(), 25_000);
    assert_eq!(lib.artists("").len(), 209);
    let started = Instant::now();
    let found = lib.albums("number 2499");
    let artists = lib.artists("number 2499");
    let filtered = started.elapsed();
    assert_eq!((found.len(), artists.len()), (3, 2));
    let started = Instant::now();
    for _ in 0..1000 {
        assert_eq!(
            lib.albums("number 2499").len() + lib.albums("").len(),
            3 + 2084
        );
    }
    let cached = started.elapsed();
    eprintln!("open {opened:?}, filter {filtered:?}, 1000 cached reads {cached:?}");
    // Debug builds on a busy machine: only the order of magnitude counts.
    assert!(opened < LONG && filtered < Duration::from_secs(1));
    assert!(cached < Duration::from_millis(200));
    let started = Instant::now();
    rig.library.set_source_enabled(&id, false);
    assert!(started.elapsed() < Duration::from_millis(500)); // the work is on a thread
    rig.settle();
    assert_eq!(rig.library.track_count(), 0);
}
