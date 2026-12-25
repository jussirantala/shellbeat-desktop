//! An open track: finds its format and decoder, seeks, and leaves out what the encoder added around the music.

use super::aac::Aac;
use super::edits::{self, Span};
use super::frames::{self, FrameReader};
use super::opus::{self, Disguised, Head, Opus};
use super::{AudioSource, BackendError};
use crate::stream_cache::StreamReader;
use std::fs::File;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};
use symphonia::core::audio::AudioSpec;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::Error as MediaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::{FORMAT_ID_CAF, FORMAT_ID_ISOMP4, FORMAT_ID_MKV};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase, Timestamp};

/// Decoded and dropped before a seek target: Opus and MP3 need it to settle.
const PREROLL_MS: f64 = 150.0;
/// The band replication of HE-AAC builds on earlier frames for longer.
const AAC_PREROLL_MS: f64 = 600.0;
/// Packets from the start of an AAC track that hold the header of the band replication.
const AAC_HEADER_PACKETS: usize = 4;
// What a file may claim; the resampler and the mixer allocate in proportion.
const MAX_RATE: u32 = 768_000;
const MAX_CHANNELS: usize = 255;

static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry
});

pub(super) struct Chunk<'a> {
    pub(super) samples: &'a [f32],
    pub(super) spec: AudioSpec,
    /// Where the first sample landed after a seek.
    pub(super) start_ms: Option<u64>,
}

enum Demuxer {
    Frames(FrameReader),
    Other(Box<dyn FormatReader>),
}

impl Demuxer {
    fn next_packet(&mut self) -> Result<Option<Packet>, MediaError> {
        match self {
            Self::Frames(reader) => Ok(reader.next_packet()?),
            Self::Other(reader) => reader.next_packet(),
        }
    }
}

enum Decoder {
    Aac(Aac),
    Opus(Opus),
    Other(Box<dyn AudioDecoder>),
}

impl Decoder {
    fn other(params: &AudioCodecParameters) -> Result<Self, BackendError> {
        let decoder = CODECS.make_audio_decoder(params, &AudioDecoderOptions::default());
        Ok(Self::Other(decoder.map_err(|_| BackendError::Media)?))
    }

    fn reset(&mut self) {
        match self {
            // A reset would forget the rarely repeated header of the band replication; the preroll covers the jump.
            Self::Aac(_) => {}
            Self::Opus(decoder) => decoder.reset(),
            Self::Other(decoder) => decoder.reset(),
        }
    }

    fn preroll_ms(&self) -> f64 {
        match self {
            Self::Aac(_) => AAC_PREROLL_MS,
            _ => PREROLL_MS,
        }
    }

    /// Decodes to interleaved samples; `None` for a damaged packet.
    fn decode(&mut self, packet: &Packet, out: &mut Vec<f32>) -> Option<AudioSpec> {
        match self {
            Self::Aac(decoder) => decoder.decode(&packet.data, out),
            Self::Opus(decoder) => {
                let spec = decoder.decode(&packet.data, out)?;
                let trimmed = packet.trim_end.get() as usize * spec.channels().count();
                out.truncate(out.len().saturating_sub(trimmed));
                Some(spec)
            }
            Self::Other(decoder) => {
                let buffer = decoder.decode(packet).ok()?;
                buffer.copy_to_vec_interleaved(out);
                Some(buffer.spec().clone())
            }
        }
    }

    /// Position in ms of the first decoded frame.
    fn start_of(
        &self,
        packet: &Packet,
        base: TimeBase,
        frames: usize,
        frame_ms: f64,
    ) -> Option<f64> {
        let ms = |ts: Timestamp| Some(base.calc_time(ts)?.as_secs_f64() * 1000.0);
        if let Self::Aac(decoder) = self {
            return Some(ms(packet.pts)? - f64::from(decoder.delay) * frame_ms);
        }
        if packet.dur.is_zero() || matches!(self, Self::Opus(_)) {
            return ms(packet.pts);
        }
        // Symphonia's decoders drop frames from the start of a packet without telling: count back from its end.
        let end = packet
            .pts
            .checked_add(packet.trim_start)?
            .checked_add(packet.dur)?;
        Some(ms(end)? - frames as f64 * frame_ms)
    }
}

/// How to decode a track and which part of it is music.
struct Selected {
    id: u32,
    decoder: Decoder,
    time_base: Option<TimeBase>,
    /// `None` when the demuxer already leaves out what is not music.
    span: Option<Span>,
    duration_ms: Option<f64>,
}

pub(super) struct Media {
    demuxer: Demuxer,
    track: Selected,
    /// Drop everything before this position of the track's own time.
    skip_to_ms: Option<f64>,
    /// A seek waits for its first sample.
    seeking: bool,
    decoded_any: bool,
    /// Sample rate and channels that the decoder of a `FrameReader` was made for.
    shape: (u32, u32),
    /// Read ahead to learn whether the packet before it was the last one.
    peeked: Option<Packet>,
    samples: Vec<f32>,
}

