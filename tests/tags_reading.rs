//! Tag readers against fixtures built here; no audio is committed.

use std::fs;
use std::io::{Cursor, Read, Result, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;

use shellbeat::model::Track;
use shellbeat::tags::{
    cached_track_is_current, embedded_lyrics, embedded_picture, has_mp4_initialization,
    is_music_file_name, parse_tag_year, read_local_track, read_track,
};

const ID_A: &str = "11111111-2222-3333-4444-555555555555";
const ID_B: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const ID_C: &str = "01234567-89ab-cdef-0123-456789abcdef";
const RELEASE: &str = "99999999-8888-7777-6666-555555555555";

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn be32(n: usize) -> [u8; 4] {
    (n as u32).to_be_bytes()
}

fn le32(n: usize) -> [u8; 4] {
    (n as u32).to_le_bytes()
}

fn sync_safe(n: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| ((n >> shift) & 0x7f) as u8)
}

fn frame_v3(id: &str, encoding: u8, text: &[u8]) -> Vec<u8> {
    cat(&[
        id.as_bytes(),
        &be32(text.len() + 1),
        &[0, 0, encoding],
        text,
    ])
}

fn frame_v4(id: &str, encoding: u8, text: &[u8]) -> Vec<u8> {
    cat(&[
        id.as_bytes(),
        &sync_safe(text.len() + 1),
        &[0, 0, encoding],
        text,
    ])
}

fn id3(version: u8, frames: &[Vec<u8>]) -> Vec<u8> {
    let all = frames.concat();
    // The tail stands in for the audio.
    cat(&[
        b"ID3",
        &[version, 0, 0],
        &sync_safe(all.len()),
        &all,
        &[0x55; 64],
    ])
}

fn id3v1(title: &str, artist: &str, album: &str, number: u8) -> Vec<u8> {
    let mut tag = b"TAG".to_vec();
    for (field, end) in [(title, 33), (artist, 63), (album, 93)] {
        tag.extend(field.bytes());
        tag.resize(end, 0);
    }
    tag.resize(126, 0);
    tag.extend([number, 0]);
    tag
}

fn utf16(text: &str) -> Vec<u8> {
    let units = std::iter::once(0xfeff).chain(text.encode_utf16());
    units.flat_map(u16::to_le_bytes).collect()
}

fn vorbis(comments: &[&str]) -> Vec<u8> {
    let mut block = cat(&[&le32(4), b"test", &le32(comments.len())]);
    for comment in comments {
        block.extend(le32(comment.len()));
        block.extend(comment.bytes());
    }
    block
}

fn flac_block(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut block = be32(body.len()).to_vec();
    block[0] = kind;
    block.extend(body);
    block
}

fn stream_info(sample_rate: u64, samples: u64) -> Vec<u8> {
    let packed = (sample_rate << 44) | (1 << 41) | (15 << 36) | samples;
    cat(&[&[0; 10], &packed.to_be_bytes(), &[0; 16]])
}

fn flac(comments: &[u8]) -> Vec<u8> {
    cat(&[
        b"fLaC",
        &flac_block(0, &[0; 34]),
        &flac_block(0x84, comments),
        &[0x11; 32],
    ])
}

fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    cat(&[&be32(8 + payload.len()), kind, payload])
}

fn mp4_data(value: &[u8]) -> Vec<u8> {
    mp4_box(b"data", &cat(&[&be32(1), &be32(0), value]))
}

fn mp4_text(kind: &[u8; 4], text: &str) -> Vec<u8> {
    mp4_box(kind, &mp4_data(text.as_bytes()))
}

fn mp4_free(mean: &str, name: &str, values: &[&str]) -> Vec<u8> {
    let mut boxes = mp4_box(b"mean", &cat(&[&be32(0), mean.as_bytes()]));
    boxes.extend(mp4_box(b"name", &cat(&[&be32(0), name.as_bytes()])));
    for value in values {
        boxes.extend(mp4_data(value.as_bytes()));
    }
    mp4_box(b"----", &boxes)
}

fn mp4(items: &[u8], moov_first: bool) -> Vec<u8> {
    let list = mp4_box(b"ilst", items);
    let meta = cat(&[&be32(0), &mp4_box(b"hdlr", &[0; 24]), &list]);
    let meta = mp4_box(b"meta", &meta);
    let header = mp4_box(b"mvhd", &[0; 100]);
    let moov = mp4_box(b"moov", &cat(&[&header, &mp4_box(b"udta", &meta)]));
    let ftyp = mp4_box(b"ftyp", b"M4A \0\0\0\0M4A isom");
    let mdat = mp4_box(b"mdat", &[0x33; 4096]);
    if moov_first {
        cat(&[&ftyp, &moov, &mdat])
    } else {
        cat(&[&ftyp, &mdat, &moov])
    }
}

fn ogg_page(packet: &[u8], flags: u8, sequence: usize, granule: u64) -> Vec<u8> {
    let mut table = vec![255; packet.len() / 255];
    table.push((packet.len() % 255) as u8);
    cat(&[
        b"OggS",
        &[0, flags],
        &granule.to_le_bytes(),
        &le32(1),
        &le32(sequence),
        &le32(0),
        &[table.len() as u8],
        &table,
        packet,
    ])
}

fn opus(comments: &[u8]) -> Vec<u8> {
    let head = cat(&[b"OpusHead\x01\x02\0\0", &le32(44_100), &[0; 3]]);
    cat(&[
        &ogg_page(&head, 2, 0, 0),
        &ogg_page(&cat(&[b"OpusTags", comments]), 0, 1, 0),
        &ogg_page(&[0x22; 20], 4, 2, 48_000 * 90),
    ])
}

fn vorbis_ogg(comments: &[u8]) -> Vec<u8> {
    let head = cat(&[
        b"\x01vorbis",
        &le32(0),
        &[2],
        &le32(44_100),
        &[0; 12],
        &[0, 1],
    ]);
    cat(&[
        &ogg_page(&head, 2, 0, 0),
        &ogg_page(&cat(&[b"\x03vorbis", comments, &[1]]), 0, 1, 0),
        &ogg_page(b"\x05vorbis", 0, 2, 0),
        &ogg_page(&[0x22; 20], 4, 3, 44_100 * 61),
    ])
}

/// The first stream of an Ogg FLAC file: the comments, then more metadata blocks.
fn ogg_flac(comments: &[u8], picture: Option<&[u8]>) -> Vec<u8> {
    let info = flac_block(0, &stream_info(44_100, 0));
    let head = cat(&[b"\x7fFLAC\x01\0\0\x02fLaC", &info]);
    let last = if picture.is_some() { 0 } else { 0x80 };
    let mut file = cat(&[
        &ogg_page(&head, 2, 0, 0),
        &ogg_page(&flac_block(4 | last, comments), 0, 1, 0),
    ]);
    if let Some(picture) = picture {
        file.extend(ogg_page(&flac_block(0x86, picture), 0, 2, 0));
    }
    file.extend(ogg_page(&[0xff; 20], 4, 3, 44_100 * 33));
    file
}

