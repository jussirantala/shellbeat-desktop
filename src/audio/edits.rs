//! Which part of an MP4 track is music: edit lists and iTunes' iTunSMPB tag tell the encoder's delay and padding.
//! Symphonia reads the lists but does not give them out.

use std::io::{self, Read, Seek, SeekFrom};
use symphonia::core::meta::{MetadataRevision, RawValue};

const MAX_BOXES: u32 = 4096;
const MAX_EDITS: u32 = 64;

/// The part of a track to play, in ms of its own time.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Span {
    pub(super) begin: f64,
    pub(super) end: Option<f64>,
}

#[derive(Default)]
struct Movie {
    scale: u32,
    tracks: Vec<Track>,
}

#[derive(Default)]
struct Track {
    id: u32,
    scale: u32,
    /// Duration in the movie's scale and start in the track's.
    edits: Vec<(u64, i64)>,
}

/// The spans of the edited tracks by track id. Not an MP4 file: empty.
pub(super) fn read(input: &mut (impl Read + Seek + ?Sized)) -> io::Result<Vec<(u32, Span)>> {
    let end = input.seek(SeekFrom::End(0))?;
    let mut start = [0; 8];
    input.seek(SeekFrom::Start(0))?;
    if end < 8 || input.read_exact(&mut start).is_err() || &start[4..] != b"ftyp" {
        return Ok(Vec::new());
    }
    let mut movie = Movie::default();
    walk(input, 0, end, &mut MAX_BOXES.clone(), &mut movie)?;
    let spans = movie.tracks.iter().filter_map(|track| {
        // An entry that starts at -1 is silence before the music.
        let mut edits = track.edits.iter().filter(|(_, start)| *start >= 0);
        let (length, start) = *edits.next()?;
        if track.scale == 0 || movie.scale == 0 {
            return None;
        }
        let begin = start as f64 * 1000.0 / f64::from(track.scale);
        let length = length as f64 * 1000.0 / f64::from(movie.scale);
        // Several edits cut pieces out; they are played through from the first one.
        let whole = length == 0.0 || edits.next().is_some();
        let span = Span {
            begin,
            end: (!whole).then_some(begin + length),
        };
        Some((track.id, span))
    });
    Ok(spans.collect())
}

/// Stops after the moov box.
fn walk(
    input: &mut (impl Read + Seek + ?Sized),
    mut at: u64,
    end: u64,
    budget: &mut u32,
    movie: &mut Movie,
) -> io::Result<()> {
    while end.saturating_sub(at) >= 8 && *budget > 0 {
        *budget -= 1;
        input.seek(SeekFrom::Start(at))?;
        let (small, kind) = (number(input, 4)?, number(input, 4)? as u32);
        let (size, header) = match small {
            0 => (end - at, 8),
            1 => (number(input, 8)?, 16),
            size => (size, 8),
        };
        if size < header || size > end - at {
            return Ok(());
        }
        let next = at + size;
        let version = |input: &mut _| -> io::Result<u64> { Ok(number(input, 4)? >> 24) };
        match &kind.to_be_bytes() {
            b"moov" => return walk(input, at + header, next, budget, movie),
            b"trak" => {
                movie.tracks.push(Track::default());
                walk(input, at + header, next, budget, movie)?;
            }
            b"mdia" | b"edts" => walk(input, at + header, next, budget, movie)?,
            b"mvhd" => movie.scale = after_dates(input)?,
            b"tkhd" => {
                let id = after_dates(input)?;
                if let Some(track) = movie.tracks.last_mut() {
                    track.id = id;
                }
            }
            b"mdhd" => {
                let scale = after_dates(input)?;
                if let Some(track) = movie.tracks.last_mut() {
                    track.scale = scale;
                }
            }
            b"elst" => {
                let long = version(input)? == 1;
                let count = number(input, 4)?.min(MAX_EDITS.into());
                for _ in 0..count {
                    let edit = if long {
                        (number(input, 8)?, number(input, 8)? as i64)
                    } else {
                        let length = number(input, 4)?;
                        (length, i64::from(number(input, 4)? as u32 as i32))
                    };
                    number(input, 4)?; // rate
                    if let Some(track) = movie.tracks.last_mut() {
                        track.edits.push(edit);
                    }
                }
            }
            _ => {}
        }
        at = next;
    }
    Ok(())
}

/// The field that follows version, creation and modification date.
fn after_dates(input: &mut (impl Read + ?Sized)) -> io::Result<u32> {
    let size = if number(input, 4)? >> 24 == 1 { 8 } else { 4 };
    number(input, size)?;
    number(input, size)?;
    Ok(number(input, 4)? as u32)
}

