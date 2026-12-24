//! Tags, embedded lyrics and embedded pictures of audio files, read through any seekable reader.
//!
//! The reader may be a remote file, so everything is found by seeking and all sizes from the file are bounded.
//! lofty decodes ID3v2 frames, FLAC and Ogg. MP4 boxes, the MPEG header and WAV are read here: lofty requires an
//! `ftyp` box, does not know segment indexes and may search a whole damaged file for a frame header.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::AudioFile;
use lofty::flac::FlacFile;
use lofty::id3::v2::{
    AttachedPictureFrame, ExtendedTextFrame, FrameFlags, FrameId, Id3v2Version,
    TextInformationFrame, UnsynchronizedTextFrame,
};
use lofty::ogg::tag::VorbisComments;
use lofty::ogg::{OggPictureStorage, OpusFile, VorbisFile};

use crate::model::Track;

pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// File names that count as folder artwork, in order of preference (matched case-insensitively).
pub const FOLDER_COVER_NAMES: [&str; 9] = [
    "cover.jpg",
    "folder.jpg",
    "front.jpg",
    "albumart.jpg",
    "cover.png",
    "folder.png",
    "front.png",
    "cover.jpeg",
    "folder.jpeg",
];

const MAX_TAG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LYRICS_BYTES: u64 = 1024 * 1024;
const MAX_PICTURE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SECONDS: u64 = 1_000_000;

pub fn is_music_file_name(name: &str) -> bool {
    matches!(
        suffix(name).as_str(),
        "mp3" | "flac" | "m4a" | "aac" | "ogg" | "opus" | "wav" | "alac"
    )
}

/// The year of a tag date such as "2024-12-17"; 0 when it does not start with four digits.
pub fn parse_tag_year(text: &str) -> i32 {
    text.trim()
        .get(..4)
        .filter(|year| year.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|year| year.parse().ok())
        .unwrap_or(0)
}

/// True when a cached track still describes the file: same size and modification time, and it was read completely.
pub fn cached_track_is_current(cached: &Track, size: u64, mtime: i64) -> bool {
    cached.size == size && cached.mtime == mtime && cached.has_audio_properties
}

/// Reads the tags and audio properties. `path` only selects the format by suffix and gives the fallback title.
/// The caller fills in `source_id`, `size` and `mtime`.
pub fn read_track(reader: &mut dyn ReadSeek, path: &str) -> Track {
    let mut track = Track {
        path: path.to_owned(),
        has_audio_properties: true,
        ..Track::default()
    };
    let size = stream_size(reader).unwrap_or(0);
    // A damaged file keeps whatever was read before the damage.
    let _ = match suffix(path).as_str() {
        "flac" => read_flac(reader, &mut track),
        extension @ ("mp3" | "aac") => read_mp3(reader, size, extension == "mp3", &mut track),
        "m4a" | "alac" => read_mp4(&mut Boxes::new(reader, size), 0, size, 0, &mut track),
        "wav" => read_wav(reader, size, &mut track),
        "ogg" | "opus" => read_ogg(reader, &mut track),
        _ => None,
    };
    if track.artist.is_empty() {
        track.artist = track.album_artist.clone();
        track.artist_values = track.album_artist_values.clone();
    }
    if track.bitrate == 0 {
        track.bitrate = average_bitrate(size, u64::from(track.duration_secs) * 1000);
    }
    if track.title.is_empty() {
        track.title = file_stem(path).to_owned();
    }
    track
}

/// `read_track` for a local file, with the exact duration of a fragmented MP4. A file that cannot be opened gives a
/// track without audio properties, so the next scan reads it again.
pub fn read_local_track(path: &str) -> Track {
    let Ok(file) = File::open(path) else {
        return Track {
            path: path.to_owned(),
            title: file_stem(path).to_owned(),
            ..Track::default()
        };
    };
    let mut reader = BufReader::new(file);
    let mut track = read_track(&mut reader, path);
    if is_mp4(path) {
        let size = stream_size(&mut reader).unwrap_or(0);
        if let Some(ms) = indexed_mp4_duration_ms(&mut reader, size) {
            track.indexed_duration_ms = ms;
            track.duration_secs = ((ms + 500) / 1000) as u32;
            track.bitrate = average_bitrate(size, ms);
        }
    }
    track
}

