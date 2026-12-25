//! Opus through libopus, with every channel mapping family it can decode: mono and stereo (0), surround (1),
//! ambisonics (2 and 3, RFC 8486) and channels without a meaning (255).

use opusic_sys as sys;
use std::io::{self, Read, Seek, SeekFrom};
use symphonia::core::audio::{AudioSpec, ChannelLabel, Channels, Position};
use symphonia::core::checksum::Crc32;
use symphonia::core::io::{MediaSource, Monitor};

pub(super) const RATE: u32 = 48_000;
/// The longest packet is 120 ms.
const MAX_FRAMES: usize = RATE as usize * 120 / 1000;

/// Identification header of a stream (RFC 7845).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Head {
    channels: u8,
    pub(super) pre_skip: u16,
    /// Q7.8 dB that the decoder has to apply.
    gain: i16,
    family: u8,
    streams: u8,
    coupled: u8,
    /// Channel mapping, or the demixing matrix of family 3.
    table: Vec<u8>,
}

impl Head {
    /// MP4 stores the same fields as Ogg, but big-endian.
    pub(super) fn parse(data: &[u8], big_endian: bool) -> Option<Self> {
        let data = data.strip_prefix(b"OpusHead")?;
        let field = |at: usize| {
            let bytes = [*data.get(at)?, *data.get(at + 1)?];
            Some(if big_endian {
                u16::from_be_bytes(bytes)
            } else {
                u16::from_le_bytes(bytes)
            })
        };
        let (channels, family) = (*data.get(1)?, *data.get(10)?);
        let (streams, coupled, table) = match family {
            0 if (1..=2).contains(&channels) => (1, channels - 1, vec![0, 1]),
            0 => return None,
            _ => (*data.get(11)?, *data.get(12)?, data[13..].to_vec()),
        };
        let table_length = match family {
            3 => 2 * usize::from(channels) * (usize::from(streams) + usize::from(coupled)),
            _ => channels.into(),
        };
        Some(Self {
            channels,
            pre_skip: field(2)?,
            gain: field(8)? as i16,
            family,
            streams,
            coupled,
            table: table.get(..table_length)?.to_vec(),
        })
    }

    pub(super) fn stereo(channels: usize) -> Option<Self> {
        let mut head = b"OpusHead\x01\x00\0\0\0\0\0\0\0\0\0".to_vec();
        head[9] = u8::try_from(channels).ok()?;
        Self::parse(&head, false)
    }

    /// The meaning of every channel, and which one of the stream it is.
    fn layout(&self) -> Option<(Channels, Vec<usize>)> {
        use Position as P;
        let (front, rear) = (
            [P::FRONT_LEFT, P::FRONT_CENTER, P::FRONT_RIGHT],
            [P::REAR_LEFT, P::REAR_RIGHT],
        );
        let sides = [P::SIDE_LEFT, P::SIDE_RIGHT];
        let count = usize::from(self.channels);
        let speakers: Vec<Position> = match (self.family, count) {
            (0 | 1, 1) => vec![P::FRONT_CENTER],
            (0 | 1, 2) => vec![P::FRONT_LEFT, P::FRONT_RIGHT],
            (1, 3) => front.to_vec(),
            (1, 4) => [&[P::FRONT_LEFT, P::FRONT_RIGHT][..], &rear].concat(),
            (1, 5) => [&front[..], &rear].concat(),
            (1, 6) => [&front[..], &rear, &[P::LFE1]].concat(),
            (1, 7) => [&front[..], &sides, &[P::REAR_CENTER, P::LFE1]].concat(),
            (1, 8) => [&front[..], &sides, &rear, &[P::LFE1]].concat(),
            (2 | 3, _) => {
                // (order + 1)² ambisonic channels, then perhaps a plain stereo pair.
                let ambisonic = count.isqrt().pow(2);
                let labels = (0..ambisonic).map(|i| ChannelLabel::Ambisonic(i as u16));
                let pair = match count - ambisonic {
                    0 => &[][..],
                    2 => &[P::FRONT_LEFT, P::FRONT_RIGHT],
                    _ => return None,
                };
                let pair = pair.iter().map(|&p| ChannelLabel::Positioned(p));
                let labels: Vec<ChannelLabel> = labels.chain(pair).collect();
                return Some((Channels::Custom(labels.into()), (0..count).collect()));
            }
            (255, 1..) => return Some((Channels::Discrete(count as u16), (0..count).collect())),
            _ => return None,
        };
        let mut order: Vec<usize> = (0..count).collect();
        order.sort_by_key(|&i| speakers[i].bits());
        Some((Channels::Positioned(speakers.into_iter().collect()), order))
    }
}

enum Handle {
    Streams(*mut sys::OpusMSDecoder),
    Projection(*mut sys::OpusProjectionDecoder),
}

pub(super) struct Opus {
    handle: Handle,
    spec: AudioSpec,
    channels: usize,
}

// The handle is only used through &mut self.
unsafe impl Send for Opus {}

impl Drop for Opus {
    fn drop(&mut self) {
        match self.handle {
            Handle::Streams(decoder) => unsafe { sys::opus_multistream_decoder_destroy(decoder) },
            Handle::Projection(decoder) => unsafe { sys::opus_projection_decoder_destroy(decoder) },
        }
    }
}

