//! Reads the music of an SFTP source: ffprobe on the server when it is there, partial SFTP reads for the rest.
//!
//! The ffprobe command line is a constant; file names travel as NUL-separated data on stdin and are never put into a
//! shell command.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

use serde_json::Value;

use crate::grouping::music_brainz_ids;
use crate::model::{ScanMode, SftpSource, Track};
use crate::source_connect::{ConnectContext, has_alternative, open_source};
use crate::ssh::{RemoteReader, SshClient, Status, shown_path};
use crate::tags;
use crate::transcode::option_safe_path;

const MAX_FILES: usize = 200_000;
const MAX_DEPTH: usize = 24;
/// Files read at the same time: most of the time goes to waiting for answers.
const READERS: usize = 8;
const MAX_PROBE_LINE: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanProgress {
    /// "Listing folders (%1), %2 music files"
    Listing { folders: usize, files: usize },
    /// "Server scan: %1 of %2 files"
    Server { done: usize, total: usize },
    /// "SFTP fallback: %1 of %2 files"
    Sftp { done: usize, total: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanSource {
    /// Nothing had to be read.
    Cached,
    Server,
    Sftp,
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanError {
    Cancelled,
    CannotOpenSftp(String),
    CannotListRoot(String),
    ConnectionLost,
    /// The rest of the scan is good.
    FilesUnreadable(usize),
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Cancelled"),
            Self::CannotOpenSftp(cause) => write!(f, "Cannot open SFTP: {cause}"),
            Self::CannotListRoot(cause) => write!(f, "Cannot list the music folder: {cause}"),
            Self::ConnectionLost => f.write_str("Connection lost during server scan"),
            Self::FilesUnreadable(count) => write!(f, "{count} files could not be read"),
        }
    }
}

impl std::error::Error for ScanError {}

#[derive(Debug, Clone, PartialEq)]
pub struct SftpScan {
    /// Everything to store for the source. Cached tracks that this scan could not check or read again are kept.
    pub tracks: Vec<Track>,
    pub mode: ScanSource,
    /// Bytes transferred by partial SFTP reads.
    pub tag_bytes_read: u64,
    pub files_found: usize,
    /// Read by this scan instead of taken from the cache.
    pub files_updated: usize,
    /// Set when the scan ended early or some files failed; `tracks` is still worth storing.
    pub error: Option<ScanError>,
}

/// Scans the source over `client`, which is replaced when the connection breaks during the server scan. An `Err` means
/// that nothing was learned and the cached tracks stay as they are.
pub fn scan(
    client: &mut SshClient,
    source: &SftpSource,
    context: &ConnectContext,
    cached: &HashMap<String, Track>,
    progress: &dyn Fn(ScanProgress),
    cancel: &AtomicBool,
) -> Result<SftpScan, ScanError> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    let listing = client.with_cancel(cancel, |client| {
        if let Err(error) = client.open_sftp() {
            return Err(ScanError::CannotOpenSftp(error.message));
        }
        let limits = (MAX_FILES, MAX_DEPTH);
        list_music(client, &source.root, limits, progress, cancel)
    });
    if cancelled() {
        return Err(ScanError::Cancelled);
    }
    let listing = listing?;
    let files_found = listing.files.len();

    let mut tracks = Vec::new();
    // New or changed files by path.
    let mut todo = HashMap::new();
    for file in listing.files {
        match cached.get(&file.path) {
            Some(known) if tags::cached_track_is_current(known, file.size, file.mtime) => {
                tracks.push(known.clone());
            }
            _ => {
                todo.insert(file.path.clone(), file);
            }
        }
    }
    let total = todo.len();
    let finish = |file: Track, track: Track| Track {
        source_id: source.id.clone(),
        path: file.path,
        size: file.size,
        mtime: file.mtime,
        ..track
    };

    // Probed files whose artists may be several values that ffprobe joined, or one name with a ";" in it.
    let mut unsure = HashMap::new();
    let mut from_server = 0;
    let mut error = None;
    if source.scan_mode == ScanMode::Auto && total > 0 {
        let check = client.exec(&ffprobe_check_command(), b"", &mut |_| {}, cancel);
        if check == Ok(0) {
            let (stdin, sent) = encode_probe_paths(todo.keys());
            let mut take_line = |line: &[u8]| {
                let Some(track) = parse_probe_line(line) else {
                    return;
                };
                let Some(file) = sent.get(&track.path).and_then(|path| todo.remove(path)) else {
                    return;
                };
                let track = finish(file, track);
                if track.artist.contains(';') || track.album_artist.contains(';') {
                    unsure.insert(track.path.clone(), track);
                } else {
                    tracks.push(track);
                }
                from_server += 1;
                if from_server % 25 == 0 {
                    progress(ScanProgress::Server {
                        done: from_server,
                        total,
                    });
                }
            };
            let mut buffer = Vec::new();
            let mut on_output = |chunk: &[u8]| {
                for part in chunk.split_inclusive(|&byte| byte == b'\n') {
                    if buffer.len() + part.len() > MAX_PROBE_LINE {
                        buffer.clear(); // no real record; what is left of it does not parse either
                    }
                    buffer.extend_from_slice(part);
                    if part.ends_with(b"\n") {
                        take_line(&buffer);
                        buffer.clear();
                    }
                }
            };
            let ran = client.exec(&ffprobe_scan_command(), &stdin, &mut on_output, cancel);
            take_line(&buffer);
            if ran.is_err() && !cancelled() {
                // Keep what completed and reconnect for the fallback.
                if has_alternative(source) {
                    context.preference.transport_failed(&source.id);
                }
                match open_source(source, context, cancel) {
                    Ok(connected) if connected.client.open_sftp().is_ok() => {
                        *client = connected.client;
                    }
                    _ => error = Some(ScanError::ConnectionLost),
                }
            }
        }
    }

    let mut from_sftp = 0;
    let mut failed = 0;
    let mut tag_bytes_read = 0;
    if error.is_none() {
        let rest: Vec<String> = todo.keys().chain(unsure.keys()).cloned().collect();
        let mut done = 0;
        read_tags(client, &rest, cancel, |path, read, bytes| {
            if done % 10 == 0 {
                progress(ScanProgress::Sftp {
                    done: done + 1,
                    total: rest.len(),
                });
            }
            done += 1;
            tag_bytes_read += bytes;
            let Some(read) = read else {
                failed += 1;
                return;
            };
            if let Some(mut track) = unsure.remove(path) {
                if !read.artist.is_empty() {
                    track.artist = read.artist;
                    track.artist_values = read.artist_values;
                }
                if !read.album_artist.is_empty() {
                    track.album_artist = read.album_artist;
                    track.album_artist_values = read.album_artist_values;
                }
                tracks.push(track);
            } else if let Some(file) = todo.remove(path) {
                tracks.push(finish(file, read));
                from_sftp += 1;
            }
        });
    }
    // The next scan reads these again.
    tracks.extend(unsure.into_values().map(|track| Track {
        has_audio_properties: false,
        ..track
    }));

    // What was not read keeps its old row; what is gone from a completely listed folder tree loses it.
    let settled: HashSet<String> = tracks.iter().map(|t| t.path.clone()).collect();
    let kept = cached.values().filter(|track| {
        !settled.contains(&track.path) && (!listing.complete || todo.contains_key(&track.path))
    });
    tracks.extend(kept.cloned());

    if cancelled() {
        error = Some(ScanError::Cancelled);
    } else if error.is_none() && failed > 0 {
        error = Some(ScanError::FilesUnreadable(failed));
    }
    Ok(SftpScan {
        tracks,
        mode: match (from_server > 0, from_sftp > 0) {
            (true, true) => ScanSource::Mixed,
            (true, false) => ScanSource::Server,
            (false, true) => ScanSource::Sftp,
            (false, false) => ScanSource::Cached,
        },
        tag_bytes_read,
        files_found,
        files_updated: from_server + from_sftp,
        error,
    })
}