/// Lyrics from ID3v2 USLT, a Vorbis comment of a FLAC file or the MP4 lyrics item.
pub fn embedded_lyrics(reader: &mut dyn ReadSeek, path: &str) -> Option<String> {
    let text = match suffix(path).as_str() {
        "mp3" => {
            return id3_frames(
                reader,
                |id| id == b"USLT",
                MAX_LYRICS_BYTES,
                |_, body, version| {
                    let frame = UnsynchronizedTextFrame::parse(
                        &mut &body[..],
                        ParsingMode::BestAttempt,
                        FrameFlags::default(),
                        version,
                    );
                    let text = frame.ok()??.content.into_owned();
                    (!text.trim().is_empty()).then_some(text)
                },
            );
        }
        "flac" => {
            let options = tag_options().read_properties(false);
            let flac = FlacFile::read_from(&mut Budget::rewound(reader)?, options).ok()?;
            let is_lyrics = |key: &str| {
                ["LYRICS", "UNSYNCEDLYRICS", "UNSYNCED LYRICS"]
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
            };
            flac.vorbis_comments()?
                .items()
                .find(|(key, value)| is_lyrics(key) && !value.trim().is_empty())?
                .1
                .to_owned()
        }
        "m4a" | "alac" => {
            let bytes = mp4_item(reader, *b"\xa9lyr", MAX_LYRICS_BYTES)?;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        _ => return None,
    };
    Some(text)
}

/// The encoded bytes of the first embedded cover picture.
pub fn embedded_picture(reader: &mut dyn ReadSeek, path: &str) -> Option<Vec<u8>> {
    match suffix(path).as_str() {
        "mp3" | "aac" => id3_frames(
            reader,
            |id| id == b"APIC",
            MAX_PICTURE_BYTES,
            |_, body, version| {
                let frame = AttachedPictureFrame::parse(
                    &mut &body[..],
                    ParsingMode::BestAttempt,
                    FrameFlags::default(),
                    version,
                );
                let data = frame.ok()?.picture.data().to_vec();
                (!data.is_empty()).then_some(data)
            },
        ),
        "flac" => {
            let options = ParseOptions::new().read_tags(false).read_properties(false);
            let mut budget = Budget::rewound(reader)?;
            budget.left = 3 * MAX_PICTURE_BYTES;
            let flac = FlacFile::read_from(&mut budget, options).ok()?;
            let data = flac.pictures().first()?.0.data();
            (!data.is_empty() && data.len() as u64 <= MAX_PICTURE_BYTES).then(|| data.to_vec())
        }
        "m4a" | "alac" => mp4_item(reader, *b"covr", MAX_PICTURE_BYTES),
        _ => None,
    }
}

/// Fragmented MP4 still needs an initialization box; standalone media segments cannot be played.
/// This is a preflight check, not a full validator.
pub fn has_mp4_initialization(reader: &mut dyn ReadSeek) -> bool {
    let Some(end) = stream_size(reader) else {
        return false;
    };
    let mut boxes = Boxes::new(reader, end);
    let mut pos = 0;
    while let Some(item) = boxes.next(pos, end) {
        if &item.kind == b"moov" && item.end > item.inner {
            return true;
        }
        pos = item.end;
    }
    false
}

/// The file name without its folder. Remote paths always use '/'.
fn file_name(path: &str) -> &str {
    let is_separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    path.rsplit(is_separator).next().unwrap_or(path)
}

fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn suffix(path: &str) -> String {
    file_name(path)
        .rsplit_once('.')
        .map_or_else(String::new, |(_, suffix)| suffix.to_ascii_lowercase())
}

fn is_mp4(path: &str) -> bool {
    matches!(suffix(path).as_str(), "m4a" | "alac")
}

fn average_bitrate(bytes: u64, duration_ms: u64) -> u32 {
    let bits = bytes.saturating_mul(8000);
    bits.checked_div(duration_ms)
        .map_or(0, |rate| rate.min(i32::MAX as u64) as u32)
}

fn stream_size(reader: &mut dyn ReadSeek) -> Option<u64> {
    reader.seek(SeekFrom::End(0)).ok()
}

/// Exactly `length` bytes from the current position. The buffer grows with the data that really exists.
fn read_bytes(reader: &mut dyn ReadSeek, length: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    Read::take(reader, length).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == length).then_some(bytes)
}