impl Media {
    pub(super) fn open(
        source: &AudioSource,
        interrupt: &Arc<AtomicBool>,
    ) -> Result<Self, BackendError> {
        let failed = |_| BackendError::Media;
        let (mut input, name): (Box<dyn MediaSource>, String) = match source {
            AudioSource::LocalFile(path) => {
                let file = File::open(path).map_err(failed)?;
                (Box::new(file), path.to_string_lossy().into_owned())
            }
            AudioSource::Stream {
                job,
                name_hint,
                seekable,
            } => {
                let reader = StreamReader::open(job.clone(), interrupt.clone()).map_err(failed)?;
                let input = StreamInput {
                    seekable: *seekable && reader.size().is_some(),
                    reader,
                };
                (Box::new(input), name_hint.clone())
            }
        };
        let extension = name.rsplit_once('.').map(|(_, extension)| extension);
        let mut spans = Vec::new();
        let mut head = None;
        if input.is_seekable() {
            let named = extension.is_some_and(|extension| {
                ["mp3", "mp2", "mp1", "mpga", "aac", "adts"]
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(extension))
            });
            if let Some(start) = frames::find(&mut *input, named).map_err(failed)? {
                let reader = FrameReader::open(input, start, &|at| is_here(source, at));
                return Self::from_frames(reader.map_err(failed)?);
            }
            // A damaged list only costs the exact start.
            spans = edits::read(&mut *input).unwrap_or_default();
            (input, head) = Disguised::wrap(input).map_err(failed)?;
            input.seek(io::SeekFrom::Start(0)).map_err(failed)?;
        }
        let mut hint = Hint::new();
        if let Some(extension) = extension {
            hint.with_extension(extension);
        }
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                MediaSourceStream::new(input, Default::default()),
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|_| BackendError::Media)?;
        let mut track = select_track(&*format, head)?;
        if format.format_info().format == FORMAT_ID_ISOMP4 {
            select_music(&mut track, &mut *format, &spans);
        }
        track.duration_ms = track.duration_ms.filter(|_| source.seekable());
        Ok(Self::new(Demuxer::Other(format), track, (0, 0)))
    }

    fn new(demuxer: Demuxer, track: Selected, shape: (u32, u32)) -> Self {
        Self {
            demuxer,
            skip_to_ms: track.span.map(|span| span.begin),
            track,
            seeking: false,
            decoded_any: false,
            shape,
            peeked: None,
            samples: Vec::new(),
        }
    }

    fn from_frames(reader: FrameReader) -> Result<Self, BackendError> {
        let ms = |samples: u64| samples as f64 * 1000.0 / f64::from(reader.rate());
        let begin = ms(reader.delay.into());
        let duration_ms = reader.music.map(ms);
        let end = duration_ms
            .filter(|_| reader.gapless)
            .map(|music| begin + music);
        let track = Selected {
            id: 0,
            decoder: frame_decoder(&reader)?,
            time_base: TimeBase::try_from_recip(reader.rate()),
            span: Some(Span { begin, end }),
            duration_ms,
        };
        let shape = reader.shape();
        Ok(Self::new(Demuxer::Frames(reader), track, shape))
    }

    pub(super) fn duration_ms(&self) -> Option<u64> {
        self.track
            .duration_ms
            .map(|ms| ms.round() as u64)
            .filter(|&ms| ms > 0)
    }

    fn begin_ms(&self) -> f64 {
        self.track.span.map_or(0.0, |span| span.begin)
    }

    pub(super) fn seek(
        &mut self,
        ms: u64,
        source: &AudioSource,
        interrupt: &Arc<AtomicBool>,
    ) -> Result<(), BackendError> {
        if matches!(self.track.decoder, Decoder::Aac(_)) && !self.decoded_any {
            for _ in 0..AAC_HEADER_PACKETS {
                match self.demuxer.next_packet() {
                    Ok(Some(packet)) if packet.track_id == self.track.id => {
                        self.track.decoder.decode(&packet, &mut self.samples);
                    }
                    _ => break,
                }
            }
        }
        let target = ms as f64 + self.begin_ms();
        let from = (target - self.track.decoder.preroll_ms()).max(0.0);
        let found = match &mut self.demuxer {
            Demuxer::Frames(reader) => {
                let samples = (from / 1000.0 * f64::from(reader.rate())) as u64;
                reader
                    .seek(samples, &|at| is_here(source, at))
                    .map_err(|_| BackendError::Media)?;
                true
            }
            Demuxer::Other(format) => {
                // An accurate seek can read everything up to the target, which may not be downloaded yet.
                let mode = match source {
                    AudioSource::Stream { job, .. } if !job.file.is_complete() => SeekMode::Coarse,
                    _ => SeekMode::Accurate,
                };
                let time = Time::try_from_nanos_i128((from * 1e6) as i128);
                let to = SeekTo::Time {
                    time: time.ok_or(BackendError::Media)?,
                    track_id: Some(self.track.id),
                };
                format.seek(mode, to).is_ok()
            }
        };
        if found {
            self.track.decoder.reset();
        } else {
            // No usable index: decode from the start up to the target.
            *self = Self::open(source, interrupt)?;
        }
        self.peeked = None;
        self.skip_to_ms = Some(target);
        self.seeking = true;
        Ok(())
    }

    /// The next samples; `None` at the end of the track.
    pub(super) fn decode(&mut self) -> Result<Option<Chunk<'_>>, BackendError> {
        loop {
            let next = match self.peeked.take() {
                Some(packet) => Ok(Some(packet)),
                None => self.demuxer.next_packet(),
            };
            let packet = match next {
                Ok(Some(packet)) => packet,
                Ok(None) => return self.end(),
                Err(MediaError::ResetRequired) => {
                    // A chained stream begins.
                    if let Demuxer::Other(format) = &self.demuxer {
                        self.track = select_track(&**format, None)?;
                        self.skip_to_ms = self.track.span.map(|span| span.begin);
                    }
                    continue;
                }
                Err(MediaError::IoError(error)) if error.kind() != io::ErrorKind::UnexpectedEof => {
                    return Err(BackendError::Media);
                }
                Err(_) => return self.end(), // cut off or followed by junk
            };
            if packet.track_id != self.track.id {
                continue;
            }
            let mut exact = true;
            if let Demuxer::Frames(reader) = &self.demuxer {
                exact = reader.exact;
                if reader.shape() != self.shape {
                    self.shape = reader.shape();
                    self.track.decoder = frame_decoder(reader)?;
                }
            }
            let Some(spec) = self.track.decoder.decode(&packet, &mut self.samples) else {
                continue; // the next one may be fine
            };
            let channels = spec.channels().count();
            if self.samples.is_empty() {
                continue;
            }
            if !(1..=MAX_RATE).contains(&spec.rate()) || !(1..=MAX_CHANNELS).contains(&channels) {
                return Err(BackendError::Media);
            }
            self.decoded_any = true;
            let mut frames = self.samples.len() / channels;
            let frame_ms = 1000.0 / f64::from(spec.rate());
            let decoder = &self.track.decoder;
            let start = self
                .track
                .time_base
                .and_then(|base| decoder.start_of(&packet, base, frames, frame_ms));
            let frames_until = |to: f64| ((to - start.unwrap_or(to)) / frame_ms).round().max(0.0);
            let mut end = self.track.span.and_then(|span| span.end);
            // Without a length in the header, a shorter last packet tells where the music ends.
            if end.is_none() && !matches!(self.track.decoder, Decoder::Other(_)) {
                let time = |ts| Some(self.track.time_base?.calc_time(ts)?.as_secs_f64() * 1000.0);
                let packet_end = packet.pts.checked_add(packet.dur).and_then(time);
                let decoded_end = start.map(|start| start + frames as f64 * frame_ms);
                if packet_end < decoded_end.map(|end| end - 1.0) && !packet.dur.is_zero() {
                    self.peeked = self.demuxer.next_packet().unwrap_or(None);
                    end = packet_end.filter(|_| self.peeked.is_none());
                }
            }
            // An estimated position is not worth cutting off music for.
            if let Some(end) = end.filter(|_| exact && start.is_some()) {
                frames = frames.min(frames_until(end) as usize);
                if frames == 0 {
                    return self.end();
                }
            }
            let mut skip = 0;
            let mut start_ms = None;
            if let Some(target) = self.skip_to_ms {
                skip = frames_until(target) as usize;
                if skip >= frames {
                    continue;
                }
                self.skip_to_ms = None;
                if std::mem::take(&mut self.seeking) {
                    let landed = start.unwrap_or(target).max(target) - self.begin_ms();
                    start_ms = Some(landed.round() as u64);
                }
            }
            return Ok(Some(Chunk {
                samples: &self.samples[skip * channels..frames * channels],
                spec,
                start_ms,
            }));
        }
    }

    fn end(&self) -> Result<Option<Chunk<'_>>, BackendError> {
        (self.decoded_any || self.seeking)
            .then_some(None)
            .ok_or(BackendError::Media)
    }
}