/// A WAV (`RIFF`) or AIFF (`FORM`) file.
fn iff(form: &[u8; 4], chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let (container, size): (_, fn(usize) -> [u8; 4]) = match form {
        b"WAVE" => (b"RIFF", le32),
        _ => (b"FORM", be32),
    };
    let mut body = form.to_vec();
    for (id, content) in chunks {
        body.extend(cat(&[*id, &size(content.len()), content]));
        body.resize(body.len().next_multiple_of(2), 0);
    }
    cat(&[container, &size(body.len()), &body])
}

/// The common chunk of 44.1 kHz stereo.
fn aiff_common(frames: usize, compression: &[u8]) -> Vec<u8> {
    let rate = [0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0];
    cat(&[&[0, 2], &be32(frames), &[0, 16], &rate, compression])
}

fn wav_format() -> Vec<u8> {
    cat(&[&[1, 0, 2, 0], &le32(44_100), &le32(176_400), &[4, 0, 16, 0]])
}

fn read(name: &str, bytes: &[u8]) -> Track {
    read_track(&mut Cursor::new(bytes), name)
}

#[test]
fn file_names_years_and_cache_rows() {
    assert!(is_music_file_name("a/b.FLAC") && is_music_file_name("x.y.opus"));
    assert!(
        ["a.aif", "a.AIFF", "a.aifc"]
            .into_iter()
            .all(is_music_file_name)
    );
    assert!(!is_music_file_name("cover.jpg") && !is_music_file_name("a.mp3/notes"));
    assert_eq!(
        [" 2024-12-17", "1998", "199", "not a date", "20é4"].map(parse_tag_year),
        [2024, 1998, 0, 0, 0]
    );
    let row = Track {
        size: 5,
        mtime: 7,
        has_audio_properties: true,
        ..Track::default()
    };
    assert!(cached_track_is_current(&row, 5, 7));
    assert!(!cached_track_is_current(&row, 6, 7) && !cached_track_is_current(&row, 5, 8));
}

#[test]
fn id3_versions_and_encodings() {
    let track = read(
        "a.mp3",
        &id3(
            3,
            &[
                frame_v3("TIT2", 0, b"Caf\xe9"),
                frame_v3("TPE1", 1, b"\xff\xfeZ\0e\0"),
                frame_v3("TALB", 0, b"Alb"),
                frame_v3("TYER", 0, b"1998"),
            ],
        ),
    );
    assert_eq!(
        (track.title.as_str(), track.artist.as_str()),
        ("Café", "Ze")
    );
    assert_eq!((track.album.as_str(), track.year), ("Alb", 1998));

    let track = read(
        "b.mp3",
        &id3(
            4,
            &[
                frame_v4("TIT2", 3, "äiti".as_bytes()),
                frame_v4("TPE1", 2, b"\0B\0d"),
                frame_v4("TDRC", 3, b"2024-12-17"),
                // The first frame of a kind counts.
                frame_v4("TIT2", 3, b"Second"),
            ],
        ),
    );
    assert_eq!(
        (track.title.as_str(), track.artist.as_str(), track.year),
        ("äiti", "Bd", 2024)
    );

    let old = cat(&[
        &[0x42; 500],
        &id3v1("Old Title", "Old Artist", "Old Album", 9),
    ]);
    let track = read("c.mp3", &old);
    assert_eq!(
        (track.title.as_str(), track.artist.as_str()),
        ("Old Title", "Old Artist")
    );
    assert_eq!((track.album.as_str(), track.number), ("Old Album", 9));
}

#[test]
fn broken_or_missing_tags_fall_back_to_the_file_name() {
    let track = read(
        "dir/titleonly.mp3",
        &id3(3, &[frame_v3("TIT2", 0, b"Only")]),
    );
    assert_eq!((track.title.as_str(), track.artist.as_str()), ("Only", ""));
    assert_eq!(read("/m/No Tags.v1.mp3", &[0x42; 300]).title, "No Tags.v1");
    let mut bad = id3(3, &[frame_v3("TIT2", 0, b"Zed")]);
    bad[14..18].copy_from_slice(&be32(0x7fff_ffff));
    assert_eq!(read("bad.mp3", &bad).title, "bad");
    assert_eq!(read("short.mp3", b"ID3\x03").title, "short");
    // A frame that cannot be decoded does not hide the others.
    let mixed = id3(
        4,
        &[
            frame_v4("TIT2", 9, b"x"),
            frame_v4("TALB", 1, b"x"),
            frame_v4("TPE1", 3, b"Band"),
        ],
    );
    assert_eq!(read("mixed.mp3", &mixed).artist, "Band");
    let missing = read_local_track("/nowhere/Gone.mp3");
    assert!(missing.title == "Gone" && !missing.has_audio_properties);
}

#[test]
fn track_numbers() {
    let number = |text: &[u8]| read("n.mp3", &id3(3, &[frame_v3("TRCK", 0, text)])).number;
    assert_eq!(
        [&b"7/12"[..], b"03", b"x", b"10000"].map(number),
        [7, 3, 0, 0]
    );
    let track = read("n.flac", &flac(&vorbis(&["TITLE=V", "TRACKNUMBER=4/10"])));
    assert_eq!(track.number, 4);
}

#[test]
fn flac_tags_and_properties() {
    let comments = vorbis(&["title=Song", "ARTIST=Singer", "Album=Disc", "date=2001"]);
    let track = read("f.flac", &flac(&comments));
    assert_eq!(
        (track.title.as_str(), track.artist.as_str()),
        ("Song", "Singer")
    );
    assert!(track.album == "Disc" && track.year == 2001 && track.lossless);
    let track = read("g.flac", &flac(&vorbis(&["GENRE=x", "DATE=not a date"])));
    assert!(track.title == "g" && track.artist.is_empty() && track.year == 0);
    let mut block = vorbis(&["TITLE=X"]);
    block[8..12].copy_from_slice(&le32(0x7fff_ffff));
    // A wrong count does not hide the comments that are there.
    assert_eq!(read("h.flac", &flac(&block)).title, "X");
}