fn read_bytes_at(reader: &mut dyn ReadSeek, pos: u64, length: u64) -> Option<Vec<u8>> {
    reader.seek(SeekFrom::Start(pos)).ok()?;
    read_bytes(reader, length)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(field.try_into().ok()?))
}

fn be64(bytes: &[u8], at: usize) -> Option<u64> {
    let field = bytes.get(at..at.checked_add(8)?)?;
    Some(u64::from_be_bytes(field.try_into().ok()?))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    be32(bytes, at).map(u32::swap_bytes)
}

fn sync_safe(bytes: &[u8], at: usize) -> Option<u32> {
    let packed = be32(bytes, at)?;
    (packed & 0x8080_8080 == 0).then(|| {
        packed
            .to_be_bytes()
            .iter()
            .fold(0, |size, &byte| (size << 7) | u32::from(byte))
    })
}

/// Fails reads after a number of bytes, so a damaged file cannot make lofty read all of a remote file.
struct Budget<'a> {
    inner: &'a mut dyn ReadSeek,
    left: u64,
}

impl<'a> Budget<'a> {
    fn rewound(inner: &'a mut dyn ReadSeek) -> Option<Self> {
        inner.rewind().ok()?;
        Some(Self {
            inner,
            left: MAX_TAG_BYTES + 256 * 1024,
        })
    }
}

impl Read for Budget<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 && !buffer.is_empty() {
            return Err(io::Error::other("tag read budget exhausted"));
        }
        let length = buffer
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let count = self.inner.read(&mut buffer[..length])?;
        self.left -= count as u64;
        Ok(count)
    }
}

impl Seek for Budget<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn tag_options() -> ParseOptions {
    ParseOptions::new()
        .read_cover_art(false)
        .implicit_conversions(false)
}

/// The text up to the first NUL, trimmed.
fn clean(text: &str) -> &str {
    text.split('\0').next().unwrap_or_default().trim()
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

fn set_if_empty(field: &mut String, value: &str) {
    if field.is_empty() {
        *field = value.to_owned();
    }
}

/// "3" or "3/12".
fn parse_track_number(text: &str) -> u32 {
    let number = text.split('/').next().unwrap_or_default().trim().parse();
    number.ok().filter(|n| *n < 10_000).unwrap_or(0)
}

/// Several names of one tag: the credit is the names joined with ", " and the list is kept; one name is just the credit.
fn assign_credit<'a>(
    credit: &mut String,
    values: &mut Vec<String>,
    found: impl IntoIterator<Item = &'a str>,
) {
    if !credit.is_empty() {
        return;
    }
    let mut names: Vec<String> = Vec::new();
    for name in found {
        if !name.is_empty() && !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    *credit = names.join(", ");
    if names.len() > 1 {
        *values = names;
    }
}

/// Lowercase UUIDs that stand alone in the text.
fn music_brainz_ids(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_ascii_hexdigit() && c != '-')
        .filter(|word| {
            word.len() == 36
                && word
                    .bytes()
                    .enumerate()
                    .all(|(i, byte)| matches!(i, 8 | 13 | 18 | 23) == (byte == b'-'))
        })
        .map(str::to_ascii_lowercase)
}

/// Stores the ids when the description of a TXXX frame, Vorbis comment or MP4 item is a "MusicBrainz ... Id".
fn add_mbids(track: &mut Track, description: &str, text: &str) {
    let name: String = description
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_')
        .flat_map(char::to_lowercase)
        .collect();
    let ids = match name.as_str() {
        "musicbrainzartistid" => &mut track.artist_mbids,
        "musicbrainzalbumartistid" => &mut track.album_artist_mbids,
        "musicbrainzalbumid" => {
            if track.release_mbid.is_empty() {
                track.release_mbid = music_brainz_ids(text).next().unwrap_or_default();
            }
            return;
        }
        _ => return,
    };
    for id in music_brainz_ids(text) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
}

