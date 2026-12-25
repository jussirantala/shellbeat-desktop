//! MPEG audio and ADTS files: frames in a row without time stamps. Symphonia's readers guess where a time is in a file
//! with a variable bitrate, or read everything before it.

use std::io::{self, BufReader, Read, Seek, SeekFrom};
use symphonia::core::codecs::audio::AudioCodecId;
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3,
};
use symphonia::core::io::MediaSource;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, Timestamp};

const HEADER_BYTES: usize = 7; // ADTS; MPEG audio needs 4
/// Every so many frames the position is remembered for seeking.
const INDEX_STEP: u32 = 16;
/// Where to look for the first frame, and how far when the file name promises one.
const HEAD_BYTES: u64 = 16 * 1024;
const JUNK_BYTES: u64 = 256 * 1024;
/// A file without a frame count is read through for its duration up to this size.
const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;
/// ID3 tags in front of the music.
const MAX_TAGS: u32 = 16;
const JUMP_BYTES: u64 = 64 * 1024;
/// How many frames must agree on a bitrate to call it constant.
const BITRATE_FRAMES: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Header {
    codec: AudioCodecId,
    length: u32,
    samples: u32,
    rate: u32,
    channels: u32,
    /// 0 for ADTS, which does not tell.
    bitrate: u32,
}

impl Header {
    fn parse(head: &[u8]) -> Option<Self> {
        match head {
            [0xff, b, ..] if b & 0xf6 == 0xf0 => Self::adts(head),
            [0xff, b, c, d, ..] if b & 0xe0 == 0xe0 => Self::mpeg(*b, *c, *d),
            _ => None,
        }
    }