#[test]
fn ogg_tags_and_properties() {
    let comments = vorbis(&[
        "TITLE=Song",
        "artist=Artist",
        "ALBUM=Album",
        "TRACKNUMBER=2",
    ]);
    let track = read("o.opus", &opus(&comments));
    assert_eq!(
        (track.title.as_str(), track.artist.as_str()),
        ("Song", "Artist")
    );
    assert_eq!((track.album.as_str(), track.number), ("Album", 2));
    assert_eq!((track.sample_rate, track.duration_secs), (48_000, 90));
    let track = read("f.ogg", &ogg_flac(&comments, None));
    assert_eq!((track.title.as_str(), track.number), ("Song", 2));
    assert_eq!((track.sample_rate, track.duration_secs), (44_100, 33));
    assert!(track.lossless);
    let track = read("v.ogg", &vorbis_ogg(&comments));
    assert_eq!((track.title.as_str(), track.number), ("Song", 2));
    assert_eq!((track.sample_rate, track.duration_secs), (44_100, 61));
    // A comment packet longer than 255 bytes spans several lacing values.
    let long = format!("COMMENT={}", "x".repeat(700));
    let track = read(
        "big.opus",
        &opus(&vorbis(&["TITLE=Long", &long, "ALBUM=Big"])),
    );
    assert_eq!(
        (track.title.as_str(), track.album.as_str()),
        ("Long", "Big")
    );
    assert_eq!(read("junk.ogg", &[0x42; 100]).title, "junk");
    assert_eq!(read("trunc.opus", &opus(&comments)[..60]).title, "trunc");
}

#[test]
fn mp4_tags() {
    let number = [&[0; 8][..], b"\0\0\0\x05\0\x0c\0\0"].concat();
    let number = mp4_box(b"trkn", &mp4_box(b"data", &number));
    let items = cat(&[
        &mp4_text(b"\xa9nam", "M4A Song"),
        &mp4_text(b"\xa9ART", "M4A Artist"),
        &mp4_text(b"\xa9alb", "älbum"),
        &mp4_text(b"\xa9day", "2012-01-19"),
        &number,
    ]);
    for moov_first in [true, false] {
        let track = read("a.m4a", &mp4(&items, moov_first));
        assert_eq!(
            (track.title.as_str(), track.artist.as_str()),
            ("M4A Song", "M4A Artist")
        );
        assert_eq!(
            (track.album.as_str(), track.number, track.year),
            ("älbum", 5, 2012)
        );
    }
    let track = read("aa.m4a", &mp4(&mp4_text(b"aART", "Album Artist"), true));
    assert_eq!(
        (track.artist.as_str(), track.title.as_str()),
        ("Album Artist", "aa")
    );
    assert_eq!(read("plain.m4a", &[0x42; 300]).title, "plain");
    for (name, size) in [(b"moov", 0x7fff_ffff), (b"ilst", 3)] {
        let mut bad = mp4(&items, true);
        let at = bad.windows(4).position(|bytes| bytes == name).unwrap();
        bad[at - 4..at].copy_from_slice(&be32(size));
        assert_eq!(read("bad.m4a", &bad).title, "bad");
    }
}

#[test]
fn wav_and_mpeg_properties() {
    let format = cat(&[&[1, 0, 2, 0], &le32(44_100), &le32(176_400), &[4, 0, 16, 0]]);
    let wav = cat(&[
        b"RIFF\0\0\0\0WAVELIST",
        &le32(3),
        b"abc\0fmt ",
        &le32(16),
        &format,
        b"data",
        &le32(176_400 * 2),
        &vec![0; 176_400 * 2],
    ]);
    let track = read("a.wav", &wav);
    assert_eq!((track.sample_rate, track.duration_secs), (44_100, 2));
    assert!(track.lossless && track.bitrate > 1_400_000);

    // 128 kbit/s, 44.1 kHz, stereo MPEG-1 layer III.
    let mut audio = b"\xff\xfb\x90\x00".to_vec();
    audio.resize(160_000, 0);
    let track = read("cbr.mp3", &audio);
    assert_eq!(
        (track.sample_rate, track.bitrate, track.duration_secs),
        (44_100, 128_000, 10)
    );
    audio[36..48].copy_from_slice(b"Xing\0\0\0\x01\0\0\x07\x7b"); // 1915 frames of 1152 samples
    let track = read("vbr.mp3", &audio);
    assert_eq!((track.duration_secs, track.bitrate), (50, 25_600));
}

#[test]
fn wav_and_aiff_tags() {
    let image = b"\x89PNG image".as_slice();
    let tag = id3(
        3,
        &[
            frame_v3("TIT2", 0, b"Id3 Title"),
            frame_v3("TPE1", 0, b"Id3 Artist"),
            frame_v3("USLT", 0, b"engabout\0Words"),
            frame_v3("APIC", 0, &cat(&[b"image/png\0\x03\0", image])),
        ],
    );
    let info = |fields: &[(&[u8; 4], &[u8])]| {
        let list = iff(b"WAVE", fields);
        cat(&[b"INFO", &list[12..]])
    };
    let info = info(&[
        (b"INAM", b"Info Title\0"),
        (b"IART", b"Caf\xe9\0\0"),
        (b"IPRD", b"Disc\0"),
        (b"ICRD", b"2001-02-03\0"),
        (b"IPRT", b"3/9\0"),
    ]);
    let (format, sound) = (wav_format(), [0; 176_400]);
    let common = aiff_common(44_100, b"");
    let text: [(&[u8; 4], &[u8]); 4] = [
        (b"NAME", b"Name"),
        (b"AUTH", b"Author"),
        (b"(c) ", b"1988 Label"),
        (b"ANNO", b"Made for a test"),
    ];

    let wav = [(b"fmt ", &format[..]), (b"data", &sound), (b"LIST", &info)];
    let aiff = [&[(b"COMM", &common[..]), (b"SSND", &sound)], &text[..]].concat();
    for (name, form, chunks, id, plain, tagged) in [
        (
            "a.wav",
            b"WAVE",
            wav.to_vec(),
            b"id3 ",
            ("Info Title", "Café", "Disc", 2001, 3),
            ("Id3 Title", "Id3 Artist", "Disc", 2001, 3),
        ),
        (
            "a.aif",
            b"AIFF",
            aiff,
            b"ID3 ",
            ("Name", "Author", "", 1988, 0),
            ("Id3 Title", "Id3 Artist", "", 1988, 0),
        ),
    ] {
        let file = iff(form, &chunks);
        let with_tag = iff(form, &[&chunks[..], &[(id, &tag)]].concat());
        for (file, expected) in [(&file, plain), (&with_tag, tagged)] {
            let track = read(name, file);
            let found = (&*track.title, &*track.artist, &*track.album);
            assert_eq!(found, (expected.0, expected.1, expected.2), "{name}");
            assert_eq!((track.year, track.number), (expected.3, expected.4));
            assert_eq!((track.sample_rate, track.duration_secs), (44_100, 1));
            assert!(track.lossless);
        }
        assert_eq!((picture(name, &file), lyrics(name, &file)), (None, None));
        assert_eq!(picture(name, &with_tag).as_deref(), Some(image));
        assert_eq!(lyrics(name, &with_tag).as_deref(), Some("Words"));
    }

    for (compression, lossless) in [(b"sowt", true), (b"FL32", true), (b"ulaw", false)] {
        let common = aiff_common(44_100 * 7, &cat(&[compression, &[0, 0]]));
        let track = read("a.aifc", &iff(b"AIFC", &[(b"COMM", &common)]));
        assert_eq!((track.duration_secs, track.lossless), (7, lossless));
    }
    // A sample rate of zero or infinity gives no duration.
    for exponent in [0, 0xff] {
        let mut common = aiff_common(44_100, b"");
        common[8..10].fill(exponent);
        assert_eq!(
            read("a.aiff", &iff(b"AIFF", &[(b"COMM", &common)])).duration_secs,
            0
        );
    }
}