/// Calls `visit` with the wanted ID3v2.3/2.4 frames until it returns a value; other frames are skipped by seeking.
/// Transformed tags and frames (unsynchronisation, compression, encryption) are not supported.
fn id3_frames<T>(
    reader: &mut dyn ReadSeek,
    wanted: impl Fn(&[u8]) -> bool,
    max_length: u64,
    mut visit: impl FnMut(&[u8], &[u8], Id3v2Version) -> Option<T>,
) -> Option<T> {
    let header = read_bytes_at(reader, 0, 10)?;
    let version = match (header.starts_with(b"ID3"), header[3]) {
        (true, 3) => Id3v2Version::V3,
        (true, 4) => Id3v2Version::V4,
        _ => return None,
    };
    let length_at = |bytes: &[u8], at| match version {
        Id3v2Version::V4 => sync_safe(bytes, at),
        _ => be32(bytes, at),
    };
    let end = u64::from(sync_safe(&header, 6)?) + 10;
    let mut pos = 10;
    if header[5] & 0x80 != 0 {
        return None;
    }
    if header[5] & 0x40 != 0 {
        let length = u64::from(length_at(&read_bytes(reader, 4)?, 0)?);
        // The ID3v2.3 size does not count its own four bytes.
        pos += if version == Id3v2Version::V4 {
            length
        } else {
            length + 4
        };
        if pos < 14 {
            return None;
        }
    }
    while pos + 10 <= end {
        let frame = read_bytes_at(reader, pos, 10)?;
        let length = u64::from(length_at(&frame, 4)?);
        pos += 10;
        if frame[0] == 0 || length == 0 || length > end - pos {
            return None;
        }
        let id = &frame[..4];
        if frame[9] == 0 && length <= max_length && wanted(id) {
            let found = visit(id, &read_bytes(reader, length)?, version);
            if found.is_some() {
                return found;
            }
        }
        pos += length;
    }
    None
}

/// All strings of a text frame, separated by NUL.
fn id3_text(body: &[u8], version: Id3v2Version) -> String {
    TextInformationFrame::parse(
        &mut &body[..],
        ParsingMode::BestAttempt,
        FrameId::Valid(Cow::Borrowed("TIT2")),
        FrameFlags::default(),
        version,
    )
    .ok()
    .flatten()
    .map(|frame| frame.value.into_owned())
    .unwrap_or_default()
}

fn read_id3_frame(track: &mut Track, id: &[u8], body: &[u8], version: Id3v2Version) {
    if id == b"TXXX" {
        let frame = ExtendedTextFrame::parse(
            &mut &body[..],
            ParsingMode::BestAttempt,
            FrameFlags::default(),
            version,
        );
        if let Ok(Some(frame)) = frame {
            add_mbids(track, &frame.description, &frame.content);
        }
        return;
    }
    let text = id3_text(body, version);
    // Only ID3v2.4 defines several values in one text frame.
    let values = if version == Id3v2Version::V4 {
        text.split('\0').map(str::trim).collect()
    } else {
        vec![clean(&text)]
    };
    match id {
        b"TIT2" => set_if_empty(&mut track.title, clean(&text)),
        b"TALB" => set_if_empty(&mut track.album, clean(&text)),
        b"TPE1" => assign_credit(&mut track.artist, &mut track.artist_values, values),
        b"TPE2" => assign_credit(
            &mut track.album_artist,
            &mut track.album_artist_values,
            values,
        ),
        b"TDRC" | b"TYER" if track.year == 0 => track.year = parse_tag_year(&text),
        b"TRCK" if track.number == 0 => track.number = parse_track_number(clean(&text)),
        _ => {}
    }
}

fn read_mp3(
    reader: &mut dyn ReadSeek,
    size: u64,
    has_mpeg_header: bool,
    track: &mut Track,
) -> Option<()> {
    let _: Option<()> = id3_frames(
        reader,
        |id| {
            matches!(
                id,
                b"TIT2" | b"TALB" | b"TPE1" | b"TPE2" | b"TDRC" | b"TYER" | b"TRCK" | b"TXXX"
            )
        },
        MAX_TAG_BYTES,
        |id, body, version| {
            read_id3_frame(track, id, body, version);
            None
        },
    );
    if has_mpeg_header {
        let tag_end = read_bytes_at(reader, 0, 10)
            .filter(|header| header.starts_with(b"ID3"))
            .and_then(|header| sync_safe(&header, 6))
            .map_or(0, |length| 10 + u64::from(length));
        read_mpeg_properties(reader, tag_end, size, track);
    }

    let footer = read_bytes_at(reader, size.checked_sub(128)?, 128)?;
    if !footer.starts_with(b"TAG") {
        return None;
    }
    set_if_empty(&mut track.title, clean(&latin1(&footer[3..33])));
    set_if_empty(&mut track.artist, clean(&latin1(&footer[33..63])));
    set_if_empty(&mut track.album, clean(&latin1(&footer[63..93])));
    // ID3v1.1: a zero byte before the track byte marks it as present.
    if track.number == 0 && footer[125] == 0 {
        track.number = u32::from(footer[126]);
    }
    Some(())
}