/// Reads the tags of the files over SFTP. `on_read` gets the path, the tags unless the file could not be read, and the
/// number of bytes transferred.
fn read_tags(
    client: &SshClient,
    paths: &[String],
    cancel: &AtomicBool,
    mut on_read: impl FnMut(&str, Option<Track>, u64),
) {
    let next = AtomicUsize::new(0);
    let (sender, results) = mpsc::channel();
    client.with_cancel(cancel, |client| {
        std::thread::scope(|scope| {
            for _ in 0..READERS.min(paths.len()) {
                let (sender, next) = (sender.clone(), &next);
                scope.spawn(move || {
                    while !cancel.load(Ordering::Relaxed)
                        && let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let (mut track, mut bytes) = (None, 0);
                        if let Ok(file) = client.open_file(path) {
                            let mut reader = RemoteReader::new(file);
                            let read = tags::read_track(&mut reader, &shown_path(path));
                            bytes = reader.bytes_transferred();
                            track = (!reader.failed()).then_some(read);
                        }
                        let _ = sender.send((path, track, bytes));
                    }
                });
            }
            drop(sender);
            for (path, track, bytes) in results {
                on_read(path, track, bytes);
            }
        });
    });
}

struct Listing {
    /// Only path, size and mtime are set.
    files: Vec<Track>,
    /// False when some folder was not looked into: its files must not be taken for deleted ones.
    complete: bool,
}