#[test]
fn fragmented_mp4_uses_a_complete_segment_index() {
    let header = cat(&[&[0; 12], &be32(1000), &be32(10_000)]);
    let moov = mp4_box(b"moov", &mp4_box(b"mvhd", &header));
    let moof = mp4_box(b"moof", &mp4_box(b"traf", b""));
    let fragment = cat(&[&moof, &mp4_box(b"mdat", b"audio")]);
    let segment = |start: usize, duration: usize| {
        let index = [1, 1000, 0, start, 0, 0, 1, fragment.len(), duration, 0].map(be32);
        let index = cat(&[&be32(0x0100_0000), &index.concat()]);
        cat(&[
            &mp4_box(b"styp", b"msdh"),
            &mp4_box(b"sidx", &index),
            &fragment,
        ])
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("indexed.m4a");
    let durations = |parts: &[&[u8]]| {
        fs::write(&path, parts.concat()).unwrap();
        let track = read_local_track(path.to_str().unwrap());
        (track.indexed_duration_ms, track.duration_secs)
    };
    let (first, second) = (segment(0, 10_007), segment(10_007, 14_981));
    assert_eq!(durations(&[&moov, &first, &second]), (24_988, 25));
    assert_eq!(durations(&[&moov, &segment(0, 230)]), (230, 0));
    let cut = &second[..second.len() - 1];
    for rest in [cut, &segment(10_008, 14_981), &fragment] {
        assert_eq!(durations(&[&moov, &first, rest]), (0, 10));
    }
    assert_eq!(durations(&[&first, &second]), (0, 0));
}

fn txxx_v3(description: &str, value: &str) -> Vec<u8> {
    frame_v3("TXXX", 0, format!("{description}\0{value}").as_bytes())
}

fn txxx_v4(description: &str, value: &str) -> Vec<u8> {
    frame_v4("TXXX", 3, format!("{description}\0{value}").as_bytes())
}

#[test]
fn music_brainz_ids() {
    let track = read(
        "mb3.mp3",
        &id3(
            3,
            &[
                frame_v3("TPE1", 0, b"Band"),
                txxx_v3("MusicBrainz Album Artist Id", ID_B),
                txxx_v3("MusicBrainz Album Id", RELEASE),
                frame_v3("TXXX", 0, b""),
            ],
        ),
    );
    assert!(track.artist == "Band" && track.artist_mbids.is_empty());
    assert_eq!(track.album_artist_mbids, [ID_B]);
    assert_eq!(track.release_mbid, RELEASE);
    let track = read(
        "mb4.mp3",
        &id3(
            4,
            &[
                txxx_v4(
                    "MusicBrainz Artist Id",
                    &format!("{}\0{ID_B}", ID_A.to_uppercase()),
                ),
                txxx_v4("musicbrainz artist id", ID_A),
                txxx_v4("MusicBrainz Album Id", &format!("fa{ID_A}")),
                txxx_v4("Other", ID_C),
            ],
        ),
    );
    assert_eq!(track.artist_mbids, [ID_A, ID_B]);
    assert!(track.album_artist_mbids.is_empty() && track.release_mbid.is_empty());
    let wide = cat(&[&utf16("MusicBrainz Artist Id"), &[0, 0], &utf16(ID_A)]);
    let track = read("mb16.mp3", &id3(4, &[frame_v4("TXXX", 1, &wide)]));
    assert_eq!(track.artist_mbids, [ID_A]);

    let comments = [
        format!("MUSICBRAINZ_ARTISTID={ID_A}"),
        format!("musicbrainz_artistid={ID_B}"),
        format!("MUSICBRAINZ_ALBUMARTISTID={ID_C}"),
        format!("MUSICBRAINZ_ALBUMID={RELEASE}"),
        format!("MUSICBRAINZ_TRACKID={ID_A}"),
    ];
    let comments = vorbis(&comments.each_ref().map(String::as_str));
    for track in [
        read("mb.flac", &flac(&comments)),
        read("mb.opus", &opus(&comments)),
    ] {
        assert_eq!(track.artist_mbids, [ID_A, ID_B]);
        assert_eq!(track.album_artist_mbids, [ID_C]);
        assert_eq!(track.release_mbid, RELEASE);
    }

    let apple = "com.apple.iTunes";
    let items = cat(&[
        &mp4_free(apple, "MusicBrainz Artist Id", &[ID_A, ID_B]),
        &mp4_free(apple, "MusicBrainz Album Artist Id", &[ID_B]),
        &mp4_free(apple, "MusicBrainz Album Id", &[RELEASE]),
        &mp4_free(apple, "MusicBrainz Track Id", &[ID_C]),
        &mp4_free("com.example", "MusicBrainz Artist Id", &[ID_C]),
        &mp4_text(b"\xa9nam", "After"),
    ]);
    let track = read("mb.m4a", &mp4(&items, false));
    assert_eq!(track.artist_mbids, [ID_A, ID_B]);
    assert_eq!(track.album_artist_mbids, [ID_B]);
    assert!(track.release_mbid == RELEASE && track.title == "After");
}

#[test]
fn only_real_multi_value_tags_are_split() {
    let track = read(
        "mv4.mp3",
        &id3(
            4,
            &[
                frame_v4("TPE1", 3, b"Alice\0Bob\0Alice"),
                frame_v4("TPE2", 3, b"Alice\0Carol"),
            ],
        ),
    );
    assert_eq!(track.artist_values, ["Alice", "Bob"]);
    assert_eq!(track.artist, "Alice, Bob");
    assert_eq!(track.album_artist_values, ["Alice", "Carol"]);
    assert_eq!(track.album_artist, "Alice, Carol");
    let wide = cat(&[&utf16("Zoé"), &[0, 0], &utf16("Yan")]);
    let track = read("mv16.mp3", &id3(4, &[frame_v4("TPE1", 1, &wide)]));
    assert_eq!(track.artist_values, ["Zoé", "Yan"]);

    let single = |frame, version| {
        let track = read("single.mp3", &id3(version, &[frame]));
        assert!(track.artist_values.is_empty());
        track.artist
    };
    assert_eq!(single(frame_v4("TPE1", 3, b"Solo\0"), 4), "Solo");
    let name = "Simon & Garfunkel; Friends, The / AC/DC feat. Y";
    assert_eq!(single(frame_v4("TPE1", 3, name.as_bytes()), 4), name);
    assert_eq!(single(frame_v3("TPE1", 0, b"Alice/Bob"), 3), "Alice/Bob");
    // ID3v2.3 text ends at the first NUL.
    assert_eq!(single(frame_v3("TPE1", 0, b"Alice\0Bob"), 3), "Alice");

    let track = read(
        "mv.flac",
        &flac(&vorbis(&[
            "ARTIST=Alice",
            "artist=Bob",
            "ARTIST=alice",
            "ALBUMARTIST=Alice",
            "ALBUMARTIST=Carol",
            "ALBUM ARTIST=Dave",
        ])),
    );
    assert_eq!(track.artist_values, ["Alice", "Bob", "alice"]);
    assert_eq!(track.album_artist_values, ["Alice", "Carol"]);
    let track = read("mv1.opus", &opus(&vorbis(&["ARTIST=Only; Name"])));
    assert!(track.artist == "Only; Name" && track.artist_values.is_empty());
    // Without an artist the album artist's values stand in for it.
    let left_right = vorbis(&["ALBUMARTIST=Left", "ALBUMARTIST=Right"]);
    let track = read("mva.opus", &opus(&left_right));
    assert_eq!(track.artist, "Left, Right");
    assert_eq!(track.artist_values, ["Left", "Right"]);
}

fn lyrics(name: &str, bytes: &[u8]) -> Option<String> {
    embedded_lyrics(&mut Cursor::new(bytes), name)
}

fn picture(name: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    embedded_picture(&mut Cursor::new(bytes), name)
}

fn flac_picture(image: &[u8]) -> Vec<u8> {
    let sizes = [0; 16];
    let head = cat(&[
        &be32(3),
        &be32(9),
        b"image/png",
        &be32(2),
        b"hi",
        &sizes,
        &be32(image.len()),
    ]);
    cat(&[&head, image])
}

#[test]
fn embedded_lyrics_in_every_container() {
    let apic = frame_v4("APIC", 0, &[b'x'; 500]);
    let uslt = frame_v4("USLT", 3, b"engdesc\0[00:01.00]Hello\n[00:02.00]World");
    let file = id3(4, &[apic, uslt]);
    assert_eq!(
        lyrics("x.mp3", &file).as_deref(),
        Some("[00:01.00]Hello\n[00:02.00]World")
    );
    assert_eq!(lyrics("x.mp3", &file[..40]), None);
    assert_eq!(lyrics("x.ogg", &file), None);
    let wide = cat(&[b"eng", &utf16(""), &[0, 0], &utf16("Hi")]);
    let file = id3(4, &[frame_v4("USLT", 1, &wide)]);
    assert_eq!(lyrics("y.mp3", &file).as_deref(), Some("Hi"));
    assert_eq!(lyrics("z.mp3", b"ID3\x04\0\0\0\0\0\0"), None);
    let file = flac(&vorbis(&["LYRICS= ", "lyrics=Plain words\nsecond line"]));
    assert_eq!(
        lyrics("a.flac", &file).as_deref(),
        Some("Plain words\nsecond line")
    );
    let file = mp4(&mp4_text(b"\xa9lyr", "Mp4 words"), true);
    assert_eq!(lyrics("a.m4a", &file).as_deref(), Some("Mp4 words"));
}

#[test]
fn embedded_pictures_in_every_container() {
    let image = b"\x89PNG image".as_slice();
    let apic = cat(&[b"image/png\0\x03", b"cover\0", image]);
    let wide = cat(&[b"image/png\0\x03", &utf16("ö"), &[0, 0], image]);
    let title = frame_v3("TIT2", 0, b"T");
    let tag = id3(3, &[title, frame_v3("APIC", 0, &apic)]);
    assert_eq!(picture("a.mp3", &tag).as_deref(), Some(image));
    let tag = id3(4, &[frame_v4("APIC", 1, &wide)]);
    assert_eq!(picture("a.aac", &tag).as_deref(), Some(image));
    let file = cat(&[
        b"fLaC",
        &flac_block(0, &[0; 34]),
        &flac_block(0x86, &flac_picture(image)),
    ]);
    assert_eq!(picture("a.flac", &file).as_deref(), Some(image));
    let file = mp4(&mp4_box(b"covr", &mp4_data(image)), false);
    assert_eq!(picture("a.m4a", &file).as_deref(), Some(image));
    assert_eq!(picture("a.wav", &file), None);
}

#[test]
fn ogg_pictures() {
    let image = b"\x89PNG image".as_slice();
    let base64 = |bytes: &[u8]| data_encoding::BASE64.encode(bytes);
    let link = cat(&[&be32(3), &be32(3), b"-->", &[0; 20], &be32(4), b"http"]);
    let link = format!("METADATA_BLOCK_PICTURE={}", base64(&link));
    let block = base64(&flac_picture(image));
    let block = format!("metadata_block_picture={block}");
    let old = format!("COVERART={}", base64(image));
    let other = format!("COVERART={}", base64(b"other"));
    for comments in [
        vec!["TITLE=T", &block],
        vec![&old],
        vec!["COVERART=no Base64", &link, &old],
        vec![&other, &link, &block], // the newer kind first
        vec![old.trim_end_matches('=')],
    ] {
        let comments = vorbis(&comments);
        for (name, file) in [
            ("a.opus", opus(&comments)),
            ("a.ogg", vorbis_ogg(&comments)),
            ("a.ogg", ogg_flac(&comments, None)),
        ] {
            assert_eq!(picture(name, &file).as_deref(), Some(image), "{name}");
        }
    }
    let block = flac_picture(image);
    let file = ogg_flac(&vorbis(&["TITLE=T"]), Some(&block));
    assert_eq!(picture("a.ogg", &file).as_deref(), Some(image));
    assert_eq!(picture("a.opus", &opus(&vorbis(&["TITLE=T", &link]))), None);

    // Too large for one page, so the comments go on in the next ones, up to the size limit.
    let paged = |image: &[u8]| {
        let old = format!("COVERART={}", base64(image));
        let packet = cat(&[b"OpusTags", &vorbis(&[&old])]);
        let mut file = opus(b"")[..47].to_vec();
        let mut parts = packet.chunks(255 * 255).peekable();
        while let Some(part) = parts.next() {
            let mut page = ogg_page(part, 0, 1, 0);
            if parts.peek().is_some() {
                // A full page has no closing lacing value.
                page[26] = 255;
                page.remove(27 + 255);
            }
            file.extend(page);
        }
        file
    };
    let large = vec![7; 3_000_000];
    assert_eq!(picture("a.opus", &paged(&large)), Some(large));
    assert_eq!(
        picture("a.opus", &paged(&vec![7; 8 * 1024 * 1024 + 1])),
        None
    );
}

#[test]
fn malformed_media_never_panics() {
    let media = cat(&[
        &mp4_box(b"styp", b"msdh"),
        &mp4_box(b"sidx", &[0; 20]),
        &mp4_box(b"moof", &mp4_box(b"traf", b"")),
        &mp4_box(b"mdat", &[0; 128]),
    ]);
    let segments = media.repeat(16);
    let items = cat(&[
        &mp4_text(b"\xa9nam", "Tagged"),
        &mp4_text(b"covr", "image"),
        &mp4_text(b"\xa9lyr", "lyric"),
    ]);
    let meta = cat(&[&be32(0), &mp4_box(b"ilst", &items)]);
    let moov = mp4_box(b"moov", &mp4_box(b"udta", &mp4_box(b"meta", &meta)));
    let long = |size: u64| cat(&[&be32(1), b"moov", &size.to_be_bytes()]);
    let nested = (0..128).fold(moov.clone(), |inner, _| mp4_box(b"moov", &inner));
    let bad = [
        segments.clone(),
        segments[..segments.len() - 1].to_vec(),
        long(0)[..12].to_vec(),
        long(u64::MAX),
        long(15),
        b"\0\0\0\x07moov".to_vec(),
        mp4_box(b"moov", &mp4_box(b"meta", b"abc")),
        nested,
        cat(&[&mp4_box(b"free", b"").repeat(4097), &moov]),
    ];
    for bytes in &bad {
        let track = read("segments.m4a", bytes);
        assert!(track.title == "segments" && track.duration_secs == 0);
        assert_eq!(picture("segments.m4a", bytes), None);
        assert_eq!(lyrics("segments.m4a", bytes), None);
    }
    assert!(!has_mp4_initialization(&mut Cursor::new(&segments)));
    let to_end = cat(&[&be32(0), b"moov"]);
    for header in [to_end, long(moov.len() as u64 + 8)] {
        let bytes = cat(&[&header, &moov[8..]]);
        assert!(has_mp4_initialization(&mut Cursor::new(&bytes)));
        assert_eq!(read("valid.m4a", &bytes).title, "Tagged");
        assert_eq!(picture("valid.m4a", &bytes).as_deref(), Some(&b"image"[..]));
        assert_eq!(lyrics("valid.m4a", &bytes).as_deref(), Some("lyric"));
    }

    let comments = vorbis(&["TITLE=Title", "LYRICS=Text"]);
    let tag = id3(3, &[frame_v3("TIT2", 0, b"Title")]);
    let cover = format!("COVERART={}", data_encoding::BASE64.encode(b"image"));
    let seeds = [
        ("test.m4a", moov),
        (
            "test.mp3",
            id3(
                3,
                &[
                    frame_v3("TIT2", 3, b"Title"),
                    frame_v3("TXXX", 1, &cat(&[&utf16("d"), &[0, 0], &utf16("v")])),
                    frame_v3("APIC", 3, b"image/png\0\x03d\0image"),
                    frame_v3(
                        "USLT",
                        1,
                        &cat(&[b"eng", &utf16("d"), &[0, 0], &utf16("v")]),
                    ),
                ],
            ),
        ),
        (
            "test.flac",
            cat(&[
                b"fLaC",
                &flac_block(0, &stream_info(44_100, 441_000)),
                &flac_block(6, &flac_picture(b"image")),
                &flac_block(0x84, &comments),
                &[0; 32],
            ]),
        ),
        ("test.ogg", vorbis_ogg(&comments)),
        ("test.opus", opus(&comments)),
        ("cover.opus", opus(&vorbis(&[&cover]))),
        (
            "flac.ogg",
            ogg_flac(&comments, Some(&flac_picture(b"image"))),
        ),
        (
            "test.wav",
            iff(
                b"WAVE",
                &[
                    (b"fmt ", &wav_format()),
                    (b"data", &[0; 8]),
                    (b"LIST", b"INFOINAM\x03\0\0\0abc\0"),
                    (b"id3 ", &tag),
                ],
            ),
        ),
        (
            "test.aifc",
            iff(
                b"AIFC",
                &[
                    (b"COMM", &aiff_common(8, b"sowt\0\0")),
                    (b"NAME", b"abc"),
                    (b"ID3 ", &tag),
                ],
            ),
        ),
    ];
    for (name, seed) in &seeds {
        for at in 0..seed.len() {
            let variants = [0, 1, 0x7f, 0x80, 0xff, !seed[at]].map(|value| {
                let mut bytes = seed.clone();
                bytes[at] = value;
                bytes
            });
            for bytes in variants.iter().map(Vec::as_slice).chain([&seed[..at]]) {
                assert!(!read(name, bytes).title.is_empty(), "{name} at {at}");
                picture(name, bytes);
                lyrics(name, bytes);
            }
        }
    }
}

/// Counts the bytes that a remote reader would have to transfer.
struct Counting {
    data: Cursor<Vec<u8>>,
    bytes: usize,
}

impl Read for Counting {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let count = self.data.read(buffer)?;
        self.bytes += count;
        Ok(count)
    }
}