/// Duration from the Xing/Info frame count, else from the bitrate of the first frame.
fn read_mpeg_properties(
    reader: &mut dyn ReadSeek,
    offset: u64,
    size: u64,
    track: &mut Track,
) -> Option<()> {
    const MPEG1_KBPS: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const MPEG2_KBPS: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    const RATES: [u32; 3] = [44_100, 48_000, 32_000];
    let data = read_bytes_at(reader, offset, size.checked_sub(offset)?.min(4096))?;
    for at in 0..data.len() {
        let header = be32(&data, at)?;
        let version = (header >> 19) & 3;
        let layer = (header >> 17) & 3;
        let rate = ((header >> 12) & 15) as usize;
        let sample = ((header >> 10) & 3) as usize;
        if header >> 21 != 0x7ff
            || version == 1
            || layer != 1
            || rate == 0
            || rate == 15
            || sample == 3
        {
            continue;
        }
        let mpeg1 = version == 3;
        track.sample_rate = RATES[sample]
            / match version {
                3 => 1,
                2 => 2,
                _ => 4,
            };
        track.bitrate = 1000
            * if mpeg1 {
                MPEG1_KBPS[rate]
            } else {
                MPEG2_KBPS[rate]
            };
        let mono = (header >> 6) & 3 == 3;
        let checksum = if header & 0x10000 == 0 { 2 } else { 0 };
        let side_info = match (mpeg1, mono) {
            (true, false) => 32,
            (false, true) => 9,
            _ => 17,
        };
        let xing = at + 4 + checksum + side_info;
        let mut seconds = (size - offset - at as u64) as f64 * 8.0 / f64::from(track.bitrate);
        let has_frame_count = matches!(data.get(xing..xing + 4), Some(b"Xing" | b"Info"))
            && be32(&data, xing + 4).is_some_and(|flags| flags & 1 != 0);
        if has_frame_count && let Some(frames) = be32(&data, xing + 8).filter(|n| *n > 0) {
            let samples = if mpeg1 { 1152.0 } else { 576.0 };
            seconds = f64::from(frames) * samples / f64::from(track.sample_rate);
            track.bitrate = 0; // VBR: use the file size and the frame-count duration
        }
        if seconds < MAX_SECONDS as f64 {
            track.duration_secs = (seconds + 0.5) as u32;
        }
        return Some(());
    }
    None
}

fn read_vorbis_comments(comments: &VorbisComments, track: &mut Track) {
    let mut artists = Vec::new();
    let mut album_artists = Vec::new();
    let mut album_artist_key: Option<String> = None;
    for (key, value) in comments.items() {
        let key = key.to_ascii_uppercase();
        let value = clean(value);
        match key.as_str() {
            "TITLE" => set_if_empty(&mut track.title, value),
            "ALBUM" => set_if_empty(&mut track.album, value),
            "ARTIST" => artists.push(value),
            "ALBUMARTIST" | "ALBUM ARTIST" | "ALBUM_ARTIST" => {
                // One spelling of the key only.
                if *album_artist_key.get_or_insert_with(|| key.clone()) == key {
                    album_artists.push(value);
                }
            }
            "DATE" if track.year == 0 => track.year = parse_tag_year(value),
            "TRACKNUMBER" if track.number == 0 => track.number = parse_track_number(value),
            _ => add_mbids(track, &key, value),
        }
    }
    assign_credit(&mut track.artist, &mut track.artist_values, artists);
    assign_credit(
        &mut track.album_artist,
        &mut track.album_artist_values,
        album_artists,
    );
}

