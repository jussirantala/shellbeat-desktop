//! Lyrics of a track: embedded tags, files next to it, then (opt-in) LRCLIB.

use crate::covers::{FileAccess, folder_len};
use crate::model::Track;
use crate::online::{self, HttpResponse};
use crate::settings::{read_bounded, write_atomic};
use crate::tags;
use sha1::{Digest, Sha1};
use std::path::Path;
use std::time::Duration;

const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
const MISS_AGE: Duration = Duration::from_secs(3 * 24 * 3600);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LyricLine {
    pub time_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lyrics {
    /// The lines carry timestamps.
    pub synced: bool,
    /// Synced lyrics sorted by time, otherwise empty.
    pub lines: Vec<LyricLine>,
    /// The text without timestamps, also for synced lyrics.
    pub plain: String,
}

impl Lyrics {
    pub fn is_empty(&self) -> bool {
        self.plain.trim().is_empty() && self.lines.is_empty()
    }

    /// The line being sung at `position_ms`.
    pub fn line_at(&self, position_ms: u64) -> Option<usize> {
        self.lines
            .partition_point(|line| line.time_ms <= position_ms)
            .checked_sub(1)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LyricsOrigin {
    #[default]
    None,
    Embedded,
    /// The extension of the file next to the track, ".lrc" or ".txt".
    Sidecar(&'static str),
    Online,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LyricsResult {
    pub lyrics: Option<Lyrics>,
    pub origin: LyricsOrigin,
    pub asked_online: bool,
}

/// "mm:ss", "mm:ss.xx" or "mm:ss.xxx" in milliseconds.
fn parse_timestamp(tag: &str) -> Option<i64> {
    let number = |text: &str, max_digits: usize| -> Option<i64> {
        let valid =
            (1..=max_digits).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
        valid.then(|| text.parse().ok())?
    };
    let (minutes, rest) = tag.split_once(':')?;
    let (seconds, fraction) = match rest.split_once(['.', ':']) {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (rest, None),
    };
    let fraction = match fraction {
        Some(f) => number(f, 3)? * [100, 10, 1][f.len() - 1],
        None => 0,
    };
    Some(number(minutes, 3)? * 60_000 + number(seconds, 2)? * 1000 + fraction)
}

/// LRC text with [mm:ss.xx] tags (several per line, and [offset:ms]); text without any timestamp becomes plain lyrics.
pub fn parse_lyrics_text(input: &str) -> Lyrics {
    let text = input.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut offset = 0i64;
    let mut lines = Vec::new();
    let mut plain = Vec::new();
    for mut line in text.split('\n') {
        let mut times = Vec::new();
        let mut metadata = false;
        while let Some((tag, rest)) = line.strip_prefix('[').and_then(|l| l.split_once(']')) {
            if let Some(time) = parse_timestamp(tag) {
                times.push(time);
                line = rest;
                continue;
            }
            if times.is_empty()
                && let Some((name, value)) = tag.split_once(':')
            {
                if name.eq_ignore_ascii_case("offset") {
                    offset = value.trim().parse().unwrap_or(0);
                    metadata = true;
                } else {
                    // [ar:..], [ti:..], [al:..], [by:..], [re:..], [ve:..]
                    metadata = name.starts_with(char::is_alphabetic) && name.chars().count() <= 3;
                }
            }
            break; // anything else is lyric text such as "[Chorus]"
        }
        if metadata {
            continue;
        }
        let line = line.trim();
        plain.push(line);
        lines.extend(times.into_iter().map(|time| LyricLine {
            time_ms: time.saturating_add(offset).max(0) as u64,
            text: line.to_owned(),
        }));
    }
    lines.sort_by_key(|line| line.time_ms);
    Lyrics {
        synced: !lines.is_empty(),
        lines,
        plain: plain.join("\n").trim().to_owned(),
    }
}

/// Files next to the track that may hold its lyrics, in order of preference, with their extension.
pub fn sidecar_paths(source_id: &str, track_path: &str) -> [(String, &'static str); 2] {
    let name_start = folder_len(source_id, track_path);
    let base = match track_path.rfind('.') {
        Some(dot) if dot > name_start => &track_path[..dot],
        _ => track_path,
    };
    [".lrc", ".txt"].map(|extension| (format!("{base}{extension}"), extension))
}

/// LRCLIB request for an exact lookup; empty fields and a zero duration are left out.
pub fn lrclib_get_url(artist: &str, title: &str, album: &str, duration_secs: u32) -> String {
    let duration = match duration_secs {
        0 => String::new(),
        n => n.to_string(),
    };
    let mut items = vec![
        ("artist_name", artist),
        ("track_name", title),
        ("album_name", album),
        ("duration", &duration),
    ];
    items.retain(|(_, value)| !value.is_empty());
    online::url_with_query("https://lrclib.net/api/get", &items)
}

/// Prefers synced lyrics. `None` for errors, instrumental tracks and empty answers.
pub fn parse_lrclib_response(json: &[u8]) -> Option<Lyrics> {
    let answer: serde_json::Value = serde_json::from_slice(json).ok()?;
    if answer["instrumental"].as_bool() == Some(true) {
        return None;
    }
    let text = |name: &str| answer[name].as_str().unwrap_or_default();
    let synced = parse_lyrics_text(text("syncedLyrics"));
    if synced.synced {
        return Some(synced);
    }
    let plain = Lyrics {
        synced: false,
        lines: Vec::new(),
        ..parse_lyrics_text(text("plainLyrics"))
    };
    (!plain.is_empty()).then_some(plain)
}

/// Blocking lookup. `online` allows asking LRCLIB; its answers are cached in `cache_dir`, hits forever and misses for
/// three days.
pub fn find_lyrics(
    track: &Track,
    online: bool,
    files: &dyn FileAccess,
    cache_dir: &Path,
) -> LyricsResult {
    find_lyrics_with(track, online, files, cache_dir, &|url| {
        online::https_get(url, Duration::from_secs(15), MAX_RESPONSE_BYTES)
    })
}

fn find_lyrics_with(
    track: &Track,
    online: bool,
    files: &dyn FileAccess,
    cache_dir: &Path,
    get: &dyn Fn(&str) -> HttpResponse,
) -> LyricsResult {
    if let Some((text, origin)) = stored_text(track, files) {
        let lyrics = parse_lyrics_text(&text);
        if !lyrics.is_empty() {
            return LyricsResult {
                lyrics: Some(lyrics),
                origin,
                asked_online: false,
            };
        }
    }
    if !online {
        return LyricsResult::default();
    }
    let (json, asked_online) = lrclib_answer(track, cache_dir, get);
    let lyrics = json.and_then(|json| parse_lrclib_response(&json));
    LyricsResult {
        origin: match lyrics {
            Some(_) => LyricsOrigin::Online,
            None => LyricsOrigin::None,
        },
        lyrics,
        asked_online,
    }
}

fn stored_text(track: &Track, files: &dyn FileAccess) -> Option<(String, LyricsOrigin)> {
    let not_blank = |text: &String| !text.trim().is_empty();
    let embedded = files
        .open(&track.source_id, &track.path)
        .and_then(|mut file| tags::embedded_lyrics(&mut *file, &track.path))
        .filter(not_blank);
    if let Some(text) = embedded {
        return Some((text, LyricsOrigin::Embedded));
    }
    sidecar_paths(&track.source_id, &track.path)
        .into_iter()
        .find_map(|(path, extension)| {
            let data = files.read(&track.source_id, &path, MAX_SIDECAR_BYTES)?;
            let text = String::from_utf8_lossy(&data);
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
            not_blank(&text).then_some((text, LyricsOrigin::Sidecar(extension)))
        })
}

/// The cached or fresh LRCLIB answer and whether the service was asked.
fn lrclib_answer(
    track: &Track,
    cache_dir: &Path,
    get: &dyn Fn(&str) -> HttpResponse,
) -> (Option<Vec<u8>>, bool) {
    let dir = cache_dir.join("lyrics");
    let hit = dir.join(cache_key(track) + ".json");
    let miss = hit.with_extension("miss");
    if let Ok(json) = read_bounded(&hit, MAX_RESPONSE_BYTES) {
        return (Some(json), false);
    }
    if online::is_recent_miss(&miss, MISS_AGE) {
        return (None, false);
    }
    let answer = get(&lrclib_get_url(
        &track.artist,
        &track.title,
        &track.album,
        track.duration_secs,
    ));
    // The cache is a convenience: a failed write only means asking again.
    let _ = std::fs::create_dir_all(&dir);
    if parse_lrclib_response(&answer.body).is_some() {
        let _ = write_atomic(&hit, &answer.body);
    } else if answer.status == 404 || (answer.status == 200 && !answer.body.is_empty()) {
        let _ = write_atomic(&miss, b"-");
    }
    (Some(answer.body), true)
}

fn cache_key(track: &Track) -> String {
    let text = format!(
        "{}\n{}\n{}\n{}",
        track.artist, track.title, track.album, track.duration_secs
    );
    hex(&text)
}

/// SHA-1 of the text as hexadecimal: a stable cache file name that does not show paths or tags.
pub(crate) fn hex(text: &str) -> String {
    Sha1::digest(text)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::covers::LocalFiles;
    use crate::covers::tests::flac;
    use std::cell::Cell;
    use std::fs;

    fn times(lyrics: &Lyrics) -> Vec<(u64, &str)> {
        lyrics
            .lines
            .iter()
            .map(|l| (l.time_ms, l.text.as_str()))
            .collect()
    }

    #[test]
    fn lrc() {
        let l = parse_lyrics_text(
            "\u{feff}[ar:Some Band]\n[ti:Song]\n[offset:+500]\r\n[00:01.50]First line\n[00:05.00][01:02.25]Repeated\n[00:03]Second\n[Chorus]\n\n[00:10.123]  Last  \n",
        );
        assert!(l.synced);
        assert_eq!(
            times(&l),
            [
                (2000, "First line"),
                (3500, "Second"),
                (5500, "Repeated"),
                (10623, "Last"),
                (62750, "Repeated")
            ]
        );
        assert!(!l.plain.contains("Some Band") && l.plain.contains("[Chorus]"));
        assert_eq!(l.line_at(1999), None);
        assert_eq!(l.line_at(3500), Some(1));
        assert_eq!(l.line_at(u64::MAX), Some(4));

        let early = parse_lyrics_text("[offset:-5000]\n[00:01.00]Early");
        assert_eq!(times(&early), [(0, "Early")]);
        let huge = parse_lyrics_text("[offset:9223372036854775807]\n[00:01.00]x");
        assert_eq!(huge.lines[0].time_ms, i64::MAX as u64);
    }

    #[test]
    fn plain_text() {
        let l = parse_lyrics_text("Line one\r\nLine two\n\n[Verse 2]\nLine three\n");
        assert!(!l.synced && l.lines.is_empty());
        assert_eq!(l.plain, "Line one\nLine two\n\n[Verse 2]\nLine three");
        assert!(parse_lyrics_text("").is_empty());
        assert!(parse_lyrics_text("  \n \n").is_empty());
    }

    #[test]
    fn broken_tags_stay_text() {
        let l = parse_lyrics_text("[00:xx]nope\n[12:34\n[]\n[99:99.999]late");
        assert_eq!(times(&l), [(99 * 60_000 + 99_999, "late")]);
        assert!(l.plain.contains("[00:xx]nope") && l.plain.contains("[12:34"));
        for bad in [
            "1", ":1", "1:", "1234:00", "1:234", "1:2.", "1:2.3456", "+1:2", "1:2.é",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
        assert_eq!(parse_timestamp("1:2.5"), Some(62_500));
        assert_eq!(parse_timestamp("1:2:05"), Some(62_050));
    }

    #[test]
    fn sidecars() {
        let paths = |path| sidecar_paths("server", path).map(|(path, _)| path);
        assert_eq!(
            paths("/m/a b/Song.mp3"),
            ["/m/a b/Song.lrc", "/m/a b/Song.txt"]
        );
        assert_eq!(paths("/m/a.b/Song"), ["/m/a.b/Song.lrc", "/m/a.b/Song.txt"]);
        assert_eq!(paths("/m/.hidden"), ["/m/.hidden.lrc", "/m/.hidden.txt"]);
        #[cfg(windows)]
        assert_eq!(sidecar_paths("", r"C:\a.b\Song")[0].0, r"C:\a.b\Song.lrc");
    }

    #[test]
    fn lrclib() {
        assert_eq!(
            lrclib_get_url("A + B", "Song: \"x\"", "Album", 215),
            "https://lrclib.net/api/get?artist_name=A%20%2B%20B&track_name=Song%3A%20%22x%22&album_name=Album&duration=215"
        );
        assert_eq!(
            lrclib_get_url("A", "T", "", 0),
            "https://lrclib.net/api/get?artist_name=A&track_name=T"
        );

        let l = parse_lrclib_response(br#"{"id":1,"instrumental":false,"plainLyrics":"a\nb","syncedLyrics":"[00:01.00]a\n[00:02.00]b"}"#).unwrap();
        assert_eq!(times(&l), [(1000, "a"), (2000, "b")]);
        assert!(l.synced && l.plain == "a\nb");
        let p =
            parse_lrclib_response(br#"{"plainLyrics":"just text","syncedLyrics":null}"#).unwrap();
        assert!(!p.synced && p.plain == "just text");
        for nothing in [
            r#"{"instrumental":true,"plainLyrics":"x"}"#,
            r#"{"code":404,"name":"NotFound","message":"Failed to find specified track"}"#,
            "",
            "<html>",
            "[]",
            r#"{"plainLyrics":"   ","syncedLyrics":""}"#,
        ] {
            assert_eq!(parse_lrclib_response(nothing.as_bytes()), None, "{nothing}");
        }
    }

    fn track(dir: &Path) -> Track {
        Track {
            path: dir.join("Artist - Song.flac").to_str().unwrap().into(),
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_secs: 231,
            ..Default::default()
        }
    }

    #[test]
    fn embedded_then_sidecar_then_online() {
        let dir = tempfile::tempdir().unwrap();
        let track = track(dir.path());
        let sidecar = dir.path().join("Artist - Song.lrc");
        let comment = b"LYRICS=Embedded lyrics";
        let mut comments = 0u32.to_le_bytes().to_vec();
        comments.extend(1u32.to_le_bytes());
        comments.extend((comment.len() as u32).to_le_bytes());
        comments.extend(comment);
        fs::write(&track.path, flac(4, &comments)).unwrap();
        fs::write(&sidecar, "[00:02.00]Sidecar lyrics").unwrap();
        let cache = dir.path().join("cache");
        let lookup = |online| {
            let answer = |_: &str| HttpResponse {
                status: 200,
                body: br#"{"plainLyrics":"Online lyrics"}"#.to_vec(),
            };
            let result = find_lyrics_with(&track, online, &LocalFiles, &cache, &answer);
            let plain = result.lyrics.map(|l| l.plain).unwrap_or_default();
            (result.origin, plain, result.asked_online)
        };
        assert_eq!(
            lookup(true),
            (LyricsOrigin::Embedded, "Embedded lyrics".into(), false)
        );
        fs::write(&track.path, "no tags").unwrap();
        assert_eq!(
            lookup(true),
            (
                LyricsOrigin::Sidecar(".lrc"),
                "Sidecar lyrics".into(),
                false
            )
        );
        fs::write(&sidecar, "\u{feff} \n").unwrap(); // a blank file does not hide the next one
        fs::write(sidecar.with_extension("txt"), "Text lyrics").unwrap();
        assert_eq!(
            lookup(true),
            (LyricsOrigin::Sidecar(".txt"), "Text lyrics".into(), false)
        );
        fs::remove_file(sidecar.with_extension("txt")).unwrap();
        assert_eq!(lookup(false), (LyricsOrigin::None, String::new(), false));
        let online = (LyricsOrigin::Online, "Online lyrics".to_owned());
        assert_eq!(lookup(true), (online.0, online.1.clone(), true));
        assert_eq!(lookup(true), (online.0, online.1, false)); // from the disk cache
    }

    #[test]
    fn only_a_real_answer_is_remembered_as_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let track = track(dir.path());
        let calls = Cell::new(0);
        let ask = |status, body: &str| {
            let result = find_lyrics_with(&track, true, &LocalFiles, dir.path(), &|_| {
                calls.set(calls.get() + 1);
                HttpResponse {
                    status,
                    body: body.into(),
                }
            });
            assert_eq!(result.lyrics, None);
            result.asked_online
        };
        assert!(ask(0, "") && ask(503, "") && ask(200, ""));
        assert!(ask(404, ""));
        assert!(!ask(404, ""));
        assert_eq!(calls.get(), 4);
    }
}