impl Seek for Counting {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.data.seek(pos)
    }
}

#[test]
fn only_the_head_and_tail_of_a_file_are_read() {
    let count = |name: &str, data: &[u8]| {
        let mut reader = Counting {
            data: Cursor::new(data.to_vec()),
            bytes: 0,
        };
        (read_track(&mut reader, name), reader.bytes)
    };
    let audio = vec![0x11; 20 * 1024 * 1024];
    let picture = vec![0; 2 * 1024 * 1024];
    let title = frame_v4("TIT2", 3, b"Title");
    let tag = id3(4, &[frame_v4("APIC", 0, &picture), title]);
    let mp3 = cat(&[&tag, &audio, &id3v1("Other", "Tail Artist", "", 0)]);
    let (track, bytes) = count("a.mp3", &mp3);
    assert_eq!(
        (track.title.as_str(), track.artist.as_str()),
        ("Title", "Tail Artist")
    );
    assert!(bytes < 8 * 1024, "{bytes} bytes read");

    let file = cat(&[
        b"fLaC",
        &flac_block(0, &stream_info(44_100, 44_100 * 200)),
        &flac_block(6, &flac_picture(&picture)),
        &flac_block(0x84, &vorbis(&["TITLE=Title"])),
        &audio,
    ]);
    let (track, bytes) = count("a.flac", &file);
    assert_eq!((track.title.as_str(), track.duration_secs), ("Title", 200));
    assert!(bytes < 8 * 1024, "{bytes} bytes read");

    let (track, bytes) = count("a.mp3", &audio);
    assert!(track.title == "a" && bytes < 8 * 1024);
    // The tag of a WAV or AIFF file comes after the sound, its picture is not read.
    for (name, form) in [("a.wav", b"WAVE"), ("a.aiff", b"AIFF")] {
        let (common, format) = (aiff_common(44_100, b""), wav_format());
        let chunks: [(_, &[u8]); 5] = [
            (b"fmt ", &format),
            (b"COMM", &common),
            (b"data", &audio),
            (b"SSND", b""),
            (b"ID3 ", &tag),
        ];
        let (track, bytes) = count(name, &iff(form, &chunks));
        assert!(track.title == "Title" && track.duration_secs > 0);
        assert!(bytes < 1024, "{bytes} bytes read");
    }
    // An Ogg file without a last page is searched only a little.
    let comments = vorbis(&["TITLE=Title"]);
    let (_, bytes) = count("a.opus", &cat(&[&opus(&comments), &audio]));
    assert!(bytes <= 64 * 1024 + 1024, "{bytes} bytes read");

    // A picture that is only a link is passed over; the ones after the first usable one are not read.
    let link = cat(&[&be32(3), &be32(3), b"-->", &[0; 20], &be32(4), b"http"]);
    let usable = flac_picture(&[7; 1000]);
    let file = cat(&[
        b"fLaC",
        &flac_block(0, &stream_info(44_100, 0)),
        &flac_block(6, &link),
        &flac_block(6, &usable),
        &flac_block(6, &flac_picture(&picture)),
        &flac_block(0x84, &vorbis(&[])),
    ]);
    let mut reader = Counting {
        data: Cursor::new(file),
        bytes: 0,
    };
    let found = embedded_picture(&mut reader, "a.flac");
    assert_eq!(found, Some(vec![7; 1000]));
    assert!(reader.bytes < 8 * 1024, "{} bytes read", reader.bytes);
}