fn read_flac(reader: &mut dyn ReadSeek, track: &mut Track) -> Option<()> {
    let flac = FlacFile::read_from(&mut Budget::rewound(reader)?, tag_options()).ok()?;
    track.lossless = true;
    track.sample_rate = flac.properties().sample_rate();
    let seconds = (flac.properties().duration().as_millis() as u64 + 500) / 1000;
    if seconds < MAX_SECONDS {
        track.duration_secs = seconds as u32;
    }
    read_vorbis_comments(flac.vorbis_comments()?, track);
    Some(())
}

fn read_ogg(reader: &mut dyn ReadSeek, track: &mut Track) -> Option<()> {
    let start = read_bytes_at(reader, 0, 64)?;
    let mut reader = Budget::rewound(reader)?;
    let (comments, sample_rate, duration);
    let (opus, vorbis);
    if start.windows(8).any(|bytes| bytes == b"OpusHead") {
        opus = OpusFile::read_from(&mut reader, tag_options()).ok()?;
        comments = opus.vorbis_comments();
        // Opus always decodes at 48 kHz; the header only names the rate of the original.
        sample_rate = 48_000;
        duration = opus.properties().duration();
    } else {
        vorbis = VorbisFile::read_from(&mut reader, tag_options()).ok()?;
        comments = vorbis.vorbis_comments();
        sample_rate = vorbis.properties().sample_rate();
        duration = vorbis.properties().duration();
    }
    track.sample_rate = sample_rate;
    if duration.as_secs() < MAX_SECONDS {
        track.duration_secs = duration.as_secs() as u32;
    }
    read_vorbis_comments(comments, track);
    Some(())
}

fn read_wav(reader: &mut dyn ReadSeek, size: u64, track: &mut Track) -> Option<()> {
    let header = read_bytes_at(reader, 0, 12)?;
    if !header.starts_with(b"RIFF") || &header[8..] != b"WAVE" {
        return None;
    }
    let mut bytes_per_second = 0;
    let mut pos = 12;
    for _ in 0..64 {
        let info = read_bytes_at(reader, pos, 8)?;
        let length = le32(&info, 4)?;
        pos += 8;
        if u64::from(length) > size.checked_sub(pos)? {
            return None;
        }
        if info.starts_with(b"fmt ") && length >= 16 {
            let format = read_bytes(reader, 16)?;
            // PCM, IEEE float and the extensible format.
            track.lossless = matches!(format[0], 1 | 3 | 0xfe);
            track.sample_rate = le32(&format, 4)?;
            bytes_per_second = le32(&format, 8)?;
        } else if info.starts_with(b"data") && bytes_per_second > 0 {
            track.duration_secs = (f64::from(length) / f64::from(bytes_per_second) + 0.5) as u32;
            return Some(());
        }
        pos += u64::from(length) + u64::from(length & 1);
    }
    None
}

struct Mp4Box {
    kind: [u8; 4],
    /// Where the payload starts.
    inner: u64,
    end: u64,
}

/// One read budget per traversal, including nested boxes, to bound the work on junk files made of small boxes
/// (each seek may need a round trip over SFTP).
struct Boxes<'a> {
    reader: &'a mut dyn ReadSeek,
    size: u64,
    remaining: u32,
}

impl<'a> Boxes<'a> {
    fn new(reader: &'a mut dyn ReadSeek, size: u64) -> Self {
        Self {
            reader,
            size,
            remaining: 4096,
        }
    }

    /// The box at `pos` inside a parent that ends at `end`; leaves the reader at its payload.
    fn next(&mut self, pos: u64, end: u64) -> Option<Mp4Box> {
        if self.remaining == 0 || end > self.size || end.checked_sub(pos)? < 8 {
            return None;
        }
        self.remaining -= 1;
        let header = read_bytes_at(self.reader, pos, 8)?;
        let (header_size, size) = match be32(&header, 0)? {
            0 => (8, end - pos),
            1 => (16, be64(&read_bytes(self.reader, 8)?, 0)?),
            size => (8, u64::from(size)),
        };
        if size < header_size || size > end - pos {
            return None;
        }
        Some(Mp4Box {
            kind: header[4..8].try_into().ok()?,
            inner: pos + header_size,
            end: pos + size,
        })
    }

    fn payload(&mut self, item: &Mp4Box, skip: u64, max_length: u64) -> Option<Vec<u8>> {
        let start = item.inner + skip;
        let length = item.end.checked_sub(start)?;
        if length > max_length {
            return None;
        }
        read_bytes_at(self.reader, start, length)
    }
}