    fn mpeg(b: u8, c: u8, d: u8) -> Option<Self> {
        // kbit/s by index: MPEG 1 layer I, II, III, then MPEG 2 and 2.5 layer I, II and III.
        const BITRATES: [[u32; 14]; 5] = [
            [
                32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
            ],
            [
                32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
            ],
            [
                32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
            ],
            [
                32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
            ],
            [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
        ];
        let shift = match b >> 3 & 3 {
            3 => 0,
            2 => 1,
            0 => 2,
            _ => return None,
        };
        let layer = 4 - usize::from(b >> 1 & 3); // 4 is not a layer
        let codec = [CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3]
            .get(layer - 1)
            .copied()?;
        let row = if shift == 0 {
            layer - 1
        } else {
            3.max(layer.min(2) + 2)
        };
        let index = usize::from(c >> 4).checked_sub(1)?; // 0 is a free bitrate, which symphonia cannot decode
        let bitrate = BITRATES[row].get(index)? * 1000;
        let rate = [44_100, 48_000, 32_000].get(usize::from(c >> 2 & 3))? >> shift;
        let samples = match layer {
            1 => 384,
            3 if shift > 0 => 576,
            _ => 1152,
        };
        let padding = u32::from(c >> 1 & 1);
        let length = if layer == 1 {
            (12 * bitrate / rate + padding) * 4
        } else {
            samples / 8 * bitrate / rate + padding
        };
        Some(Self {
            codec,
            length,
            samples,
            rate,
            channels: if d >> 6 == 3 { 1 } else { 2 },
            bitrate,
        })
    }

    fn adts(head: &[u8]) -> Option<Self> {
        const RATES: [u32; 13] = [
            96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
            8000, 7350,
        ];
        let &[_, _, c, d, e, f, g, ..] = head else {
            return None;
        };
        let length = u32::from(d & 3) << 11 | u32::from(e) << 3 | u32::from(f >> 5);
        (length > HEADER_BYTES as u32).then_some(Self {
            codec: CODEC_ID_AAC,
            length,
            samples: 1024 * (u32::from(g & 3) + 1),
            rate: *RATES.get(usize::from(c >> 2 & 15))?,
            channels: u32::from((c & 1) << 2 | d >> 6),
            bitrate: 0,
        })
    }

    fn continues(&self, before: &Self) -> bool {
        self.codec == before.codec && self.rate == before.rate
    }
}

/// Position of the first frame, `None` when this is another format. `named`: the file name promises such frames.
pub(super) fn find(input: &mut dyn MediaSource, named: bool) -> io::Result<Option<u64>> {
    let mut start = 0;
    let size = input.byte_len().unwrap_or(u64::MAX);
    for _ in 0..MAX_TAGS {
        input.seek(SeekFrom::Start(start))?;
        let mut tag = Vec::new();
        (&mut *input).take(10).read_to_end(&mut tag)?;
        let &[b'I', b'D', b'3', _, _, flags, a, b, c, d] = &tag[..] else {
            break;
        };
        let length = [a, b, c, d]
            .iter()
            .fold(0, |length, &byte| length << 7 | u64::from(byte & 0x7f));
        start += 10 + length + if flags & 0x10 != 0 { 10 } else { 0 };
    }
    let mut data = Vec::new();
    for limit in [HEAD_BYTES, JUNK_BYTES] {
        input.seek(SeekFrom::Start(start + data.len() as u64))?;
        let more = limit - data.len() as u64;
        (&mut *input).take(more).read_to_end(&mut data)?;
        let at_end = start + data.len() as u64 >= size;
        // Junk before the first frame is only skipped when the name says that there is one.
        let offsets = if named { data.len() } else { 1.min(data.len()) };
        if let Some(offset) = (0..offsets).find(|&at| frames_follow(&data[at..], at_end)) {
            return Ok(Some(start + offset as u64));
        }
        if !named || at_end {
            break;
        }
    }
    Ok(None)
}

/// Three frames in a row, or fewer that end exactly with the file.
fn frames_follow(data: &[u8], at_end: bool) -> bool {
    let mut at = 0;
    let mut first: Option<Header> = None;
    for count in 0..3 {
        if at_end && count > 0 && at == data.len() {
            return true;
        }
        let Some(header) = data.get(at..).and_then(Header::parse) else {
            return false;
        };
        if first.is_some_and(|first| !header.continues(&first)) {
            return false;
        }
        first = Some(header);
        at += header.length as usize;
    }
    true
}

/// What the Xing, Info or VBRI frame at the start of an MP3 file tells.
struct Info {
    frames: Option<u32>,
    delay: u32,
    padding: u32,
    /// Positions in the file by fraction of the duration.
    table: Vec<(f64, u64)>,
    constant: bool,
}

impl Info {
    /// `at` is the frame's position and `end` that of the end of the file.
    fn parse(frame: &[u8], header: &Header, at: u64, end: u64) -> Option<Self> {
        let number = |at: usize, size: usize| {
            let bytes = frame.get(at..at + size)?;
            Some(bytes.iter().fold(0, |n, &byte| n << 8 | u32::from(byte)))
        };
        let side_info = match (header.samples, header.channels) {
            (1152, 1) | (576, 2) => 17,
            (1152, _) => 32,
            _ => 9,
        };
        if header.codec != CODEC_ID_MP3 {
            return None;
        }
        let tag = 4 + side_info;
        let id = frame.get(tag..tag + 4)?;
        if id != b"Xing" && id != b"Info" {
            return Self::parse_vbri(&number, at, end);
        }
        let flags = number(tag + 4, 4)?;
        let mut next = tag + 8;
        let mut field = |bit: u32, size: usize| {
            let start = next;
            next += if flags & bit != 0 { size } else { 0 };
            (flags & bit != 0).then_some(start)
        };
        let frames = field(1, 4).and_then(|at| number(at, 4));
        let bytes = field(2, 4).and_then(|at| number(at, 4));
        let table = field(4, 100).and_then(|at| frame.get(at..at + 100));
        field(8, 4);
        // Only these encoders are known to fill in the delay.
        let encoder = frame.get(next..next + 4);
        let known = [&b"LAME"[..], b"Lavf", b"Lavc"];
        let gaps = encoder
            .filter(|encoder| known.contains(encoder))
            .and_then(|_| number(next + 21, 3));
        let (delay, padding) = gaps.map_or((0, 0), |gaps| {
            const DECODER_DELAY: u32 = 529;
            let padding = (gaps & 0xfff).saturating_sub(DECODER_DELAY);
            ((gaps >> 12) + DECODER_DELAY, padding)
        });
        let size = bytes.map_or(end - at, |bytes| u64::from(bytes).min(end - at));
        let entry =
            |(i, &part): (usize, &u8)| (i as f64 / 100.0, at + size * u64::from(part) / 256);
        Some(Self {
            frames,
            delay,
            padding,
            table: table.map_or_else(Vec::new, |table| {
                table.iter().enumerate().map(entry).collect()
            }),
            constant: id == b"Info",
        })
    }