/// Text in the wrong encoding is shown as well as possible.
#[test]
fn invalid_text_is_not_dropped() {
    let title = |encoding, text: &[u8]| {
        let track = read("file.mp3", &id3(4, &[frame_v4("TIT2", encoding, text)]));
        track.title
    };
    assert_eq!(title(3, b"Caf\xe9"), "Café"); // Latin-1 marked as UTF-8
    assert_eq!(title(3, b"\xc3\xa4iti\xff"), "äiti\u{fffd}");
    assert_eq!(title(1, b"Z\0e\0"), "Ze"); // no byte order mark
    assert_eq!(title(1, b"\xfe\xff\0Z\0e\0"), "Ze"); // half a unit too much
    assert_eq!(title(1, b"\xff\xfeZ\0\0\xd8"), "Z\u{fffd}"); // half a surrogate pair
    assert_eq!(title(9, b"Odd"), "Odd");

    let mut comments = vorbis(&["TITLE=Caf~", "ARTIST=\u{e4}~"]);
    for byte in &mut comments {
        if *byte == b'~' {
            *byte = 0xe9;
        }
    }
    for track in [
        read("a.flac", &flac(&comments)),
        read("a.opus", &opus(&comments)),
    ] {
        assert_eq!((&*track.title, &*track.artist), ("Café", "ä\u{fffd}"));
    }
    let mut file = mp4(&mp4_text(b"\xa9nam", "Caf~"), true);
    let at = file.iter().position(|byte| *byte == b'~').unwrap();
    file[at] = 0xe9;
    assert_eq!(read("a.m4a", &file).title, "Café");
}