fn list_music(
    client: &SshClient,
    root: &str,
    (max_files, max_depth): (usize, usize),
    progress: &dyn Fn(ScanProgress),
    cancel: &AtomicBool,
) -> Result<Listing, ScanError> {
    let mut files = Vec::new();
    let mut complete = true;
    let mut folders = 0;
    let mut pending = vec![(root.to_owned(), 0)];
    while let Some((folder, depth)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        let entries = match client.list_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if depth == 0 => return Err(ScanError::CannotListRoot(error.message)),
            Err(error) if error.status == Status::ConnectFailed => {
                return Err(ScanError::ConnectionLost);
            }
            Err(_) => {
                complete = false;
                continue;
            }
        };
        folders += 1;
        progress(ScanProgress::Listing {
            folders,
            files: files.len(),
        });
        for entry in entries {
            let path = join_path(&folder, &entry.name);
            if entry.is_dir {
                if depth < max_depth {
                    pending.push((path, depth + 1));
                } else {
                    complete = false;
                }
            } else if tags::is_music_file_name(&entry.name) {
                if files.len() >= max_files {
                    complete = false;
                    continue;
                }
                files.push(Track {
                    path,
                    size: entry.size,
                    mtime: entry.mtime,
                    ..Default::default()
                });
            }
        }
    }
    Ok(Listing { files, complete })
}

fn join_path(folder: &str, name: &str) -> String {
    if folder.is_empty() || folder.ends_with('/') {
        format!("{folder}{name}")
    } else {
        format!("{folder}/{name}")
    }
}

/// Non-interactive SSH shells often lack the user's own bin directories.
const REMOTE_PATH_SETUP: &str = r#"PATH="$HOME/.local/bin:$HOME/bin:$PATH"; export PATH; "#;

/// Exit status 0 means that ffprobe exists on the server.
pub fn ffprobe_check_command() -> String {
    format!("{REMOTE_PATH_SETUP}command -v ffprobe >/dev/null 2>&1")
}

/// Reads NUL-separated paths from stdin and prints one JSON object per line and file.
fn ffprobe_scan_command() -> String {
    const TAGS: &str = r"title,artist,album,album_artist,albumartist,album\ artist,track,date,musicbrainz_artistid,musicbrainz_albumartistid,musicbrainz_albumid,musicbrainz\ artist\ id,musicbrainz\ album\ artist\ id,musicbrainz\ album\ id";
    // ffprobe spreads its JSON over several lines; newlines inside values are escaped as \n, so deleting the raw ones
    // and ending with one gives exactly one line per file. Four run at once where xargs can do that; a line longer than
    // a pipe takes in one piece may be torn by another, does not parse then, and its file is read over SFTP.
    format!(
        "{REMOTE_PATH_SETUP}command -v ffprobe >/dev/null 2>&1 || exit 127; \
         p=; printf x | xargs -P 4 sh -c : 2>/dev/null && p='-P 4'; \
         exec xargs $p -0 -n 1 sh -c 'r=$(ffprobe -v error -select_streams a:0 -show_entries \
         stream=codec_name,sample_rate:format=filename,duration,bit_rate:format_tags={TAGS}:stream_tags={TAGS} \
         -of json \"$1\" </dev/null 2>/dev/null | tr -d \"\\n\"); printf \"%s\\n\" \"$r\"' sh"
    )
}

/// WAV and AIFF can hold two sets of tags, and ffprobe does not tell them apart.
fn has_two_tag_sets(path: &str) -> bool {
    matches!(tags::suffix(path).as_str(), "wav" | "aif" | "aiff" | "aifc")
}

/// Stdin of the scan command, and the original path of every path in it. Left out are paths with NUL or
/// newline, those with escaped bytes, which ffprobe would not print back unchanged, and files with two sets of tags.
fn encode_probe_paths<'a>(
    paths: impl Iterator<Item = &'a String>,
) -> (Vec<u8>, HashMap<String, String>) {
    let mut stdin = Vec::new();
    let mut sent = HashMap::new();
    for path in paths
        .filter(|p| !p.is_empty() && !p.contains(['\0', '\n', '\u{ffff}']) && !has_two_tag_sets(p))
    {
        let safe = option_safe_path(path);
        stdin.extend_from_slice(safe.as_bytes());
        stdin.push(0);
        sent.insert(safe, path.clone());
    }
    (stdin, sent)
}