/// Whether everything before a position of the file can be read without waiting.
fn is_here(source: &AudioSource, at: u64) -> bool {
    match source {
        AudioSource::LocalFile(_) => true,
        AudioSource::Stream { job, .. } => job.file.has_start(at),
    }
}

fn frame_decoder(reader: &FrameReader) -> Result<Decoder, BackendError> {
    if reader.codec() == CODEC_ID_AAC {
        return Aac::new(None).map(Decoder::Aac).ok_or(BackendError::Media);
    }
    let mut params = AudioCodecParameters::new();
    params.for_codec(reader.codec());
    Decoder::other(&params)
}

/// `head` replaces the Opus header of a disguised stream.
fn select_track(format: &dyn FormatReader, head: Option<Head>) -> Result<Selected, BackendError> {
    let track = format
        .default_track(TrackType::Audio)
        .ok_or(BackendError::Media)?;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or(BackendError::Media)?;
    let container = format.format_info().format;
    let duration = track
        .time_base
        .zip(track.duration)
        .and_then(|(base, duration)| base.calc_duration(duration));
    let mut duration_ms = duration.map(|time| time.as_secs_f64() * 1000.0);
    // These count time from the first sample of the music and give what comes before it negative times.
    let signed_time = container == FORMAT_ID_MKV || container == FORMAT_ID_CAF;
    let mut span = None;
    let decoder = match params.codec {
        CODEC_ID_AAC => {
            span = signed_time.then(Span::default);
            let config = match &params.extra_data {
                Some(config) => Some(config.to_vec()),
                None => plain_aac_config(params),
            };
            config
                .and_then(|config| Aac::new(Some(&config)))
                .map(Decoder::Aac)
        }
        CODEC_ID_OPUS => {
            let head = head.or_else(|| match &params.extra_data {
                Some(data) => Head::parse(data, container == FORMAT_ID_ISOMP4),
                None => Head::stereo(params.channels.as_ref()?.count()),
            });
            let head = head.ok_or(BackendError::Media)?;
            let mut begin = 0.0;
            if !signed_time {
                begin = f64::from(head.pre_skip) * 1000.0 / f64::from(opus::RATE);
                duration_ms = duration_ms.map(|ms| ms - begin);
            }
            span = Some(Span { begin, end: None });
            let decoder = Opus::new(&head).ok_or(BackendError::Media)?;
            Some(Decoder::Opus(decoder))
        }
        _ => None,
    };
    Ok(Selected {
        id: track.id,
        decoder: match decoder {
            Some(decoder) => decoder,
            None => Decoder::other(params)?,
        },
        time_base: track.time_base,
        span,
        duration_ms,
    })
}

