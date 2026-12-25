//! Tags, embedded lyrics and embedded pictures of audio files, read through any seekable reader.
//!
//! The reader may be a remote file, so everything is found by seeking and all sizes from the file are bounded.
//! The parsers are written by hand because a damaged file has to keep everything that was read before the damage.

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};

use data_encoding::BASE64_NOPAD;
use flate2::read::ZlibDecoder;

use crate::grouping::music_brainz_ids;
use crate::model::Track;
use crate::scan_local::decode_path;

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
/// Of one chunk of a WAV or AIFF file, apart from its ID3 tag.
const MAX_CHUNK_BYTES: u64 = 64 * 1024;
/// The longest Ogg page is a little shorter.
const OGG_TAIL_BYTES: u64 = 64 * 1024;
const MAX_SECONDS: u64 = 1_000_000;

pub fn is_music_file_name(name: &str) -> bool {
    matches!(
        suffix(name).as_str(),
        "mp3" | "flac" | "m4a" | "aac" | "ogg" | "opus" | "wav" | "alac" | "aif" | "aiff" | "aifc"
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
        "wav" | "aif" | "aiff" | "aifc" => read_iff(reader, &mut track),
        "ogg" | "opus" => read_ogg(reader, size, &mut track),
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
    let file_path = decode_path(path);
    let shown = file_path.to_string_lossy();
    let Ok(file) = File::open(&file_path) else {
        return Track {
            path: path.to_owned(),
            title: file_stem(&shown).to_owned(),
            ..Track::default()
        };
    };
    let mut reader = BufReader::new(file);
    let mut track = Track {
        path: path.to_owned(),
        ..read_track(&mut reader, &shown)
    };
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

/// Lyrics from ID3v2 USLT (also inside WAV and AIFF), a Vorbis comment of a FLAC file or the MP4 lyrics item.
pub fn embedded_lyrics(reader: &mut dyn ReadSeek, path: &str) -> Option<String> {
    let filled = |text: &str| (!text.trim().is_empty()).then(|| text.to_owned());
    match suffix(path).as_str() {
        "mp3" | "wav" | "aif" | "aiff" | "aifc" => {
            let start = id3_start(reader);
            id3_frames(
                reader,
                start,
                |id| id == b"USLT",
                MAX_LYRICS_BYTES,
                |_, body, _| {
                    // The encoding, a language and a description come before the text.
                    let text = id3_text(*body.first()?, body.get(4..)?);
                    let text = text.split_once('\0').map_or(&*text, |(_, text)| text);
                    filled(text.trim_end_matches('\0'))
                },
            )
        }
        "flac" => flac_blocks(
            reader,
            |kind| kind == FLAC_COMMENTS,
            |_, block| {
                vorbis_comments(block)
                    .iter()
                    .filter(|(key, _)| {
                        matches!(&**key, "LYRICS" | "UNSYNCEDLYRICS" | "UNSYNCED LYRICS")
                    })
                    .find_map(|(_, value)| filled(value))
            },
        ),
        "m4a" | "alac" => {
            let bytes = mp4_item(reader, *b"\xa9lyr", MAX_LYRICS_BYTES)?;
            Some(utf8_text(&bytes))
        }
        _ => None,
    }
}

/// The encoded bytes of the first usable embedded cover picture.
pub fn embedded_picture(reader: &mut dyn ReadSeek, path: &str) -> Option<Vec<u8>> {
    match suffix(path).as_str() {
        "mp3" | "aac" | "wav" | "aif" | "aiff" | "aifc" => {
            let start = id3_start(reader);
            id3_frames(
                reader,
                start,
                |id| id == b"APIC",
                MAX_PICTURE_BYTES,
                |_, body, version| id3_picture(body, version).map(<[u8]>::to_vec),
            )
        }
        "flac" => flac_blocks(
            reader,
            |kind| kind == FLAC_PICTURE,
            |_, block| flac_picture(block).map(<[u8]>::to_vec),
        ),
        "ogg" | "opus" => ogg_picture(reader),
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
pub(crate) fn file_name(path: &str) -> &str {
    let is_separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    path.rsplit(is_separator).next().unwrap_or(path)
}

pub(crate) fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

pub(crate) fn suffix(path: &str) -> String {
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

/// `length` bytes from the current position, or less at the end. The buffer grows with the data that really exists.
fn read_up_to(reader: &mut dyn ReadSeek, length: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    Read::take(reader, length).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn read_bytes(reader: &mut dyn ReadSeek, length: u64) -> Option<Vec<u8>> {
    read_up_to(reader, length).filter(|bytes| bytes.len() as u64 == length)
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

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    be64(bytes, at).map(u64::swap_bytes)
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

/// The text up to the first NUL, trimmed.
fn clean(text: &str) -> &str {
    text.split('\0').next().unwrap_or_default().trim()
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

/// Text that should be UTF-8. Without a single valid multi-byte character it is Latin-1 in truth.
fn utf8_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let is_utf8 = |c| c > '\x7f' && c != char::REPLACEMENT_CHARACTER;
    if text.contains(char::REPLACEMENT_CHARACTER) && !text.contains(is_utf8) {
        return latin1(bytes);
    }
    text.into_owned()
}

/// Every string of a text may start with its own byte order mark.
fn utf16_text(bytes: &[u8], mut big_endian: bool) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for &pair in bytes.as_chunks::<2>().0 {
        let unit = if big_endian {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        };
        match unit {
            0xfeff => {}
            0xfffe => big_endian = !big_endian,
            _ => units.push(unit),
        }
    }
    String::from_utf16_lossy(&units)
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
                track.release_mbid = music_brainz_ids(text)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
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

/// Takes out the zero bytes that unsynchronisation put after each 0xff.
fn synchronised(bytes: &[u8]) -> Vec<u8> {
    let mut last = 0;
    let mut kept = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        if last != 0xff || byte != 0 {
            kept.push(byte);
        }
        last = byte;
    }
    kept
}

/// The ID3v2.3 name of an ID3v2.2 frame.
fn long_frame_id(id: &[u8]) -> [u8; 4] {
    *match id {
        b"TT2" => b"TIT2",
        b"TAL" => b"TALB",
        b"TP1" => b"TPE1",
        b"TP2" => b"TPE2",
        b"TYE" => b"TYER",
        b"TRK" => b"TRCK",
        b"TXX" => b"TXXX",
        b"ULT" => b"USLT",
        b"PIC" => b"APIC",
        _ => b"\0\0\0\0",
    }
}

/// Where the ID3v2 tag begins: in a chunk of a WAV or AIFF file, else at the start.
fn id3_start(reader: &mut dyn ReadSeek) -> u64 {
    let chunks = iff_chunks(reader).unwrap_or_default();
    let tag = chunks.iter().find(|chunk| chunk.is_id3());
    tag.map_or(0, |chunk| chunk.start)
}

/// Calls `visit` with the wanted frames of the ID3v2 tag at `start` and the major version until it returns a value;
/// other frames are skipped by seeking. Encrypted frames are left out: the tag does not say how to decrypt them.
fn id3_frames<T>(
    reader: &mut dyn ReadSeek,
    start: u64,
    wanted: impl Fn(&[u8; 4]) -> bool,
    max_length: u64,
    mut visit: impl FnMut(&[u8; 4], &[u8], u8) -> Option<T>,
) -> Option<T> {
    let header = read_bytes_at(reader, start, 10)?;
    let (version, flags) = (header[3], header[5]);
    if !header.starts_with(b"ID3") || !(2..=4).contains(&version) {
        return None;
    }
    let length = u64::from(sync_safe(&header, 6)?);
    let unsynchronised = flags & 0x80 != 0;
    let mut restored;
    let (reader, mut pos, end): (&mut dyn ReadSeek, u64, u64) = if unsynchronised && version < 4 {
        // The frame sizes count the original bytes, so nothing can be skipped in the file itself.
        let tag = read_up_to(reader, length.min(MAX_TAG_BYTES + MAX_PICTURE_BYTES))?;
        restored = Cursor::new(synchronised(&tag));
        let end = restored.get_ref().len() as u64;
        (&mut restored, 0, end)
    } else {
        (reader, start + 10, start + 10 + length)
    };
    let length_at = |bytes: &[u8], at| match version {
        4 => sync_safe(bytes, at),
        _ => be32(bytes, at),
    };
    if flags & 0x40 != 0 {
        let length = u64::from(length_at(&read_bytes_at(reader, pos, 4)?, 0)?);
        pos += match version {
            4 if length >= 4 => length,
            3 => length + 4, // does not count its own four bytes
            _ => return None,
        };
    }
    let head_length = if version == 2 { 6 } else { 10 };
    while pos + head_length <= end {
        let head = read_bytes_at(reader, pos, head_length)?;
        let (id, length, format) = if version == 2 {
            let length = u32::from_be_bytes([0, head[3], head[4], head[5]]);
            (long_frame_id(&head[..3]), length, 0)
        } else {
            let id = [head[0], head[1], head[2], head[3]];
            (id, length_at(&head, 4)?, head[9])
        };
        let length = u64::from(length);
        pos += head_length;
        if head[0] == 0 || length == 0 || length > end - pos {
            return None;
        }
        if length <= max_length && wanted(&id) {
            let body = read_bytes(reader, length)?;
            let body = plain_frame(body, version, format, unsynchronised, max_length);
            let found = body.and_then(|body| visit(&id, &body, version));
            if found.is_some() {
                return found;
            }
        }
        pos += length;
    }
    None
}

/// Undoes what the format flags of a frame say was done to it.
fn plain_frame(
    mut body: Vec<u8>,
    version: u8,
    format: u8,
    unsynchronised: bool,
    max_length: u64,
) -> Option<Vec<u8>> {
    let has = |flag| format & flag != 0;
    let (grouped, compressed, encrypted, sized) = match version {
        4 => (has(0x40), has(0x08), has(0x04), has(0x01)),
        _ => (has(0x20), has(0x80), has(0x40), has(0x80)),
    };
    if encrypted {
        return None;
    }
    if version == 4 && (unsynchronised || has(0x02)) {
        body = synchronised(&body);
    }
    let extra = usize::from(grouped) + if sized { 4 } else { 0 };
    let body = body.split_off(extra.min(body.len()));
    if !compressed {
        return Some(body);
    }
    let mut plain = Vec::new();
    // What a damaged stream gave before the damage counts.
    let _ = ZlibDecoder::new(&body[..])
        .take(max_length)
        .read_to_end(&mut plain);
    Some(plain)
}

/// All strings of a frame, separated by NUL.
fn id3_text(encoding: u8, bytes: &[u8]) -> String {
    match encoding {
        0 => latin1(bytes),
        1 | 2 => utf16_text(bytes, encoding == 2),
        _ => utf8_text(bytes),
    }
}

/// The image data of an APIC or PIC frame, `None` when it is only a link.
fn id3_picture(body: &[u8], version: u8) -> Option<&[u8]> {
    let (encoding, rest) = body.split_first()?;
    let zero = |bytes: &[u8]| bytes.iter().position(|&byte| byte == 0);
    let (format, rest) = if version == 2 {
        rest.split_at_checked(3)?
    } else {
        let end = zero(rest)?;
        (&rest[..end], &rest[end + 1..])
    };
    let rest = rest.get(1..)?;
    let data = if matches!(encoding, 1 | 2) {
        let end = rest
            .as_chunks::<2>()
            .0
            .iter()
            .position(|unit| *unit == [0, 0])?;
        &rest[2 * end + 2..]
    } else {
        &rest[zero(rest)? + 1..]
    };
    (format != b"-->" && !data.is_empty()).then_some(data)
}

fn read_id3_frame(track: &mut Track, id: &[u8; 4], body: &[u8], version: u8) {
    let Some((&encoding, text)) = body.split_first() else {
        return;
    };
    let text = id3_text(encoding, text);
    if id == b"TXXX" {
        if let Some((description, value)) = text.split_once('\0') {
            add_mbids(track, description, value);
        }
        return;
    }
    // Only ID3v2.4 defines several values in one text frame.
    let values = if version == 4 {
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
        b"TDRC" | b"TYER" if track.year == 0 => track.year = parse_tag_year(clean(&text)),
        b"TRCK" if track.number == 0 => track.number = parse_track_number(clean(&text)),
        _ => {}
    }
}

/// The length of a leading ID3v2 tag.
fn id3_length(reader: &mut dyn ReadSeek) -> u64 {
    read_bytes_at(reader, 0, 10)
        .filter(|header| header.starts_with(b"ID3"))
        .and_then(|header| sync_safe(&header, 6))
        .map_or(0, |length| 10 + u64::from(length))
}

fn read_id3_tags(reader: &mut dyn ReadSeek, start: u64, track: &mut Track) {
    let _: Option<()> = id3_frames(
        reader,
        start,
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
}

fn read_mp3(
    reader: &mut dyn ReadSeek,
    size: u64,
    has_mpeg_header: bool,
    track: &mut Track,
) -> Option<()> {
    read_id3_tags(reader, 0, track);
    if has_mpeg_header {
        let tag_end = id3_length(reader);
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

/// The fields with their names in upper case, up to the first one that is cut off.
fn vorbis_comments(block: &[u8]) -> Vec<(String, String)> {
    fn field<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
        let length = usize::try_from(le32(rest, 0)?).ok()?;
        let (field, after) = rest[4..].split_at_checked(length)?;
        *rest = after;
        Some(field)
    }
    let mut rest = block;
    let mut comments = Vec::new();
    let Some(count) = field(&mut rest).and_then(|_vendor| le32(rest, 0)) else {
        return comments;
    };
    rest = &rest[4..];
    for _ in 0..count {
        let Some(comment) = field(&mut rest) else {
            break;
        };
        if let Some(at) = comment.iter().position(|&byte| byte == b'=') {
            let key = utf8_text(&comment[..at]).to_ascii_uppercase();
            comments.push((key, utf8_text(&comment[at + 1..])));
        }
    }
    comments
}

fn read_vorbis_comments(block: &[u8], track: &mut Track) {
    let comments = vorbis_comments(block);
    let mut artists = Vec::new();
    let mut album_artists = Vec::new();
    let mut album_artist_key = None;
    for (key, value) in &comments {
        let value = clean(value);
        match key.as_str() {
            "TITLE" => set_if_empty(&mut track.title, value),
            "ALBUM" => set_if_empty(&mut track.album, value),
            "ARTIST" => artists.push(value),
            "ALBUMARTIST" | "ALBUM ARTIST" | "ALBUM_ARTIST" => {
                // One spelling of the key only.
                if *album_artist_key.get_or_insert(key) == key {
                    album_artists.push(value);
                }
            }
            "DATE" if track.year == 0 => track.year = parse_tag_year(value),
            "TRACKNUMBER" if track.number == 0 => track.number = parse_track_number(value),
            _ => add_mbids(track, key, value),
        }
    }
    assign_credit(&mut track.artist, &mut track.artist_values, artists);
    assign_credit(
        &mut track.album_artist,
        &mut track.album_artist_values,
        album_artists,
    );
}

const FLAC_STREAM_INFO: u8 = 0;
const FLAC_COMMENTS: u8 = 4;
const FLAC_PICTURE: u8 = 6;

/// Calls `visit` with the wanted metadata blocks until it returns a value; other blocks are skipped by seeking.
fn flac_blocks<T>(
    reader: &mut dyn ReadSeek,
    wanted: impl Fn(u8) -> bool,
    mut visit: impl FnMut(u8, &[u8]) -> Option<T>,
) -> Option<T> {
    let mut pos = id3_length(reader);
    if read_bytes_at(reader, pos, 4)? != b"fLaC" {
        return None;
    }
    pos += 4;
    for _ in 0..4096 {
        let header = read_bytes_at(reader, pos, 4)?;
        let (kind, last) = (header[0] & 0x7f, header[0] & 0x80 != 0);
        let length = u64::from(be32(&header, 0)? & 0xff_ffff);
        if wanted(kind) {
            // A block that is cut off is visited too.
            let block = read_up_to(reader, length.min(MAX_PICTURE_BYTES + 64 * 1024))?;
            let found = visit(kind, &block);
            if found.is_some() {
                return found;
            }
        }
        if last {
            break;
        }
        pos += 4 + length;
    }
    None
}

fn flac_picture(block: &[u8]) -> Option<&[u8]> {
    let sized = |at: usize| {
        let end = (at + 4).checked_add(usize::try_from(be32(block, at)?).ok()?)?;
        Some((block.get(at + 4..end)?, end))
    };
    let (format, end) = sized(4)?;
    let (_description, end) = sized(end)?;
    let (data, _) = sized(end + 16)?; // after the dimensions
    let usable = format != b"-->" && !data.is_empty() && data.len() as u64 <= MAX_PICTURE_BYTES;
    usable.then_some(data)
}

fn read_flac(reader: &mut dyn ReadSeek, track: &mut Track) -> Option<()> {
    flac_blocks(
        reader,
        |kind| matches!(kind, FLAC_STREAM_INFO | FLAC_COMMENTS),
        |kind, block| {
            if kind == FLAC_COMMENTS {
                read_vorbis_comments(block, track);
            } else {
                read_stream_info(block, track);
            }
            None
        },
    )
}

fn read_stream_info(block: &[u8], track: &mut Track) {
    let Some(packed) = be64(block, 10) else {
        return;
    };
    // 20 bits sample rate, 8 bits format, 36 bits sample count.
    let rate = packed >> 44;
    track.lossless = true;
    track.sample_rate = rate as u32;
    let samples = (packed & 0xf_ffff_ffff) + rate / 2;
    let seconds = samples.checked_div(rate).unwrap_or(0);
    if seconds < MAX_SECONDS {
        track.duration_secs = seconds as u32;
    }
}

/// Before the "fLaC" mark of the first packet of an Ogg FLAC stream: this, the version and the number of headers.
const OGG_FLAC: &[u8] = b"\x7fFLAC";
/// Where the stream info begins in that packet.
const OGG_FLAC_INFO: usize = 17;

/// The first packets of the first Opus, Vorbis or FLAC stream until they are `enough`, and its serial number. When the
/// file is damaged or `max_bytes` is reached, the last packet has what came before.
fn ogg_headers(
    reader: &mut dyn ReadSeek,
    max_bytes: u64,
    enough: impl Fn(&[Vec<u8>]) -> bool,
) -> Option<(u32, Vec<Vec<u8>>)> {
    let mut packets = Vec::new();
    let mut packet = Vec::new();
    let mut stream = None;
    let mut pos = 0;
    while pos < max_bytes
        && let Some(header) = read_bytes_at(reader, pos, 27)
        && header.starts_with(b"OggS")
        && let Some(lacing) = read_bytes(reader, u64::from(header[26]))
    {
        let length = lacing.iter().map(|&n| u64::from(n)).sum();
        let body = read_up_to(reader, length)?;
        pos += 27 + lacing.len() as u64 + length;
        let serial = le32(&header, 14)?;
        let known = [b"OpusHead", &b"\x01vorbis"[..], OGG_FLAC];
        if stream.is_none() && known.iter().any(|mark| body.starts_with(mark)) {
            stream = Some(serial);
        }
        if stream != Some(serial) {
            continue;
        }
        let mut rest = &body[..];
        for n in lacing {
            let (part, after) = rest.split_at(rest.len().min(n.into()));
            packet.extend_from_slice(part);
            rest = after;
            if n < 255 {
                packets.push(std::mem::take(&mut packet));
                if enough(&packets) {
                    return Some((serial, packets));
                }
            }
        }
    }
    packets.push(packet);
    Some((stream?, packets))
}

/// The comments in the second packet of a stream; what comes before them depends on the codec.
fn ogg_comments<'a>(head: &[u8], packet: &'a [u8]) -> &'a [u8] {
    let comments = if head.starts_with(b"OpusHead") {
        packet.strip_prefix(b"OpusTags")
    } else if head.starts_with(OGG_FLAC) {
        let is_comments = packet
            .first()
            .is_some_and(|kind| kind & 0x7f == FLAC_COMMENTS);
        packet.get(4..).filter(|_| is_comments)
    } else {
        packet.strip_prefix(b"\x03vorbis")
    };
    comments.unwrap_or_default()
}

/// From a picture block of Ogg FLAC, a METADATA_BLOCK_PICTURE comment or the older COVERART comment.
fn ogg_picture(reader: &mut dyn ReadSeek) -> Option<Vec<u8>> {
    let is_flac = |head: &[u8]| head.starts_with(OGG_FLAC);
    // The comments hold the picture in Base64.
    let max_bytes = MAX_TAG_BYTES + MAX_PICTURE_BYTES / 3 * 4;
    let (_, packets) = ogg_headers(reader, max_bytes, |packets| match packets {
        [head, .., last] if is_flac(head) => {
            let is_last_block = last.first().is_none_or(|kind| kind & 0x80 != 0);
            is_last_block || packets.len() >= 4096
        }
        _ => packets.len() == 2,
    })?;
    let (head, rest) = packets.split_first()?;
    let mut blocks = rest.iter().filter(|block| {
        is_flac(head)
            && block
                .first()
                .is_some_and(|kind| kind & 0x7f == FLAC_PICTURE)
    });
    if let Some(data) = blocks.find_map(|block| flac_picture(block.get(4..)?)) {
        return Some(data.to_vec());
    }
    let comments = vorbis_comments(ogg_comments(head, rest.first()?));
    let decoded = |wanted: &'static str| {
        let values = comments.iter().filter(move |(key, _)| key == wanted);
        values.filter_map(|(_, value)| {
            let digits = value.trim().trim_end_matches('=');
            BASE64_NOPAD.decode(digits.as_bytes()).ok()
        })
    };
    decoded("METADATA_BLOCK_PICTURE")
        .find_map(|block| flac_picture(&block).map(<[u8]>::to_vec))
        .or_else(|| {
            decoded("COVERART")
                .find(|data| !data.is_empty() && data.len() as u64 <= MAX_PICTURE_BYTES)
        })
}

fn read_ogg(reader: &mut dyn ReadSeek, size: u64, track: &mut Track) -> Option<()> {
    let (serial, packets) = ogg_headers(reader, MAX_TAG_BYTES, |packets| packets.len() == 2)?;
    let head = packets.first()?;
    let mut pre_skip = 0;
    if head.starts_with(b"OpusHead") {
        // Opus always decodes at 48 kHz; the header only names the rate of the original.
        track.sample_rate = 48_000;
        pre_skip = head
            .get(10..12)
            .map_or(0, |skip| u64::from(u16::from_le_bytes([skip[0], skip[1]])));
    } else if head.starts_with(OGG_FLAC) {
        read_stream_info(head.get(OGG_FLAC_INFO..)?, track);
    } else {
        track.sample_rate = le32(head, 12).unwrap_or(0);
    }
    if let Some(packet) = packets.get(1) {
        read_vorbis_comments(ogg_comments(head, packet), track);
    }

    // The last page of the stream tells the number of samples.
    let tail_length = size.min(OGG_TAIL_BYTES);
    let tail = read_bytes_at(reader, size - tail_length, tail_length)?;
    let samples = (0..tail.len()).rev().find_map(|at| {
        let page = tail[at..].strip_prefix(b"OggS\0")?;
        let samples = le64(page, 1).filter(|samples| *samples != u64::MAX)?;
        (le32(page, 9)? == serial).then_some(samples)
    })?;
    let samples = samples.saturating_sub(pre_skip);
    let seconds = samples.checked_div(u64::from(track.sample_rate))?;
    if seconds < MAX_SECONDS {
        track.duration_secs = seconds as u32;
    }
    Some(())
}

struct IffChunk {
    id: [u8; 4],
    /// Where the payload starts.
    start: u64,
    length: u64,
}

impl IffChunk {
    fn is_id3(&self) -> bool {
        self.id.eq_ignore_ascii_case(b"id3 ")
    }
}

/// The chunks of a WAV or AIFF file; `None` for other files. One that is cut off ends with the file.
fn iff_chunks(reader: &mut dyn ReadSeek) -> Option<Vec<IffChunk>> {
    let size = stream_size(reader)?;
    let header = read_bytes_at(reader, 0, 12)?;
    let length_at = match (&header[..4], &header[8..]) {
        (b"RIFF", b"WAVE") => le32,
        (b"FORM", b"AIFF" | b"AIFC") => be32,
        _ => return None,
    };
    let mut chunks = Vec::new();
    let mut pos = 12;
    while chunks.len() < 64
        && let Some(head) = read_bytes_at(reader, pos, 8)
    {
        let start = pos + 8;
        let length = u64::from(length_at(&head, 4)?);
        chunks.push(IffChunk {
            id: [head[0], head[1], head[2], head[3]],
            start,
            length: length.min(size.saturating_sub(start)),
        });
        pos = start + length + (length & 1);
    }
    Some(chunks)
}

/// The ID3 tag counts before the text chunks of the format itself.
fn read_iff(reader: &mut dyn ReadSeek, track: &mut Track) -> Option<()> {
    let chunks = iff_chunks(reader)?;
    if let Some(tag) = chunks.iter().find(|chunk| chunk.is_id3()) {
        read_id3_tags(reader, tag.start, track);
    }
    let mut bytes_per_second = 0;
    for chunk in &chunks {
        if &chunk.id == b"data" && bytes_per_second > 0 && track.duration_secs == 0 {
            track.duration_secs = (chunk.length as f64 / f64::from(bytes_per_second) + 0.5) as u32;
        }
        if !matches!(
            &chunk.id,
            b"fmt " | b"LIST" | b"COMM" | b"NAME" | b"AUTH" | b"(c) "
        ) {
            continue;
        }
        let body = read_bytes_at(reader, chunk.start, chunk.length.min(MAX_CHUNK_BYTES))?;
        match &chunk.id {
            b"fmt " if body.len() >= 16 => {
                // PCM, IEEE float and the extensible format.
                track.lossless = matches!(body[0], 1 | 3 | 0xfe);
                track.sample_rate = le32(&body, 4)?;
                bytes_per_second = le32(&body, 8)?;
            }
            b"LIST" => read_riff_info(&body, track),
            b"COMM" => {
                read_aiff_properties(&body, track);
            }
            b"NAME" => set_if_empty(&mut track.title, clean(&utf8_text(&body))),
            b"AUTH" => set_if_empty(&mut track.artist, clean(&utf8_text(&body))),
            // "1988 Apple Computer, Inc."
            b"(c) " if track.year == 0 => track.year = parse_tag_year(&utf8_text(&body)),
            _ => {}
        }
    }
    Some(())
}

fn read_riff_info(list: &[u8], track: &mut Track) {
    let mut rest = list.strip_prefix(b"INFO").unwrap_or_default();
    while let Some(length) = le32(rest, 4) {
        let end = rest.len().min(8 + length as usize);
        let text = utf8_text(&rest[8..end]);
        let text = clean(&text);
        match &rest[..4] {
            b"INAM" => set_if_empty(&mut track.title, text),
            b"IART" => set_if_empty(&mut track.artist, text),
            b"IPRD" => set_if_empty(&mut track.album, text),
            b"ICRD" if track.year == 0 => track.year = parse_tag_year(text),
            b"IPRT" | b"ITRK" if track.number == 0 => track.number = parse_track_number(text),
            _ => {}
        }
        rest = rest.get(end + (length & 1) as usize..).unwrap_or_default();
    }
}

fn read_aiff_properties(common: &[u8], track: &mut Track) -> Option<()> {
    let frames = be32(common, 2)?;
    // An 80-bit float: 15 bits exponent and 64 bits mantissa after the sample size.
    let exponent = (be32(common, 6)? & 0x7fff) as i32;
    let rate = (be64(common, 10)? as f64 * 2f64.powi(exponent - 16383 - 63)).round();
    track.sample_rate = rate as u32;
    // Only AIFC names a compression.
    track.lossless = common.get(18..22).is_none_or(|kind| {
        matches!(
            &kind.to_ascii_lowercase()[..],
            b"none" | b"sowt" | b"twos" | b"raw " | b"in24" | b"in32" | b"23ni" | b"fl32" | b"fl64"
        )
    });
    let seconds = f64::from(frames) / rate + 0.5;
    if seconds < MAX_SECONDS as f64 {
        track.duration_secs = seconds as u32;
    }
    Some(())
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
    let mut credits = Vec::new();
    while let Some(data) = boxes.next(pos, item.end) {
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
        let text = utf8_text(&payload);
        let text = clean(&text);
        match &item.kind {
            // Several artists are several values of one item.
            b"\xa9ART" | b"aART" => {
                credits.push(text.to_owned());
                continue;
            }
            b"\xa9nam" => set_if_empty(&mut track.title, text),
            b"\xa9alb" => set_if_empty(&mut track.album, text),
            b"\xa9day" if track.year == 0 => track.year = parse_tag_year(text),
            _ => {}
        }
        return Some(());
    }
    let (credit, values) = if &item.kind == b"aART" {
        (&mut track.album_artist, &mut track.album_artist_values)
    } else {
        (&mut track.artist, &mut track.artist_values)
    };
    assign_credit(credit, values, credits.iter().map(String::as_str));
    Some(())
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
        let text = utf8_text(&payload);
        match &part.kind {
            b"mean" => mean = text,
            b"name" => name = text,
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