    fn parse_vbri(number: &dyn Fn(usize, usize) -> Option<u32>, at: u64, end: u64) -> Option<Self> {
        const TAG: usize = 36;
        if number(TAG, 4)? != u32::from_be_bytes(*b"VBRI") {
            return None;
        }
        let frames = number(TAG + 14, 4)?;
        let (entries, scale) = (number(TAG + 18, 2)?, number(TAG + 20, 2)?);
        let (size, step) = (number(TAG + 22, 2)? as usize, number(TAG + 24, 2)?);
        let mut table = Vec::new();
        let mut position = at;
        if (1..=4).contains(&size) && frames > 0 {
            for i in 0..entries {
                let Some(length) = number(TAG + 26 + i as usize * size, size) else {
                    break;
                };
                table.push((f64::from(i) * f64::from(step) / f64::from(frames), position));
                position += u64::from(length) * u64::from(scale);
            }
        }
        table.retain(|&(part, position)| part < 1.0 && position < end);
        Some(Self {
            frames: Some(frames).filter(|&frames| frames > 0),
            delay: 0,
            padding: 0,
            table,
            constant: false,
        })
    }
}

pub(super) struct FrameReader {
    input: BufReader<Box<dyn MediaSource>>,
    /// Where the next frame is expected, and the time in samples at which it starts.
    position: u64,
    clock: u64,
    /// `clock` was counted and not estimated.
    pub(super) exact: bool,
    /// A frame ended at `position`.
    synced: bool,
    first: Header,
    current: Header,
    /// Known starts of frames: time and position.
    index: Vec<(u64, u64)>,
    until_index: u32,
    /// Estimated positions by time, empty when there is nothing to go by.
    map: Vec<(u64, u64)>,
    bitrate: Option<u32>,
    /// Samples before the music, and those of the music when they are known.
    pub(super) delay: u32,
    pub(super) music: Option<u64>,
    /// The encoder told where the music ends.
    pub(super) gapless: bool,
}

impl FrameReader {
    /// `start` comes from `find`. `here` tells whether everything before a position can be read without waiting.
    pub(super) fn open(
        input: Box<dyn MediaSource>,
        start: u64,
        here: &dyn Fn(u64) -> bool,
    ) -> io::Result<Self> {
        let end = input.byte_len().unwrap_or(0).max(start);
        let mut input = BufReader::with_capacity(JUMP_BYTES as usize, input);
        input.seek(SeekFrom::Start(start))?;
        let mut head = [0; HEADER_BYTES];
        input.read_exact(&mut head)?;
        let first = Header::parse(&head).ok_or(io::ErrorKind::InvalidData)?;
        let mut frame = Vec::new();
        input.seek_relative(-(HEADER_BYTES as i64))?;
        input
            .by_ref()
            .take(first.length.into())
            .read_to_end(&mut frame)?;
        let info = Info::parse(&frame, &first, start, end);
        let audio = start
            + if info.is_some() {
                frame.len() as u64
            } else {
                0
            };
        let mut reader = Self {
            input,
            position: 0,
            clock: 0,
            exact: true,
            synced: true,
            first,
            current: first,
            index: vec![(0, audio)],
            until_index: INDEX_STEP,
            map: Vec::new(),
            bitrate: None,
            delay: 0,
            music: None,
            gapless: false,
        };
        reader.go_to(0, audio)?;
        if first.bitrate > 0 && info.as_ref().is_none_or(|info| info.constant) {
            reader.bitrate = reader.constant_bitrate()?;
            if here(end) {
                // A quiet start can look constant; look further where that is free.
                for quarter in 1..4 {
                    reader.go_to(0, audio + (end - audio) * quarter / 4)?;
                    reader.synced = false;
                    let header = reader.next_header()?;
                    let same = |bitrate: &u32| header.is_none_or(|h| h.bitrate == *bitrate);
                    reader.bitrate = reader.bitrate.filter(same);
                }
            }
            reader.go_to(0, audio)?;
        }
        let mut total = None;
        if let Some(info) = &info {
            let spare = u64::from(info.delay) + u64::from(info.padding);
            total = info
                .frames
                .map(|frames| u64::from(frames) * u64::from(first.samples))
                .filter(|&total| total > spare);
            if total.is_some() {
                (reader.delay, reader.gapless) = (info.delay, info.delay > 0);
                reader.music = total.map(|total| total - spare);
            }
        }
        if let Some(bitrate) = reader.bitrate {
            let samples = |bytes: u64| bytes * 8 * u64::from(first.rate) / u64::from(bitrate);
            reader.map = vec![(0, audio), (samples(end - audio), end)];
            total = total.or(Some(samples(end - audio)));
        } else if let (Some(info), Some(total)) = (&info, total) {
            let time = |part: f64| (part * total as f64) as u64;
            reader.map = info
                .table
                .iter()
                .map(|&(part, at)| (time(part), at))
                .collect();
            reader.map.push((total, end));
            reader.map[0] = (0, audio);
            // A damaged table must not send the estimates backwards.
            let mut last = (0, 0);
            reader.map.retain(|&(time, at)| {
                let rises = last == (0, 0) || (time > last.0 && at > last.1);
                if rises {
                    last = (time, at);
                }
                rises
            });
        }
        if total.is_none() && here(end) && end - audio <= MAX_SCAN_BYTES {
            reader.walk(u64::MAX)?;
            total = Some(reader.clock);
            reader.go_to(0, audio)?;
        }
        reader.music = reader.music.or(total);
        Ok(reader)
    }