#[test]
fn damaged_comments_keep_what_came_before() {
    let mut comments = vorbis(&["TITLE=Kept", "ARTIST=Lost"]);
    let at = comments.len() - "ARTIST=Lost".len() - 4;
    comments[at..at + 4].copy_from_slice(&le32(0x7fff_ffff));
    let file = cat(&[
        b"fLaC",
        &flac_block(0, &stream_info(44_100, 44_100 * 200)),
        &flac_block(0x84, &comments),
    ]);
    let track = read("a.flac", &file);
    assert_eq!((&*track.title, &*track.artist), ("Kept", ""));
    assert_eq!((track.sample_rate, track.duration_secs), (44_100, 200));
    assert!(track.lossless);
    // The file ends inside the comments.
    assert_eq!(read("a.flac", &file[..file.len() - 5]).title, "Kept");

    let track = read("a.opus", &opus(&comments));
    assert_eq!((&*track.title, track.duration_secs), ("Kept", 90));
    let track = read("a.ogg", &vorbis_ogg(&comments));
    assert_eq!((&*track.title, track.duration_secs), ("Kept", 61));
    assert_eq!(track.sample_rate, 44_100);
    // The page after the first part of a long comment packet is gone.
    let long = vorbis(&["TITLE=Kept", &format!("COMMENT={}", "x".repeat(700))]);
    let mut file = opus(&long);
    let first = 47; // the page with the header
    file[first + 26] = 2;
    file.drain(first + 27 + 2..first + 27 + 3);
    assert_eq!(read("a.opus", &file).title, "Kept");
}

#[test]
fn opus_with_any_mapping_family() {
    for family in [1, 2, 3, 255] {
        let mut head = cat(&[b"OpusHead\x01\x04\x38\x01", &le32(48_000), &[0, 0, family]]);
        head.extend([4, 0, 0, 1, 2, 3]);
        let file = cat(&[
            &ogg_page(&head, 2, 0, 0),
            &ogg_page(&cat(&[b"OpusTags", &vorbis(&["TITLE=Room"])]), 0, 1, 0),
            &ogg_page(&[0x22; 20], 4, 2, 48_000 * 90 + 312),
        ]);
        let track = read("a.opus", &file);
        assert_eq!((&*track.title, track.duration_secs), ("Room", 90));
    }
}

fn unsynchronise(bytes: &[u8]) -> Vec<u8> {
    let after = |&byte: &u8| {
        if byte == 0xff {
            vec![byte, 0]
        } else {
            vec![byte]
        }
    };
    bytes.iter().flat_map(after).collect()
}

fn deflate(bytes: &[u8]) -> Vec<u8> {
    let mut plain = flate2::read::ZlibEncoder::new(bytes, Default::default());
    let mut packed = Vec::new();
    plain.read_to_end(&mut packed).unwrap();
    packed
}