impl Opus {
    pub(super) fn new(head: &Head) -> Option<Self> {
        let (layout, order) = head.layout()?;
        let (rate, channels) = (RATE as i32, i32::from(head.channels));
        let (streams, coupled) = (i32::from(head.streams), i32::from(head.coupled));
        let gain = i32::from(head.gain);
        // libopus checks the numbers against each other and returns null when they do not fit.
        let handle = if head.family == 3 {
            let mut matrix = head.table.clone();
            let decoder = unsafe {
                sys::opus_projection_decoder_create(
                    rate,
                    channels,
                    streams,
                    coupled,
                    matrix.as_mut_ptr(),
                    matrix.len() as i32,
                    &mut 0,
                )
            };
            if decoder.is_null() {
                return None;
            }
            unsafe { sys::opus_projection_decoder_ctl(decoder, sys::OPUS_SET_GAIN_REQUEST, gain) };
            Handle::Projection(decoder)
        } else {
            let mapping: Vec<u8> = order.iter().map(|&i| head.table[i]).collect();
            let decoder = unsafe {
                sys::opus_multistream_decoder_create(
                    rate,
                    channels,
                    streams,
                    coupled,
                    mapping.as_ptr(),
                    &mut 0,
                )
            };
            if decoder.is_null() {
                return None;
            }
            unsafe { sys::opus_multistream_decoder_ctl(decoder, sys::OPUS_SET_GAIN_REQUEST, gain) };
            Handle::Streams(decoder)
        };
        Some(Self {
            handle,
            spec: AudioSpec::new(RATE, layout),
            channels: head.channels.into(),
        })
    }

    pub(super) fn reset(&mut self) {
        match self.handle {
            Handle::Streams(decoder) => unsafe {
                sys::opus_multistream_decoder_ctl(decoder, sys::OPUS_RESET_STATE)
            },
            Handle::Projection(decoder) => unsafe {
                sys::opus_projection_decoder_ctl(decoder, sys::OPUS_RESET_STATE)
            },
        };
    }

    /// Decodes one packet to interleaved samples; `None` when it is damaged.
    pub(super) fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Option<AudioSpec> {
        out.resize(MAX_FRAMES * self.channels, 0.0);
        let length = i32::try_from(packet.len()).ok().filter(|&n| n > 0)?;
        let (data, pcm, room) = (packet.as_ptr(), out.as_mut_ptr(), MAX_FRAMES as i32);
        let frames = match self.handle {
            Handle::Streams(decoder) => unsafe {
                sys::opus_multistream_decode_float(decoder, data, length, pcm, room, 0)
            },
            Handle::Projection(decoder) => unsafe {
                sys::opus_projection_decode_float(decoder, data, length, pcm, room, 0)
            },
        };
        out.truncate(usize::try_from(frames).ok()? * self.channels);
        Some(self.spec.clone())
    }
}

/// Symphonia's Ogg reader refuses the channel mapping families above 1. This shows it a stereo stream in their place.
pub(super) struct Disguised {
    input: Box<dyn MediaSource>,
    page: Vec<u8>,
    position: u64,
}

impl Disguised {
    /// Returns the input, disguised when needed, and then also its real header.
    pub(super) fn wrap(
        mut input: Box<dyn MediaSource>,
    ) -> io::Result<(Box<dyn MediaSource>, Option<Head>)> {
        input.seek(SeekFrom::Start(0))?;
        let mut page = Vec::new();
        input.by_ref().take(27).read_to_end(&mut page)?;
        let segments = match page.get(..27) {
            Some(start) if start.starts_with(b"OggS") => start[26],
            _ => return Ok((input, None)),
        };
        input
            .by_ref()
            .take(segments.into())
            .read_to_end(&mut page)?;
        let body = page.len();
        let length = page[27..].iter().map(|&n| u64::from(n)).sum();
        input.by_ref().take(length).read_to_end(&mut page)?;
        let head = Head::parse(&page[body..], false).filter(|head| head.family > 1);
        if head.is_none() {
            return Ok((input, None));
        }
        page[body + 9] = 2;
        page[body + 18] = 0;
        page[22..26].fill(0);
        let mut crc = Crc32::new(0);
        crc.process_buf_bytes(&page);
        page[22..26].copy_from_slice(&crc.crc().to_le_bytes());
        let disguised = Self {
            input,
            page,
            position: 0,
        };
        Ok((Box::new(disguised), head))
    }
}

impl Read for Disguised {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let got = match self.page.get(self.position as usize..) {
            Some(mut page) if !page.is_empty() => page.read(buffer)?,
            _ => {
                self.input.seek(SeekFrom::Start(self.position))?;
                self.input.read(buffer)?
            }
        };
        self.position += got as u64;
        Ok(got)
    }
}

impl Seek for Disguised {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.position = match to {
            SeekFrom::Current(by) => self
                .position
                .checked_add_signed(by)
                .ok_or(io::ErrorKind::InvalidInput)?,
            to => self.input.seek(to)?,
        };
        Ok(self.position)
    }
}

impl MediaSource for Disguised {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        self.input.byte_len()
    }
}