    pub(super) fn codec(&self) -> AudioCodecId {
        self.first.codec
    }

    pub(super) fn rate(&self) -> u32 {
        self.first.rate
    }

    /// Changes when the decoder has to be replaced.
    pub(super) fn shape(&self) -> (u32, u32) {
        (self.current.rate, self.current.channels)
    }

    fn constant_bitrate(&mut self) -> io::Result<Option<u32>> {
        let mut bitrate = None;
        for _ in 0..BITRATE_FRAMES {
            let Some(header) = self.next_header()? else {
                break;
            };
            if bitrate.is_some_and(|bitrate| bitrate != header.bitrate) {
                return Ok(None);
            }
            bitrate = Some(header.bitrate);
            self.input.seek_relative(header.length.into())?;
            self.pass(&header);
        }
        Ok(bitrate)
    }

    fn go_to(&mut self, clock: u64, position: u64) -> io::Result<()> {
        self.input.seek(SeekFrom::Start(position))?;
        (self.clock, self.position) = (clock, position);
        (self.exact, self.synced) = (true, true);
        self.until_index = INDEX_STEP;
        Ok(())
    }

    /// The header at `offset` from here, without moving. `None` at the end of the file, `Some(None)` for other bytes.
    fn peek(&mut self, offset: u32) -> io::Result<Option<Option<Header>>> {
        self.input.seek_relative(offset.into())?;
        let mut head = [0; HEADER_BYTES];
        let mut length = 0;
        while length < head.len() {
            match self.input.read(&mut head[length..])? {
                0 => break,
                got => length += got,
            }
        }
        self.input
            .seek_relative(-(i64::from(offset) + length as i64))?;
        Ok((length >= 4).then(|| Header::parse(&head[..length])))
    }