#[test]
fn transformed_id3_frames() {
    let image = b"\xff\xd8\xff\0\xff\xe0 image \xff";
    let apic = cat(&[b"\0image/jpeg\0\x03cover\0", image]);
    let wide = cat(&[&[1], &utf16("Wide ÿ")]);
    let raw_v3 = |id: &str, body: &[u8]| cat(&[id.as_bytes(), &be32(body.len()), &[0, 0], body]);
    let check = |file: &[u8]| {
        assert_eq!(read("a.mp3", file).title, "Wide ÿ");
        assert_eq!(picture("a.mp3", file).as_deref(), Some(&image[..]));
    };

    // ID3v2.3: the whole tag is unsynchronised and the frame sizes do not count the added bytes.
    let body = [raw_v3("APIC", &apic), raw_v3("TIT2", &wide)].concat();
    let mut file = id3(3, &[unsynchronise(&body)]);
    file[5] = 0x80;
    check(&file);

    // ID3v2.4: each frame by itself, with or without the flag in its own header.
    for (tag_flag, frame_flag) in [(0x80, 0), (0, 2), (0x80, 2)] {
        let frame = |id: &str, body: &[u8]| {
            let body = unsynchronise(body);
            let size = sync_safe(body.len());
            cat(&[id.as_bytes(), &size, &[0, frame_flag], &body])
        };
        let mut file = id3(4, &[frame("APIC", &apic), frame("TIT2", &wide)]);
        file[5] = tag_flag;
        check(&file);
    }

    // Compressed, in v2.4 also grouped and unsynchronised.
    let packed = |id: &str, body: &[u8]| {
        let content = cat(&[&be32(body.len()), &deflate(body)]);
        cat(&[id.as_bytes(), &be32(content.len()), &[0, 0x80], &content])
    };
    check(&id3(3, &[packed("APIC", &apic), packed("TIT2", &wide)]));
    let packed = |id: &str, body: &[u8]| {
        let content = cat(&[&[1], &sync_safe(body.len()), &deflate(body)]);
        let content = unsynchronise(&content);
        let size = sync_safe(content.len());
        cat(&[id.as_bytes(), &size, &[0, 0x4b], &content])
    };
    check(&id3(4, &[packed("APIC", &apic), packed("TIT2", &wide)]));
    // An encrypted frame is passed over, and a bomb stops at the size limit.
    let mut encrypted = frame_v4("TIT2", 3, b"secret");
    encrypted[9] = 4;
    let bomb = packed("TALB", &vec![b'x'; 20_000_000]);
    let track = read(
        "a.mp3",
        &id3(4, &[encrypted, bomb, frame_v4("TPE1", 3, b"Band")]),
    );
    assert_eq!((&*track.title, &*track.artist), ("a", "Band"));
    assert!(track.album.len() <= 4 * 1024 * 1024);

    // ID3v2.2 has shorter frame headers and other names.
    let frame = |id: &str, body: &[u8]| cat(&[id.as_bytes(), &be32(body.len())[1..], body]);
    let frames = [
        frame("PIC", &cat(&[b"\0JPG\x03cover\0", image])),
        frame("TT2", &wide),
        frame("TP1", b"\0Band\0"),
        frame("TP2", b"\0Various"),
        frame("TAL", b"\0Disc"),
        frame("TYE", b"\x001998"),
        frame("TRK", b"\x003/12"),
        frame(
            "TXX",
            format!("\0MusicBrainz Album Id\0{RELEASE}").as_bytes(),
        ),
        frame("ULT", b"\0engabout\0Words"),
    ];
    let mut unsynchronised = id3(2, &[unsynchronise(&frames.concat())]);
    unsynchronised[5] = 0x80;
    for file in [id3(2, &frames), unsynchronised] {
        check(&file);
        let track = read("a.mp3", &file);
        assert_eq!((&*track.artist, &*track.album_artist), ("Band", "Various"));
        assert_eq!((&*track.album, track.year, track.number), ("Disc", 1998, 3));
        assert_eq!(track.release_mbid, RELEASE);
        assert_eq!(lyrics("a.mp3", &file).as_deref(), Some("Words"));
    }
}

#[test]
fn several_artists_of_an_mp4_item() {
    let artists = cat(&[&mp4_data(b"Alice"), &mp4_data("Bob;C".as_bytes())]);
    let track = read("a.m4a", &mp4(&mp4_box(b"\xa9ART", &artists), true));
    assert_eq!(track.artist_values, ["Alice", "Bob;C"]);
    assert_eq!(track.artist, "Alice, Bob;C");
}

/// Real encoder output; skipped when ffmpeg is missing.
#[test]
fn ffmpeg_files() {
    let ffmpeg = ["ffmpeg", "/opt/homebrew/bin/ffmpeg"]
        .into_iter()
        .find(|program| Command::new(program).arg("-version").output().is_ok());
    let Some(ffmpeg) = ffmpeg else {
        eprintln!("skipped: no ffmpeg");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let make = |name: &str, codec: &str, extra: &[&str]| -> Option<Track> {
        let path = dir.path().join(name);
        let made = Command::new(ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:sample_rate=48000:duration=12")
            .args([
                "-metadata",
                "title=Söng",
                "-metadata",
                "artist=AC/DC",
                "-metadata",
                "track=3/9",
            ])
            .args(["-metadata", "date=2001", "-c:a", codec])
            .args(extra)
            .arg(&path)
            .status()
            .is_ok_and(|status| status.success());
        if !made {
            eprintln!("skipped: ffmpeg cannot make {name}");
        }
        made.then(|| read_local_track(Path::new(&path).to_str().unwrap()))
    };
    let id3 = &["-write_id3v2", "1"][..];
    for (name, codec, extra, lossless) in [
        ("a.mp3", "libmp3lame", &[][..], false),
        ("a.flac", "flac", &[], true),
        ("a.m4a", "aac", &[], false),
        ("b.m4a", "alac", &[], true),
        ("a.opus", "libopus", &[], false),
        ("a.ogg", "libvorbis", &[], false),
        ("b.ogg", "flac", &[], true),
        ("a.wav", "pcm_s16le", &[], true),
        ("a.aiff", "pcm_s24be", id3, true),
        ("a.aifc", "pcm_s16le", id3, true),
        ("b.aifc", "pcm_mulaw", id3, false),
    ] {
        let Some(track) = make(name, codec, extra) else {
            continue;
        };
        assert_eq!(
            (track.sample_rate, track.duration_secs, track.lossless),
            (48_000, 12, lossless),
            "{name}"
        );
        assert!(track.bitrate > 10_000, "{name}");
        assert_eq!(
            (track.title.as_str(), track.artist.as_str()),
            ("Söng", "AC/DC"),
            "{name}"
        );
        assert_eq!((track.number, track.year), (3, 2001), "{name}");
    }
}