/// moov > udta > meta > ilst holds the iTunes-style items. `Some` ends the traversal of the current level.
fn read_mp4(
    boxes: &mut Boxes,
    mut pos: u64,
    end: u64,
    depth: u32,
    track: &mut Track,
) -> Option<()> {
    while let Some(item) = boxes.next(pos, end) {
        pos = item.end;
        if depth == 0 && &item.kind != b"moov" {
            continue;
        }
        let length = item.end - item.inner;
        match &item.kind {
            b"moov" | b"udta" | b"trak" | b"mdia" | b"minf" | b"stbl" if depth < 6 => {
                read_mp4(boxes, item.inner, item.end, depth + 1, track);
            }
            b"meta" if depth < 3 && length >= 4 => {
                read_mp4(boxes, item.inner + 4, item.end, depth + 1, track);
            }
            b"mvhd" if length >= 20 => {
                let data = read_bytes(boxes.reader, length.min(32)).unwrap_or_default();
                let times = match data.first() {
                    Some(0) => be32(&data, 12).zip(be32(&data, 16).map(u64::from)),
                    Some(1) => be32(&data, 20).zip(be64(&data, 24)),
                    _ => None,
                };
                if let Some((scale, duration)) = times.filter(|(scale, _)| *scale > 0)
                    && duration / u64::from(scale) < MAX_SECONDS
                {
                    track.duration_secs = (duration as f64 / f64::from(scale) + 0.5) as u32;
                }
            }
            b"stsd" if length >= 44 => {
                if let Some(entry) = read_bytes_at(boxes.reader, item.inner + 8, 36)
                    && matches!(&entry[4..8], b"alac" | b"mp4a")
                {
                    track.lossless = &entry[4..8] == b"alac";
                    track.sample_rate = be32(&entry, 32)? >> 16;
                }
            }
            b"ilst" => {
                let mut at = item.inner;
                while let Some(entry) = boxes.next(at, item.end) {
                    at = entry.end;
                    if &entry.kind == b"----" {
                        read_mp4_freeform(boxes, &entry, track);
                    } else {
                        read_mp4_item(boxes, &entry, track);
                    }
                }
                return Some(());
            }
            _ => {}
        }
    }
    None
}

fn read_mp4_item(boxes: &mut Boxes, item: &Mp4Box, track: &mut Track) -> Option<()> {
    let mut pos = item.inner;
    loop {
        let data = boxes.next(pos, item.end)?;
        pos = data.end;
        // Type and locale come before the value.
        if &data.kind != b"data" || !(8..=65536 + 8).contains(&(data.end - data.inner)) {
            continue;
        }
        let payload = boxes.payload(&data, 8, 65536)?;
        if &item.kind == b"trkn" {
            if track.number == 0 && payload.len() >= 4 {
                track.number = u32::from(u16::from_be_bytes([payload[2], payload[3]]));
            }
            return Some(());
        }
        let text = String::from_utf8_lossy(&payload);
        let text = clean(&text);
        match &item.kind {
            b"\xa9nam" => set_if_empty(&mut track.title, text),
            b"\xa9ART" => set_if_empty(&mut track.artist, text),
            b"aART" => set_if_empty(&mut track.album_artist, text),
            b"\xa9alb" => set_if_empty(&mut track.album, text),
            b"\xa9day" if track.year == 0 => track.year = parse_tag_year(text),
            _ => {}
        }
        return Some(());
    }
}

/// A freeform item has a mean, a name and one or more data boxes.
fn read_mp4_freeform(boxes: &mut Boxes, item: &Mp4Box, track: &mut Track) {
    let (mut mean, mut name, mut values) = (String::new(), String::new(), String::new());
    let mut pos = item.inner;
    while let Some(part) = boxes.next(pos, item.end) {
        pos = part.end;
        let skip = if &part.kind == b"data" { 8 } else { 4 };
        if !matches!(&part.kind, b"mean" | b"name" | b"data") {
            continue;
        }
        let Some(payload) = boxes.payload(&part, skip, 4096) else {
            continue;
        };
        let text = String::from_utf8_lossy(&payload);
        match &part.kind {
            b"mean" => mean = text.into_owned(),
            b"name" => name = text.into_owned(),
            _ => {
                values.push_str(&text);
                values.push(' ');
            }
        }
    }
    if mean.eq_ignore_ascii_case("com.apple.iTunes") {
        add_mbids(track, &name, &values);
    }
}