/// AudioSpecificConfig of AAC-LC, for Matroska files that name only rate and channels.
fn plain_aac_config(params: &AudioCodecParameters) -> Option<Vec<u8>> {
    let rate = params.sample_rate?;
    let channels = u8::try_from(params.channels.as_ref()?.count()).ok()?;
    let index = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8000, 7350,
    ]
    .iter()
    .position(|&known| known == rate)? as u8;
    let configuration = match channels {
        1..=6 => channels,
        8 => 7,
        _ => return None,
    };
    Some(vec![2 << 3 | index >> 1, index << 7 | configuration << 3])
}

/// Applies the edit list or iTunes tag of an MP4 track.
fn select_music(track: &mut Selected, format: &mut dyn FormatReader, edits: &[(u32, Span)]) {
    // Symphonia's duration is that of all samples; for Opus the pre-skip was taken off.
    let whole_ms = track
        .duration_ms
        .map(|ms| ms + track.span.map_or(0.0, |span| span.begin));
    let mut metadata = format.metadata();
    metadata.skip_to_latest();
    let itunes = metadata
        .current()
        .zip(whole_ms.filter(|_| matches!(track.decoder, Decoder::Aac(_))))
        .and_then(|(tags, whole_ms)| edits::itunes(tags, whole_ms));
    // Edit lists may count in whole ms, the samples exactly.
    let edit = edits
        .iter()
        .find(|(id, _)| *id == track.id)
        .map(|(_, edit)| Span {
            end: edit.end.map(|end| match whole_ms {
                Some(whole_ms) if end > whole_ms - 1.0 => whole_ms,
                _ => end,
            }),
            ..*edit
        });
    let Some(span) = itunes.or(edit) else {
        return;
    };
    track.duration_ms = span
        .end
        .or(whole_ms)
        .map(|end| end - span.begin)
        .or(track.duration_ms);
    track.span = Some(span);
}

struct StreamInput {
    reader: StreamReader,
    seekable: bool,
}

impl io::Read for StreamInput {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buffer)
    }
}

impl io::Seek for StreamInput {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.reader.seek(to)
    }
}

impl MediaSource for StreamInput {
    fn is_seekable(&self) -> bool {
        self.seekable
    }
    fn byte_len(&self) -> Option<u64> {
        self.reader.size()
    }
}