    /// Moves to the next frame, skipping what is none.
    fn next_header(&mut self) -> io::Result<Option<Header>> {
        loop {
            let Some(header) = self.peek(0)? else {
                return Ok(None);
            };
            if let Some(header) = header {
                let expected = self.synced && header.continues(&self.current);
                if expected
                    || matches!(self.peek(header.length)?, Some(Some(next)) if next.continues(&header))
                {
                    self.synced = true;
                    return Ok(Some(header));
                }
            }
            self.synced = false;
            self.input.seek_relative(1)?;
            self.position += 1;
        }
    }

    fn duration(&self, header: &Header) -> u64 {
        u64::from(header.samples) * u64::from(self.first.rate) / u64::from(header.rate)
    }

    /// Accounts for a frame that was read or skipped.
    fn pass(&mut self, header: &Header) {
        self.current = *header;
        self.clock += self.duration(header);
        self.position += u64::from(header.length);
        self.until_index -= 1;
        if self.until_index == 0 {
            self.until_index = INDEX_STEP;
            if self.exact && self.index.last().is_some_and(|last| last.0 < self.clock) {
                self.index.push((self.clock, self.position));
            }
        }
    }

    pub(super) fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        let Some(header) = self.next_header()? else {
            return Ok(None);
        };
        let mut data = vec![0; header.length as usize];
        match self.input.read_exact(&mut data) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            result => result?,
        }
        let packet = Packet::new(
            0,
            Timestamp::new(self.clock as i64),
            Duration::new(self.duration(&header)),
            data,
        );
        self.pass(&header);
        Ok(Some(packet))
    }

    /// Skips the frames that end before `target`.
    fn walk(&mut self, target: u64) -> io::Result<()> {
        while let Some(header) = self.next_header()? {
            if self.clock + self.duration(&header) > target {
                break;
            }
            self.input.seek_relative(header.length.into())?;
            self.pass(&header);
        }
        Ok(())
    }

    /// Moves to the frame at `target` samples. When that part has not arrived yet it is estimated from the table of the
    /// file or its constant bitrate; without either, everything before it is waited for.
    pub(super) fn seek(&mut self, target: u64, here: &dyn Fn(u64) -> bool) -> io::Result<()> {
        let known = self.index.partition_point(|&(time, _)| time <= target);
        let (time, position) = self.index[known.max(1) - 1];
        let frame = u64::from(self.first.samples);
        let estimate = interpolate(&self.map, target.saturating_sub(2 * frame), |p| p);
        if let Some(estimate) = estimate
            && estimate > position + JUMP_BYTES
            && !here(estimate + JUMP_BYTES)
        {
            self.go_to(0, estimate)?;
            (self.exact, self.synced) = (false, false);
            let header = self.next_header()?;
            let landed = interpolate(&self.map, self.position, |(time, at)| (at, time));
            let same = |bitrate| header.is_some_and(|header| header.bitrate == bitrate);
            if let Some(landed) = landed.filter(|_| self.bitrate.is_none_or(same)) {
                self.clock = (landed + frame / 2) / frame * frame;
                return self.walk(target);
            }
        }
        self.go_to(time, position)?;
        self.walk(target)
    }
}