fn number(input: &mut (impl Read + ?Sized), size: usize) -> io::Result<u64> {
    let mut bytes = [0; 8];
    input.read_exact(&mut bytes[8 - size..])?;
    Ok(u64::from_be_bytes(bytes))
}

/// iTunSMPB counts delay, padding and music in samples of the AAC core, which for HE-AAC has half the sample rate. The
/// three add up to the whole track, so its length gives the scale.
pub(super) fn itunes(tags: &MetadataRevision, track_ms: f64) -> Option<Span> {
    let tag = tags
        .media
        .tags
        .iter()
        .find(|tag| tag.raw.key.ends_with("iTunSMPB"))?;
    let RawValue::String(text) = &tag.raw.value else {
        return None;
    };
    parse_itunes(text, track_ms)
}

fn parse_itunes(text: &str, track_ms: f64) -> Option<Span> {
    let mut numbers = text
        .split_whitespace()
        .skip(1)
        .map(|field| u64::from_str_radix(field, 16).map(|n| n as f64).ok());
    let mut next = || numbers.next().flatten();
    let (delay, padding, music) = (next()?, next()?, next()?);
    let total = delay + padding + music;
    if music < 1.0 || track_ms <= 0.0 {
        return None;
    }
    let scale = track_ms / total;
    // A rate no AAC stream has means that the tag belongs to another version of the file.
    let rate = 1000.0 / scale;
    let known = [
        96_000.0, 88_200.0, 64_000.0, 48_000.0, 44_100.0, 32_000.0, 24_000.0, 22_050.0, 16_000.0,
        12_000.0, 11_025.0, 8000.0, 7350.0,
    ];
    let fits = |known: &f64| (rate / known - 1.0).abs() * total < 1024.0;
    known.iter().any(fits).then_some(Span {
        begin: delay * scale,
        end: Some((delay + music) * scale),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32 + 8).to_be_bytes();
        [&size[..], kind, body].concat()
    }

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }

    fn movie(edits: &[u32]) -> Vec<u8> {
        let track = [
            atom(b"tkhd", &words(&[0, 0, 0, 7])),
            atom(b"edts", &atom(b"elst", &words(edits))),
            atom(b"mdia", &atom(b"mdhd", &words(&[0, 0, 0, 44_100]))),
        ];
        let moov = [
            atom(b"mvhd", &words(&[0, 0, 0, 1000])),
            atom(b"trak", &track.concat()),
        ];
        [atom(b"ftyp", b"M4A "), atom(b"moov", &moov.concat())].concat()
    }

    #[test]
    fn reads_edit_lists() {
        let read = |data: Vec<u8>| read(&mut Cursor::new(data));
        let one = read(movie(&[0, 1, 3000, 441, 0x10000])).unwrap();
        let end = Some(3010.0);
        assert_eq!(one, [(7, Span { begin: 10.0, end })]);
        let silence_first = [0, 2, 50, u32::MAX, 0x10000, 3000, 441, 0x10000];
        assert_eq!(read(movie(&silence_first)).unwrap(), one);
        let fragmented = read(movie(&[0, 1, 0, 441, 0x10000])).unwrap();
        assert_eq!(fragmented[0].1.end, None);
        assert_eq!(read(movie(&[0, 0])).unwrap(), []);
        assert_eq!(read(b"RIFF1234WAVE".to_vec()).unwrap(), []);
        let mut cut = movie(&[0, 1, 3000, 441, 0x10000]);
        cut.truncate(70);
        assert_eq!(read(cut).unwrap(), []); // boxes larger than the file
        assert!(read(movie(&[0, u32::MAX, 3000, 441])).is_err());
    }

    #[test]
    fn scales_the_itunes_tag() {
        // An HE-AAC track of 69632 core samples at 22050 Hz.
        let text = " 00000000 00000840 0000055A 0000000000010266 00000000";
        let span = parse_itunes(text, 69_632.0 / 22.05).unwrap();
        assert!((span.begin - 2112.0 / 22.05).abs() < 1e-9);
        assert!((span.end.unwrap() - span.begin - 3000.0).abs() < 1e-9);
        assert_eq!(parse_itunes(text, 500.0), None);
        assert_eq!(parse_itunes(" 00000000 zz", 500.0), None);
        assert_eq!(parse_itunes(" 0 0 0 0", 500.0), None);
    }
}