/// The value of the first `wanted` item in the metadata list.
fn mp4_item(reader: &mut dyn ReadSeek, wanted: [u8; 4], max_length: u64) -> Option<Vec<u8>> {
    fn find(
        boxes: &mut Boxes,
        mut pos: u64,
        end: u64,
        depth: u32,
        wanted: [u8; 4],
        max_length: u64,
    ) -> Option<Vec<u8>> {
        while let Some(item) = boxes.next(pos, end) {
            pos = item.end;
            let skip = match &item.kind {
                b"moov" => 0,
                _ if depth == 0 => continue,
                b"udta" => 0,
                b"meta" if item.end - item.inner >= 4 => 4,
                b"ilst" => {
                    let mut at = item.inner;
                    while let Some(entry) = boxes.next(at, item.end) {
                        at = entry.end;
                        if entry.kind == wanted {
                            let data = boxes.next(entry.inner, entry.end)?;
                            return (&data.kind == b"data")
                                .then(|| boxes.payload(&data, 8, max_length))?
                                .filter(|bytes| !bytes.is_empty());
                        }
                    }
                    return None;
                }
                _ => continue,
            };
            if depth < 3 {
                let found = find(
                    boxes,
                    item.inner + skip,
                    item.end,
                    depth + 1,
                    wanted,
                    max_length,
                );
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    }
    let end = stream_size(reader)?;
    find(&mut Boxes::new(reader, end), 0, end, 0, wanted, max_length)
}

/// The duration of a fragmented MP4 from a complete chain of direct segment indexes, not a single fragment's.
/// Only for local files: over SFTP every segment would cost a seek.
fn indexed_mp4_duration_ms(reader: &mut dyn ReadSeek, end: u64) -> Option<u64> {
    let mut boxes = Boxes::new(reader, end);
    // Track id and timescale, the same in every segment.
    let mut timeline: Option<(u32, u32)> = None;
    let mut ticks: u64 = 0;
    let mut initialized = false;
    let mut pos = 0;
    while pos < end {
        let mut item = boxes.next(pos, end)?;
        pos = item.end;
        if !initialized && &item.kind == b"moov" && item.end > item.inner {
            initialized = true;
            continue;
        }
        if &item.kind == b"styp" {
            item = boxes.next(pos, end)?;
            pos = item.end;
            if &item.kind != b"sidx" {
                return None;
            }
        }
        if &item.kind != b"sidx" {
            if timeline.is_some() || matches!(&item.kind, b"moof" | b"mdat") {
                return None;
            }
            continue;
        }
        if !initialized {
            return None;
        }
        let index = boxes.payload(&item, 0, 44)?;
        let (start, offset, reference) = match (be32(&index, 0)?, index.len()) {
            (0, 36) => (
                u64::from(be32(&index, 12)?),
                u64::from(be32(&index, 16)?),
                20,
            ),
            (0x0100_0000, 44) => (be64(&index, 12)?, be64(&index, 20)?, 28),
            _ => return None,
        };
        let segment = (be32(&index, 4)?, be32(&index, 8)?);
        let size = be32(&index, reference + 4)?;
        let duration = be32(&index, reference + 8)?;
        if segment.0 == 0
            || segment.1 == 0
            || timeline.is_some_and(|known| known != segment)
            || start != ticks
            || offset != 0
            || be32(&index, reference)? != 1
            || duration == 0
            || size & 0x8000_0000 != 0
            || u64::from(size) > end - pos
        {
            return None;
        }
        let segment_end = pos + u64::from(size);
        let fragment = boxes.next(pos, segment_end)?;
        let media = boxes.next(fragment.end, segment_end)?;
        if &fragment.kind != b"moof"
            || fragment.end == fragment.inner
            || &media.kind != b"mdat"
            || media.end == media.inner
            || media.end != segment_end
        {
            return None;
        }
        pos = segment_end;
        timeline = Some(segment);
        ticks += u64::from(duration);
    }
    let timescale = u64::from(timeline?.1);
    if ticks / timescale >= MAX_SECONDS {
        return None;
    }
    Some(((ticks * 1000 + timescale / 2) / timescale).max(1))
}