/// `None` for a line that is not a probe record. The path is the file name that ffprobe printed.
fn parse_probe_line(line: &[u8]) -> Option<Track> {
    let document: Value = serde_json::from_slice(line).ok()?;
    let format = &document["format"];
    let stream = &document["streams"][0];
    let path = format["filename"].as_str().filter(|p| !p.is_empty())?;
    let find = |tags: &Value, name: &str| {
        let mut tags = tags.as_object()?.iter();
        let (_, value) = tags.find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        let value = value.as_str()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    // The first name that has a value. Ogg/Opus has its comments on the audio stream.
    let read = |names: &[&str]| {
        let mut values = names
            .iter()
            .filter_map(|name| find(&format["tags"], name).or_else(|| find(&stream["tags"], name)));
        values.next().unwrap_or_default()
    };
    // ffprobe joins repeated tags with ";", which cannot be part of an id.
    let ids = |names: [&str; 2]| {
        let mut ids = Vec::new();
        for id in names
            .iter()
            .flat_map(|name| music_brainz_ids(&read(&[name])))
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    };
    let number = |value: &Value| value.as_str().and_then(|v| v.parse().ok()).unwrap_or(0);

    let album_artist = read(&["album_artist", "albumartist", "album artist"]);
    let mut title = read(&["title"]);
    if title.is_empty() {
        let name = path.rsplit('/').next().unwrap_or(path);
        title = name.rsplit_once('.').map_or(name, |(stem, _)| stem).into();
    }
    let mut artist = read(&["artist"]);
    if artist.is_empty() {
        artist.clone_from(&album_artist);
    }
    let track = read(&["track"]);
    let track = track.split('/').next().unwrap_or_default().trim();
    let duration: f64 = format["duration"]
        .as_str()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0.0);
    let codec = stream["codec_name"].as_str().unwrap_or_default();
    Some(Track {
        path: path.to_owned(),
        title,
        artist,
        album: read(&["album"]),
        album_artist,
        artist_mbids: ids(["musicbrainz_artistid", "musicbrainz artist id"]),
        album_artist_mbids: ids(["musicbrainz_albumartistid", "musicbrainz album artist id"]),
        release_mbid: ids(["musicbrainz_albumid", "musicbrainz album id"])
            .into_iter()
            .next()
            .unwrap_or_default(),
        number: track.parse().ok().filter(|n| *n < 10_000).unwrap_or(0),
        year: tags::parse_tag_year(&read(&["date"])),
        duration_secs: if duration > 0.0 && duration < 1e6 {
            duration.round() as u32
        } else {
            0
        },
        bitrate: number(&format["bit_rate"]),
        sample_rate: number(&stream["sample_rate"]),
        lossless: codec == "flac"
            || codec == "alac"
            || (codec.starts_with("pcm_") && !codec.ends_with("law")),
        has_audio_properties: true,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_connect::AddressPreference;
    use crate::ssh::Auth;
    use crate::ssh::test_server::{MTIME, PASS, TestServer, USER};
    use std::cell::RefCell;
    use std::sync::Arc;

    fn parse(line: &str) -> Track {
        parse_probe_line(line.as_bytes()).unwrap()
    }

    #[test]
    fn probe_lines() {
        let t = parse(concat!(
            r#"{"format":{"filename":"/m/a b/Example Artist - Example Song.mp3","duration":"213.46","#,
            r#""tags":{"TITLE":"Example Song","artist":"Example Artist","ALBUMARTIST":"Compilation Credit","#,
            r#""Album":"Example Album","track":"3/12","DATE":"2010-03-15"}}}"#,
            "\n"
        ));
        assert_eq!(t.path, "/m/a b/Example Artist - Example Song.mp3");
        assert_eq!((&*t.title, &*t.artist), ("Example Song", "Example Artist"));
        let album = (&*t.album, &*t.album_artist);
        assert_eq!(album, ("Example Album", "Compilation Credit"));
        assert_eq!((t.number, t.year, t.duration_secs), (3, 2010, 213));
        let t = parse(
            r#"{"streams":[{"codec_name":"alac","sample_rate":"48000"}],"format":{"filename":"/m/track.m4a","bit_rate":"784000"}}"#,
        );
        assert_eq!((t.bitrate, t.sample_rate), (784_000, 48_000));
        assert!(t.lossless && t.has_audio_properties);

        let t = parse(r#"{"format":{"filename":"/m/no tags.flac"}}"#);
        assert_eq!((&*t.title, &*t.artist), ("no tags", ""));
        assert_eq!((t.number, t.year), (0, 0));
        let t = parse(
            r#"{"format":{"filename":"/m/x.ogg","tags":{"album_artist":"Band","track":"x"}}}"#,
        );
        assert_eq!((&*t.artist, &*t.album_artist), ("Band", "Band"));
        assert_eq!(t.number, 0);
        let t = parse(
            r#"{"streams":[{"tags":{"title":"Stream song","artist":"Solo","album":"Mix","album artist":"Various Artists"}}],"format":{"filename":"/m/track.opus"}}"#,
        );
        assert_eq!((&*t.title, &*t.artist), ("Stream song", "Solo"));
        assert_eq!((&*t.album, &*t.album_artist), ("Mix", "Various Artists"));

        for bad in [
            "",
            "ffprobe: some noise",
            r#"{"format":{}}"#,
            r#"{"streams":[]}"#,
        ] {
            assert_eq!(parse_probe_line(bad.as_bytes()), None);
        }
        let t =
            parse(r#"{"format":{"filename":"/m/it's \"q\" \u00e4.mp3","tags":{"title":"a\nb"}}}"#);
        assert_eq!((&*t.path, &*t.title), ("/m/it's \"q\" ä.mp3", "a\nb"));
    }

    #[test]
    fn probe_music_brainz_ids() {
        let a = "11111111-2222-3333-4444-555555555555";
        let b = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let r = "99999999-8888-7777-6666-555555555555";
        // Vorbis style keys on the format, ID3/MP4 style keys on the stream.
        let t = parse(&format!(
            r#"{{"streams":[{{"tags":{{"MusicBrainz Album Id":"{r}"}}}}],"format":{{"filename":"/m/a.flac","tags":{{"MUSICBRAINZ_ARTISTID":"{a};{b}","MUSICBRAINZ_ALBUMARTISTID":"{b}"}}}}}}"#
        ));
        assert_eq!(t.artist_mbids, [a, b]);
        assert_eq!(
            (t.album_artist_mbids, &*t.release_mbid),
            (vec![b.into()], r)
        );
        let t = parse(&format!(
            r#"{{"format":{{"filename":"/m/b.mp3","tags":{{"MusicBrainz Artist Id":"{a}","MusicBrainz Album Artist Id":"{a}","MusicBrainz Album Id":"{r}"}}}}}}"#
        ));
        assert_eq!(t.artist_mbids, [a]);
        assert_eq!(
            (t.album_artist_mbids, &*t.release_mbid),
            (vec![a.into()], r)
        );
        let t = parse(
            r#"{"format":{"filename":"/m/c.mp3","tags":{"MusicBrainz Artist Id":"not an id"}}}"#,
        );
        assert!(t.artist_mbids.is_empty() && t.release_mbid.is_empty());
        // A name may contain ";" too, so a probed credit is not split without a look at the file.
        let t = parse(r#"{"format":{"filename":"/m/d.flac","tags":{"ARTIST":"Alice;Bob"}}}"#);
        assert!(t.artist == "Alice;Bob" && t.artist_values.is_empty());
        let command = ffprobe_scan_command();
        assert!(command.contains("musicbrainz_artistid"));
        assert!(command.contains(r"musicbrainz\ album\ id"));
    }

    #[test]
    fn probe_paths() {
        let nasty = "/m/$(reboot);`id`'\"x.mp3";
        let paths = [
            "/m/a.mp3",
            "-rf.mp3",
            nasty,
            "/m/new\nline.mp3",
            "/m/nul\0.mp3",
            "rel/b.mp3",
        ]
        .map(str::to_owned);
        let (stdin, sent) = encode_probe_paths(paths.iter());
        let expected = format!("/m/a.mp3\0./-rf.mp3\0{nasty}\0./rel/b.mp3\0");
        assert_eq!(stdin, expected.as_bytes());
        assert_eq!((sent.len(), &*sent["./-rf.mp3"]), (4, "-rf.mp3"));
    }

    struct Setup {
        server: TestServer,
        source: SftpSource,
        context: ConnectContext,
        cached: HashMap<String, Track>,
    }

    impl Setup {
        fn new(
            exec: impl Fn(&str, &[u8]) -> Option<(Vec<u8>, u32)> + Send + Sync + 'static,
        ) -> Self {
            let server = TestServer::start(exec);
            let source = SftpSource {
                id: "id".into(),
                host: "127.0.0.1".into(),
                port: server.port,
                user: USER.into(),
                root: "/music".into(),
                ..Default::default()
            };
            let context = ConnectContext {
                auth: Auth::Password(PASS.into()),
                main_pin: Some(server.fingerprint.clone()),
                preference: Arc::new(AddressPreference::new(HashSet::new(), |_| {})),
            };
            Self {
                server,
                source,
                context,
                cached: HashMap::new(),
            }
        }

        fn cache(&mut self, path: &str, size: u64) {
            let track = Track {
                path: path.into(),
                title: "cached".into(),
                size,
                mtime: MTIME.into(),
                has_audio_properties: true,
                ..Default::default()
            };
            self.cached.insert(path.into(), track);
        }

        fn scan(&self, progress: &dyn Fn(ScanProgress)) -> Result<SftpScan, ScanError> {
            let go = AtomicBool::new(false);
            let mut client = self.server.connect();
            let (source, context) = (&self.source, &self.context);
            scan(&mut client, source, context, &self.cached, progress, &go)
        }
    }

    fn paths(scan: &SftpScan, title: &str) -> Vec<String> {
        let wanted = scan.tracks.iter().filter(|t| t.title == title);
        let mut paths: Vec<_> = wanted.map(|t| t.path.clone()).collect();
        paths.sort();
        paths
    }

    /// A file that holds only an ID3v1 tag.
    fn tagged(title: &str) -> String {
        format!("TAG{title:\0<125}")
    }

    /// Answers like ffprobe for every path that does not contain "bad".
    fn probe(command: &str, stdin: &[u8]) -> Option<(Vec<u8>, u32)> {
        if command == ffprobe_check_command() {
            return Some((Vec::new(), 0));
        }
        let mut output = String::new();
        for path in String::from_utf8_lossy(stdin).split_terminator('\0') {
            if !path.contains("bad") {
                output +=
                    &format!(r#"{{"format":{{"filename":"{path}","tags":{{"title":"probed"}}}}}}"#);
            }
            output += "\n";
        }
        Some((output.into_bytes(), 0))
    }

    #[test]
    fn new_changed_and_deleted_files() {
        let mut setup = Setup::new(probe);
        setup.server.add("/music/new.mp3", "new");
        setup.server.add("/music/sub/changed.mp3", "changed");
        setup.server.add("/music/same.mp3", "same");
        setup.server.add("/music/bad.mp3", tagged("read by sftp"));
        setup.server.add("/music/cover.jpg", "x");
        setup.cache("/music/same.mp3", 4);
        setup.cache("/music/sub/changed.mp3", 1);
        setup.cache("/music/gone.mp3", 1);
        let steps = RefCell::new(Vec::new());
        let scan = setup.scan(&|step| steps.borrow_mut().push(step)).unwrap();
        assert_eq!(paths(&scan, "cached"), ["/music/same.mp3"]);
        let probed = ["/music/new.mp3", "/music/sub/changed.mp3"];
        assert_eq!(paths(&scan, "probed"), probed);
        assert_eq!(paths(&scan, "read by sftp"), ["/music/bad.mp3"]);
        assert_eq!(scan.tracks.len(), 4);
        assert_eq!((scan.mode, scan.error.clone()), (ScanSource::Mixed, None));
        assert_eq!((scan.files_found, scan.files_updated), (4, 3));
        assert_eq!(scan.tag_bytes_read, 128);
        let new = scan.tracks.iter().find(|t| t.path == probed[0]).unwrap();
        assert_eq!((&*new.source_id, new.size, new.mtime), ("id", 3, 1000));
        let sftp = ScanProgress::Sftp { done: 1, total: 1 };
        assert_eq!(steps.borrow().last(), Some(&sftp));

        // The next scan has nothing to read.
        let stored = scan.tracks.into_iter().map(|t| (t.path.clone(), t));
        setup.cached = stored.collect();
        let again = setup.scan(&|_| {}).unwrap();
        assert_eq!((again.mode, again.tracks.len()), (ScanSource::Cached, 4));
    }

    #[test]
    fn sftp_only_and_missing_ffprobe() {
        for mode in [ScanMode::SftpOnly, ScanMode::Auto] {
            let mut setup = Setup::new(|_, _| Some((Vec::new(), 1)));
            setup.server.add("/music/-a.mp3", tagged("tag"));
            setup.source.scan_mode = mode;
            let scan = setup.scan(&|_| {}).unwrap();
            assert_eq!(paths(&scan, "tag"), ["/music/-a.mp3"]);
            assert_eq!(scan.mode, ScanSource::Sftp);
        }
    }

    fn flac(comments: &[&str]) -> Vec<u8> {
        let mut block = [&[0; 4][..], &(comments.len() as u32).to_le_bytes()].concat();
        for comment in comments {
            block.extend((comment.len() as u32).to_le_bytes());
            block.extend(comment.bytes());
        }
        let length = block.len() as u8;
        [&b"fLaC\x84\0\0"[..], &[length], &block, &[0; 9000]].concat()
    }

    #[test]
    fn only_real_lists_of_joined_artists_are_split() {
        let setup = Setup::new(|command, stdin| {
            if command == ffprobe_check_command() {
                return Some((Vec::new(), 0));
            }
            let mut output = String::new();
            for path in String::from_utf8_lossy(stdin).split_terminator('\0') {
                let artist = if path.contains("plain") {
                    "Solo"
                } else {
                    "A;B"
                };
                output += &format!(
                    r#"{{"format":{{"filename":"{path}","tags":{{"title":"probed","artist":"{artist}","album_artist":"C;D"}}}}}}"#
                );
                output += "\n";
            }
            Some((
                output
                    .replace(r#""Solo","album_artist":"C;D""#, r#""Solo""#)
                    .into_bytes(),
                0,
            ))
        });
        let list = flac(&["ARTIST=A", "ARTIST=B", "ALBUMARTIST=C;D"]);
        setup.server.add("/music/list.flac", list);
        let name = flac(&["ARTIST=A;B", "ALBUMARTIST=C", "ALBUMARTIST=D"]);
        setup.server.add("/music/name.flac", name);
        setup.server.add("/music/plain.flac", vec![0; 200_000]);
        // The reader finds no tags here: what ffprobe said stays.
        setup.server.add("/music/untagged.flac", "x");
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!((scan.mode, scan.error.clone()), (ScanSource::Server, None));
        let artists = |name: &str| {
            let path = format!("/music/{name}.flac");
            let track = scan.tracks.iter().find(|t| t.path == path).unwrap();
            assert!(track.title == "probed" && track.has_audio_properties);
            let values = (track.artist_values.len(), track.album_artist_values.len());
            (&*track.artist, &*track.album_artist, values)
        };
        assert_eq!(artists("list"), ("A, B", "C;D", (2, 0)));
        assert_eq!(artists("name"), ("A;B", "C, D", (0, 2)));
        assert_eq!(artists("plain"), ("Solo", "", (0, 0)));
        assert_eq!(artists("untagged"), ("A;B", "C;D", (0, 0)));
        // The file without a ";" was not opened.
        assert!(scan.tag_bytes_read < 20_000, "{}", scan.tag_bytes_read);

        // A file that is gone by then keeps the probed text and is read again by the next scan.
        setup.server.shared.unreadable.store(true, Ordering::SeqCst);
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!(scan.error, Some(ScanError::FilesUnreadable(3)));
        let again = scan.tracks.iter().filter(|t| !t.has_audio_properties);
        assert_eq!((scan.tracks.len(), again.count()), (4, 3));
    }

    #[test]
    fn files_that_break_off_are_not_stored_as_untagged() {
        let mut setup = Setup::new(|_, _| Some((Vec::new(), 1)));
        setup.server.add("/music/a.mp3", tagged("tag"));
        setup.cache("/music/a.mp3", 1);
        setup.server.shared.unreadable.store(true, Ordering::SeqCst);
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!(paths(&scan, "cached"), ["/music/a.mp3"]);
        assert_eq!(scan.error, Some(ScanError::FilesUnreadable(1)));
    }

    #[test]
    fn listing_limits() {
        let setup = Setup::new(probe);
        for path in ["/music/1.mp3", "/music/a/2.mp3", "/music/a/b/3.mp3"] {
            setup.server.add(path, "x");
        }
        let client = setup.server.connect();
        let go = AtomicBool::new(false);
        let list = |limits| {
            let listing = list_music(&client, "/music", limits, &|_| {}, &go).unwrap();
            (listing.files.len(), listing.complete)
        };
        assert_eq!(list((3, 2)), (3, true));
        assert_eq!(list((3, 1)), (2, false));
        assert_eq!(list((2, 2)), (2, false));
        assert_eq!((MAX_FILES, MAX_DEPTH), (200_000, 24));
    }

    #[test]
    fn cancelling_ends_a_scan_of_a_stalled_server() {
        // The server stops at the first folder, then at the first file.
        for stall_at_file in [false, true] {
            let setup = Setup::new(|_, _| Some((Vec::new(), 1)));
            setup.server.add("/music/a.mp3", tagged("tag"));
            let mut client = setup.server.connect();
            client.open_sftp().unwrap();
            let cancel = AtomicBool::new(false);
            let stalled = &setup.server.shared.stalled;
            stalled.store(!stall_at_file, Ordering::SeqCst);
            let progress = |step| {
                if stall_at_file && matches!(step, ScanProgress::Listing { .. }) {
                    stalled.store(true, Ordering::SeqCst);
                }
            };
            let (source, context, cached) = (&setup.source, &setup.context, &setup.cached);
            let result = std::thread::scope(|threads| {
                let scan = threads
                    .spawn(|| scan(&mut client, source, context, cached, &progress, &cancel));
                while setup.server.shared.waiting.load(Ordering::SeqCst) == 0 {
                    std::thread::yield_now();
                }
                let start = std::time::Instant::now();
                cancel.store(true, Ordering::Relaxed);
                let result = scan.join().unwrap();
                assert!(start.elapsed() < std::time::Duration::from_secs(5));
                result
            });
            let error = result.map_or_else(Some, |scan| scan.error);
            assert_eq!(error, Some(ScanError::Cancelled));
        }
    }

    #[test]
    fn unlisted_folders_keep_their_cached_tracks() {
        let mut setup = Setup::new(probe);
        setup.source.root = "/".into();
        setup.server.add("/a.mp3", "a");
        setup.server.add("/locked/b.mp3", "b");
        setup.cache("/locked/b.mp3", 1);
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!(paths(&scan, "cached"), ["/locked/b.mp3"]);
        assert_eq!(paths(&scan, "probed"), ["/a.mp3"]);
        setup.source.root = "/locked".into();
        let error = setup.scan(&|_| {}).unwrap_err();
        assert!(matches!(error, ScanError::CannotListRoot(_)), "{error}");
    }

    #[test]
    fn a_server_that_dies_while_listing_fails_the_scan() {
        let mut setup = Setup::new(probe);
        setup.source.root = "/".into();
        setup.server.add("/a.mp3", "a");
        setup.server.add("/dying/b.mp3", "b");
        // Nothing new to read, so only the listing can tell.
        setup.cache("/a.mp3", 1);
        assert_eq!(setup.scan(&|_| {}), Err(ScanError::ConnectionLost));
    }

    #[test]
    fn names_that_are_not_utf8_are_scanned() {
        let mut setup = Setup::new(probe);
        let path = "/music/\u{ffff}C4/Bj\u{ffff}F6rk.mp3";
        setup.server.add(path, "untagged");
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!((scan.mode, scan.error.clone()), (ScanSource::Sftp, None));
        assert_eq!(paths(&scan, "Bj\u{fffd}rk"), [path]);
        setup.cached = scan
            .tracks
            .into_iter()
            .map(|t| (t.path.clone(), t))
            .collect();
        assert_eq!(setup.scan(&|_| {}).unwrap().mode, ScanSource::Cached);
    }

    #[test]
    fn a_lost_connection_is_reopened_for_the_fallback() {
        // The connection drops as soon as the probe starts.
        let setup =
            Setup::new(|command, _| (command == ffprobe_check_command()).then(|| (Vec::new(), 0)));
        setup.server.add("/music/a.mp3", tagged("tag"));
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!(paths(&scan, "tag"), ["/music/a.mp3"]);
        assert_eq!((scan.mode, scan.error), (ScanSource::Sftp, None));
        assert_eq!(setup.server.logins().len(), 2);

        // It cannot come back: the old rows stay.
        let mut setup = setup;
        setup.cache("/music/a.mp3", 1);
        setup.context.main_pin = Some("SHA256:AAAA".into());
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!(scan.error, Some(ScanError::ConnectionLost));
        assert_eq!(paths(&scan, "cached"), ["/music/a.mp3"]);
    }

    #[test]
    fn cancelling_keeps_what_was_read() {
        let setup = Setup::new(probe);
        for i in 0..30 {
            setup.server.add(&format!("/music/{i}.mp3"), "x");
        }
        setup.server.add("/music/bad.mp3", "x");
        let cancel = AtomicBool::new(false);
        let mut client = setup.server.connect();
        let progress = |step| {
            if matches!(step, ScanProgress::Server { .. }) {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let (source, context) = (&setup.source, &setup.context);
        let scan = scan(
            &mut client,
            source,
            context,
            &setup.cached,
            &progress,
            &cancel,
        );
        let scan = scan.unwrap();
        assert_eq!(scan.error, Some(ScanError::Cancelled));
        assert!((25..=30).contains(&scan.tracks.len()));
        let stopped = super::scan(
            &mut client,
            source,
            context,
            &setup.cached,
            &progress,
            &cancel,
        );
        assert_eq!(stopped, Err(ScanError::Cancelled));
    }

    /// The real command line in a real shell, with a stand-in for ffprobe in the user's own bin directory.
    #[cfg(unix)]
    #[test]
    fn scan_command_in_a_real_shell() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let home = tempfile::tempdir().unwrap();
        let probe = home.path().join("bin/ffprobe");
        std::fs::create_dir(home.path().join("bin")).unwrap();
        // Prints the last argument, over several lines like ffprobe does.
        let script = "#!/bin/sh\nfor last; do :; done\nprintf '{\"format\":\\n {\"filename\": \"%s\"}\\n}\\n' \"$last\"\n";
        std::fs::write(&probe, script).unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let folder = home.path().to_owned();
        let setup = Setup::new(move |command, stdin| {
            let mut shell = Command::new("/bin/sh")
                .args(["-c", command])
                .env("HOME", &folder)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let _ = shell.stdin.take().unwrap().write_all(stdin);
            let output = shell.wait_with_output().unwrap();
            Some((output.stdout, output.status.code().unwrap() as u32))
        });
        let names = ["$(id) it's `id`; x", "-rf", "ä  ö"];
        for name in names {
            setup.server.add(&format!("/music/{name}.mp3"), "x");
        }
        let scan = setup.scan(&|_| {}).unwrap();
        assert_eq!((scan.mode, scan.error), (ScanSource::Server, None));
        let mut titles: Vec<_> = scan.tracks.iter().map(|t| &*t.title).collect();
        titles.sort();
        assert_eq!(titles, names);
    }
}