/// Value at `x` on the line through the points, whose order `axes` may swap.
fn interpolate(
    points: &[(u64, u64)],
    x: u64,
    axes: impl Fn((u64, u64)) -> (u64, u64),
) -> Option<u64> {
    let after = points
        .partition_point(|&point| axes(point).0 <= x)
        .clamp(1, points.len().max(2) - 1);
    let ((x0, y0), (x1, y1)) = (axes(*points.get(after - 1)?), axes(*points.get(after)?));
    let part = (x.saturating_sub(x0)) as f64 / (x1 - x0).max(1) as f64;
    Some(y0 + (part * (y1 - y0) as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// 128 kbit/s and 44.1 kHz; the first frame holds a Xing table for `frames` frames.
    fn mp3(frames: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..=frames {
            out.extend([0xff, 0xfb, 0x90, 0x00]);
            out.extend([0; 413]);
        }
        let mut tag = b"Xing\0\0\0\x07".to_vec();
        tag.extend(frames.to_be_bytes());
        tag.extend((out.len() as u32).to_be_bytes());
        tag.extend((0..100).map(|i| (i * 256 / 100) as u8));
        tag.extend(b"LAME3.100");
        tag.extend([0; 12]);
        tag.extend([0x24, 0x03, 0xe8]); // 576 samples of delay, 1000 of padding
        out[36..36 + tag.len()].copy_from_slice(&tag);
        out
    }

    fn open(data: Vec<u8>) -> io::Result<Option<FrameReader>> {
        let start = find(&mut Cursor::new(data.clone()), true)?;
        start
            .map(|start| FrameReader::open(Box::new(Cursor::new(data)), start, &|_| false))
            .transpose()
    }

    #[test]
    fn reads_headers() {
        let parse = |head: &[u8]| Header::parse(head).map(|h| (h.length, h.samples, h.rate));
        assert_eq!(parse(&[0xff, 0xfb, 0x90, 0]), Some((417, 1152, 44_100)));
        assert_eq!(parse(&[0xff, 0xfb, 0x92, 0]), Some((418, 1152, 44_100)));
        assert_eq!(parse(&[0xff, 0xf3, 0x84, 0]), Some((192, 576, 24_000))); // MPEG 2
        assert_eq!(parse(&[0xff, 0xfd, 0xa4, 0]), Some((576, 1152, 48_000))); // layer II
        assert_eq!(parse(&[0xff, 0xff, 0x94, 0]), Some((288, 384, 48_000))); // layer I
        assert_eq!(parse(&[0xff, 0xfb, 0x00, 0]), None); // free bitrate
        assert_eq!(parse(&[0xff, 0xfb, 0xf0, 0]), None);
        let adts = [0xff, 0xf1, 0x50, 0x80, 0x20, 0x1f, 0xfc];
        assert_eq!(parse(&adts), Some((256, 1024, 44_100)));
        assert_eq!(parse(&adts[..6]), None);
    }

    #[test]
    fn honours_the_table_and_the_gaps() {
        let reader = open(mp3(1000)).unwrap().unwrap();
        assert_eq!(reader.delay, 576 + 529);
        assert_eq!(reader.music, Some(1000 * 1152 - 576 - 1000));
        assert!(reader.gapless);

        let mut tagged = b"ID3\x04\0\0\0\0\x02\0".to_vec(); // 256 bytes
        tagged.extend([0xff; 256]);
        tagged.extend(mp3(10));
        assert_eq!(find(&mut Cursor::new(tagged), false).unwrap(), Some(266));
        assert_eq!(find(&mut Cursor::new(vec![7; 5000]), true).unwrap(), None);
    }

    #[test]
    fn survives_damaged_files() {
        let good = mp3(1000);
        let mut random = 7u32;
        let mut next = |below: usize| {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (random >> 8) as usize % below
        };
        for _ in 0..500 {
            let mut data = good.clone();
            for _ in 0..5 {
                data[next(200)] = next(256) as u8;
            }
            data.truncate(next(good.len()));
            let Ok(Some(mut reader)) = open(data) else {
                continue;
            };
            for _ in 0..5 {
                reader.seek(next(2_000_000) as u64, &|_| false).unwrap();
                reader.next_packet().unwrap();
            }
        }
    }
}
