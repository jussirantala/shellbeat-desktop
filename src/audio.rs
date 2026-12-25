//! Decodes a track on its own thread into a short buffer that the sound card's callback empties.

use crate::playback::{AudioBackend, BackendError, BackendStatus};
use crate::stream_cache::{StreamJob, StreamReader};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler, WindowFunction};
use std::collections::VecDeque;
use std::fs::File;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;
use symphonia::core::audio::{AudioSpec, Channels, Position};
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::Error as MediaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::FORMAT_ID_OGG;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase, Timestamp};

const BUFFER_MS: usize = 500;
/// Buffered before the sound starts, so that a slow start does not stutter.
const PRIME_MS: usize = 100;
/// Decoded and dropped before a seek target: Opus and MP3 need it to settle.
const PREROLL_MS: u64 = 150;
/// How often the decoder looks for room in the buffer; the sound card's callback never wakes it.
const REFILL: Duration = Duration::from_millis(20);
// What a file may claim; the resampler and the mixer allocate in proportion.
const MAX_RATE: u32 = 768_000;
const MAX_CHANNELS: usize = 64;

static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry.register_audio_decoder::<symphonia_adapter_libopus::OpusDecoder>();
    registry
});

#[derive(Clone)]
pub enum AudioSource {
    LocalFile(PathBuf),
    Stream {
        job: Arc<StreamJob>,
        /// File name of the track; its extension helps to recognise the format.
        name_hint: String,
        /// False for a Data saver transcode: its size is unknown and seeking needs a new stream.
        seekable: bool,
    },
}

impl AudioSource {
    fn seekable(&self) -> bool {
        !matches!(
            self,
            Self::Stream {
                seekable: false,
                ..
            }
        )
    }
}

// ---- output

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputFormat {
    pub rate: u32,
    pub channels: usize,
}

impl OutputFormat {
    fn samples(self, ms: usize) -> usize {
        self.rate as usize * ms / 1000 * self.channels
    }
}

/// The sound card, or a stand-in for tests.
pub trait OutputDevice: Send + Sync {
    /// Opens a stopped stream that calls `feed.fill()` for every block once it runs.
    fn open(&self, feed: Feed) -> Option<(OutputFormat, Box<dyn OutputStream>)>;
}

pub trait OutputStream {
    /// Starts or stops the stream; false when the device is gone.
    fn run(&mut self, on: bool) -> bool;
}

struct DefaultDevice;

impl OutputDevice for DefaultDevice {
    fn open(&self, feed: Feed) -> Option<(OutputFormat, Box<dyn OutputStream>)> {
        let device = cpal::default_host().default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let config = supported.config();
        let stream = match supported.sample_format() {
            cpal::SampleFormat::I16 => open_stream::<i16>(&device, config, feed),
            cpal::SampleFormat::I32 => open_stream::<i32>(&device, config, feed),
            _ => open_stream::<f32>(&device, config, feed),
        };
        let format = OutputFormat {
            rate: supported.sample_rate(),
            channels: supported.channels().into(),
        };
        Some((format, Box::new(stream.ok()?)))
    }
}

fn open_stream<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    feed: Feed,
) -> Result<cpal::Stream, cpal::Error> {
    let on_error = feed.clone();
    let mut block = Vec::new();
    device.build_output_stream(
        config,
        move |out: &mut [T], info: &cpal::OutputCallbackInfo| {
            let time = info.timestamp();
            let latency = time.playback.saturating_duration_since(time.callback);
            block.resize(out.len(), 0.0);
            feed.fill(&mut block, latency);
            for (out, &sample) in out.iter_mut().zip(&block) {
                *out = T::from_sample(sample);
            }
        },
        move |error: cpal::Error| match error.kind() {
            // The stream plays on; after DeviceChanged on the new default device.
            cpal::ErrorKind::Xrun
            | cpal::ErrorKind::RealtimeDenied
            | cpal::ErrorKind::DeviceChanged => {}
            _ => on_error.device_lost(),
        },
        None,
    )
}

impl OutputStream for cpal::Stream {
    fn run(&mut self, on: bool) -> bool {
        if on { self.play() } else { self.pause() }.is_ok()
    }
}

/// The output's end of the buffer.
#[derive(Clone)]
pub struct Feed(Arc<Shared>);

impl Feed {
    /// Writes the next interleaved samples, or silence. `latency` is the time until the first one is heard.
    pub fn fill(&self, out: &mut [f32], latency: Duration) {
        out.fill(0.0);
        let mut guard = self.0.lock();
        let p = &mut *guard;
        let Some(format) = p.format else { return };
        if !p.playing || p.ended || p.stop || p.error.is_some() {
            return;
        }
        p.primed |= p.ready();
        let mut written = 0;
        if p.primed {
            for (out, sample) in out.iter_mut().zip(p.samples.iter()) {
                *out = sample * p.volume;
                written += 1;
            }
            p.samples.drain(..written);
            p.primed = p.eof || written == out.len();
        }
        let frames = |samples: usize| (samples / format.channels) as u64;
        if written > 0 {
            p.played += frames(written);
            p.silent = 0;
        }
        p.silent += frames(out.len() - written);
        // Frames between the end of this block and the one being heard right now.
        let ahead = (latency.as_secs_f64() * f64::from(format.rate)) as u64 + frames(out.len());
        let unheard = ahead.saturating_sub(p.silent);
        p.heard = p.heard.max(p.played.saturating_sub(unheard));
        p.ended = p.eof && p.samples.is_empty() && unheard == 0;
    }

    /// The device disappeared or its format changed; the track has to be loaded again.
    pub fn device_lost(&self) {
        self.0.fail(BackendError::Resource);
    }
}

// ---- state shared by the player, the decode thread and the output callback

struct Shared {
    playback: Mutex<Playback>,
    /// Wakes the decode thread.
    command: Condvar,
    /// Ends a read that waits for the network; set together with `stop` or `seek_to`.
    interrupt: Arc<AtomicBool>,
}

struct Playback {
    format: Option<OutputFormat>,
    samples: VecDeque<f32>,
    playing: bool,
    volume: f32,
    /// Not ready to play yet since the load or the last seek.
    loading: bool,
    /// Enough is buffered to play; false again after the buffer ran empty.
    primed: bool,
    /// Everything is decoded.
    eof: bool,
    /// Everything was heard.
    ended: bool,
    error: Option<BackendError>,
    stop: bool,
    seek_to: Option<u64>,
    /// Track position of the first frame after the load or seek.
    base_ms: u64,
    /// Frames since `base_ms`: handed to the device, and heard.
    played: u64,
    heard: u64,
    /// Silent frames written since the last played one.
    silent: u64,
    duration_ms: Option<u64>,
}

impl Playback {
    /// Enough is buffered to start or resume.
    fn ready(&self) -> bool {
        let prime = |format: OutputFormat| format.samples(PRIME_MS);
        self.eof
            || self
                .format
                .is_some_and(|format| self.samples.len() >= prime(format))
    }
}

enum Task {
    Stop,
    Seek(u64),
    Decode,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Playback> {
        self.playback.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail(&self, error: BackendError) {
        self.lock().error.get_or_insert(error);
        self.command.notify_all();
    }

    fn seek(&self, ms: u64) {
        let mut p = self.lock();
        p.samples.clear();
        (p.loading, p.primed, p.eof, p.ended) = (true, false, false, false);
        (p.base_ms, p.played, p.heard, p.silent) = (ms, 0, 0, 0);
        p.seek_to = Some(ms);
        self.interrupt.store(true, Ordering::SeqCst);
        self.command.notify_all();
    }

    fn stop(&self) {
        self.lock().stop = true;
        self.interrupt.store(true, Ordering::SeqCst);
        self.command.notify_all();
    }

    /// Runs or pauses the output as needed and waits until there is something to do. The output is only paused while
    /// this thread has nothing to read, so that play() never waits for the network. It is started and stopped
    /// without the lock, which its callback takes.
    fn next_task(&self, output: &mut Option<Output>) -> Result<Task, BackendError> {
        let mut p = self.lock();
        loop {
            if p.stop || p.error.is_some() {
                return Ok(Task::Stop);
            }
            if let Some(ms) = p.seek_to.take() {
                self.interrupt.store(false, Ordering::SeqCst);
                return Ok(Task::Seek(ms));
            }
            let capacity = p
                .format
                .map_or(usize::MAX, |format| format.samples(BUFFER_MS));
            let room = !p.eof && p.samples.len() < capacity;
            let idle = !p.playing || p.ended;
            if let Some(output) = output {
                let run = if idle { output.running && room } else { true };
                if run != output.running {
                    drop(p);
                    if !output.stream.run(run) && run {
                        return Err(BackendError::Resource);
                    }
                    output.running = run;
                    p = self.lock();
                    continue;
                }
            }
            if room {
                return Ok(Task::Decode);
            }
            p = if idle {
                self.command.wait(p).unwrap_or_else(PoisonError::into_inner)
            } else {
                let wait = self.command.wait_timeout(p, REFILL);
                wait.unwrap_or_else(PoisonError::into_inner).0
            };
        }
    }

    /// Adds decoded samples unless a command made them stale. `start_ms` is where the first one landed after a seek.
    fn push(&self, samples: &[f32], start_ms: Option<u64>, eof: bool) {
        let mut p = self.lock();
        if p.stop || p.seek_to.is_some() {
            return;
        }
        if let Some(ms) = start_ms {
            p.base_ms = ms;
        }
        p.samples.extend(samples);
        p.eof = eof;
        p.loading &= !p.ready();
        p.ended = eof && p.format.is_none(); // nothing to hear, so no output will report it
    }
}

// ---- decode thread

struct Output {
    format: OutputFormat,
    stream: Box<dyn OutputStream>,
    running: bool,
}

fn decode_thread(
    shared: &Arc<Shared>,
    source: &AudioSource,
    start_ms: u64,
    device: &dyn OutputDevice,
) -> Result<(), BackendError> {
    let mut target = (source.seekable() && start_ms > 0).then_some(start_ms);
    let mut output: Option<Output> = None;
    let mut media: Option<Media> = None;
    let mut mixer: Option<Mixer> = None;
    let mut mixed = Vec::new();
    loop {
        match shared.next_task(&mut output)? {
            Task::Stop => return Ok(()),
            Task::Seek(ms) => {
                target = Some(ms);
                mixer = None;
            }
            Task::Decode => {}
        }
        let decoded = decode_step(shared, source, &mut target, &mut media);
        if shared.interrupt.load(Ordering::SeqCst) {
            // A command is pending. The demuxer may have stopped anywhere, so it is only kept after a clean read.
            if decoded.is_err() {
                media = None;
            }
            continue;
        }
        let Some(chunk) = decoded? else {
            media = None; // the MP4 demuxer cannot seek back from the end
            mixed.clear();
            if let Some(mixer) = &mut mixer {
                mixer.finish(&mut mixed)?;
            }
            shared.push(&mixed, None, true);
            continue;
        };
        let format = match &output {
            Some(output) => output.format,
            None => {
                let opened = device.open(Feed(shared.clone()));
                let (format, stream) = opened.ok_or(BackendError::Resource)?;
                if format.rate == 0 || format.channels == 0 {
                    return Err(BackendError::Resource);
                }
                output = Some(Output {
                    format,
                    stream,
                    running: false,
                });
                shared.lock().format = Some(format);
                format
            }
        };
        mixed.clear();
        if let Some(mut old) = mixer.take_if(|mixer| mixer.input != chunk.spec) {
            old.finish(&mut mixed)?;
        }
        let mixer = match &mut mixer {
            Some(mixer) => mixer,
            None => mixer.insert(Mixer::new(chunk.spec, format)?),
        };
        mixer.push(chunk.samples, &mut mixed)?;
        shared.push(&mixed, chunk.start_ms, false);
    }
}

/// Opens or seeks when needed and decodes the next samples; `None` at the end of the track.
fn decode_step<'a>(
    shared: &Shared,
    source: &AudioSource,
    target: &mut Option<u64>,
    media: &'a mut Option<Media>,
) -> Result<Option<Chunk<'a>>, BackendError> {
    let media = match media {
        Some(media) => media,
        None => {
            let opened = Media::open(source, &shared.interrupt)?;
            shared.lock().duration_ms = opened.duration_ms;
            media.insert(opened)
        }
    };
    if let Some(ms) = *target {
        if media.duration_ms.is_some_and(|duration| ms >= duration) {
            *target = None;
            return Ok(None);
        }
        media.seek(ms, source, &shared.interrupt)?;
        *target = None;
    }
    media.decode()
}

struct Chunk<'a> {
    samples: &'a [f32],
    spec: AudioSpec,
    start_ms: Option<u64>,
}

struct Media {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    /// Encoder delay that the container counts as playing time.
    delay_ms: f64,
    duration_ms: Option<u64>,
    /// After a seek: drop everything before this position.
    skip_to_ms: Option<f64>,
    decoded_any: bool,
    samples: Vec<f32>,
}

impl Media {
    fn open(source: &AudioSource, interrupt: &Arc<AtomicBool>) -> Result<Self, BackendError> {
        let failed = |_| BackendError::Media;
        let (input, name): (Box<dyn MediaSource>, String) = match source {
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
        let mut hint = Hint::new();
        if let Some((_, extension)) = name.rsplit_once('.') {
            hint.with_extension(extension);
        }
        let stream = MediaSourceStream::new(input, Default::default());
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|_| BackendError::Media)?;
        let track = select_track(&*format)?;
        Ok(Self {
            format,
            decoder: track.decoder,
            track_id: track.id,
            time_base: track.time_base,
            delay_ms: track.delay_ms,
            duration_ms: track.duration_ms.filter(|_| source.seekable()),
            skip_to_ms: None,
            decoded_any: false,
            samples: Vec::new(),
        })
    }

    fn seek(
        &mut self,
        ms: u64,
        source: &AudioSource,
        interrupt: &Arc<AtomicBool>,
    ) -> Result<(), BackendError> {
        // An accurate seek can read everything up to the target, which may not be downloaded yet.
        let mode = match source {
            AudioSource::Stream { job, .. } if !job.file.is_complete() => SeekMode::Coarse,
            _ => SeekMode::Accurate,
        };
        let nanos = (ms.saturating_sub(PREROLL_MS) as f64 + self.delay_ms) * 1e6;
        let to = SeekTo::Time {
            time: Time::try_from_nanos_i128(nanos as i128).ok_or(BackendError::Media)?,
            track_id: Some(self.track_id),
        };
        if self.format.seek(mode, to).is_ok() {
            self.decoder.reset();
        } else {
            // No usable index: decode from the start up to the target.
            *self = Self::open(source, interrupt)?;
        }
        self.skip_to_ms = Some(ms as f64);
        Ok(())
    }

    fn decode(&mut self) -> Result<Option<Chunk<'_>>, BackendError> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return self.end(),
                Err(MediaError::ResetRequired) => {
                    let track = select_track(&*self.format)?; // a chained stream begins
                    (self.decoder, self.track_id) = (track.decoder, track.id);
                    (self.time_base, self.delay_ms) = (track.time_base, track.delay_ms);
                    continue;
                }
                Err(MediaError::IoError(error))
                    if error.kind() != std::io::ErrorKind::UnexpectedEof =>
                {
                    return Err(BackendError::Media);
                }
                Err(_) => return self.end(), // cut off or followed by junk
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let Ok(buffer) = self.decoder.decode(&packet) else {
                continue; // a damaged packet; the next one may be fine
            };
            let spec = buffer.spec().clone();
            let frames = buffer.frames();
            if frames == 0 {
                continue;
            }
            let channels = spec.channels().count();
            if !(1..=MAX_RATE).contains(&spec.rate()) || !(1..=MAX_CHANNELS).contains(&channels) {
                return Err(BackendError::Media);
            }
            buffer.copy_to_vec_interleaved(&mut self.samples);
            self.decoded_any = true;
            let mut skip = 0;
            let mut start_ms = None;
            if let Some(target) = self.skip_to_ms {
                let frame_ms = 1000.0 / f64::from(spec.rate());
                let start = self
                    .time_base
                    .and_then(|base| start_of(&packet, base, frames as f64 * frame_ms))
                    .map_or(target, |start| start - self.delay_ms);
                let before = ((target - start) / frame_ms).round();
                if before >= frames as f64 {
                    continue;
                }
                skip = before.max(0.0) as usize;
                start_ms = Some(start.max(target) as u64);
                self.skip_to_ms = None;
            }
            return Ok(Some(Chunk {
                samples: &self.samples[skip * channels..],
                spec,
                start_ms,
            }));
        }
    }

    fn end(&self) -> Result<Option<Chunk<'_>>, BackendError> {
        (self.decoded_any || self.skip_to_ms.is_some())
            .then_some(None)
            .ok_or(BackendError::Media)
    }
}

/// Position of a packet's first decoded frame. Decoders drop frames from the start of a packet without telling, so it
/// is counted back from the packet's end.
fn start_of(packet: &Packet, base: TimeBase, decoded_ms: f64) -> Option<f64> {
    let ms = |ts: Timestamp| Some(base.calc_time(ts)?.as_secs_f64() * 1000.0);
    if packet.dur.is_zero() {
        return ms(packet.pts);
    }
    let end = packet
        .pts
        .checked_add(packet.trim_start)?
        .checked_add(packet.dur)?;
    Some(ms(end)? - decoded_ms)
}

struct SelectedTrack {
    id: u32,
    decoder: Box<dyn AudioDecoder>,
    time_base: Option<TimeBase>,
    delay_ms: f64,
    duration_ms: Option<u64>,
}

fn select_track(format: &dyn FormatReader) -> Result<SelectedTrack, BackendError> {
    let track = format
        .default_track(TrackType::Audio)
        .ok_or(BackendError::Media)?;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio());
    let params = params.ok_or(BackendError::Media)?;
    let decoder = CODECS
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|_| BackendError::Media)?;
    let ogg_opus = params.codec == CODEC_ID_OPUS && format.format_info().format == FORMAT_ID_OGG;
    let delay = track.delay.filter(|_| ogg_opus).unwrap_or(0);
    let delay_ms = f64::from(delay) / 48.0;
    let duration = track
        .time_base
        .zip(track.duration)
        .and_then(|(base, duration)| base.calc_duration(duration));
    Ok(SelectedTrack {
        id: track.id,
        decoder,
        time_base: track.time_base,
        delay_ms,
        duration_ms: duration
            .map(|time| (time.as_secs_f64() * 1000.0 - delay_ms) as u64)
            .filter(|&ms| ms > 0),
    })
}

struct StreamInput {
    reader: StreamReader,
    seekable: bool,
}

impl std::io::Read for StreamInput {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buffer)
    }
}

impl std::io::Seek for StreamInput {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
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

// ---- channel mapping and resampling

/// Turns decoded samples into the device's channels and rate.
struct Mixer {
    input: AudioSpec,
    channels: usize,
    /// One row per input channel with its gain for every device channel.
    gains: Vec<Vec<f32>>,
    resampler: Option<RateConverter>,
}

impl Mixer {
    fn new(input: AudioSpec, output: OutputFormat) -> Result<Self, BackendError> {
        let resampler = (input.rate() != output.rate)
            .then(|| RateConverter::new(input.rate(), output))
            .transpose()?;
        Ok(Self {
            gains: gains(input.channels(), output.channels),
            channels: output.channels,
            input,
            resampler,
        })
    }

    fn push(&mut self, samples: &[f32], out: &mut Vec<f32>) -> Result<(), BackendError> {
        let target = match &mut self.resampler {
            Some(resampler) => &mut resampler.input,
            None => &mut *out,
        };
        for frame in samples.chunks_exact(self.gains.len()) {
            let at = target.len();
            target.resize(at + self.channels, 0.0);
            for (sample, row) in frame.iter().zip(&self.gains) {
                for (out, gain) in target[at..].iter_mut().zip(row) {
                    *out += sample * gain;
                }
            }
        }
        match &mut self.resampler {
            Some(resampler) => resampler.convert(out),
            None => Ok(()),
        }
    }

    /// Adds what the resampler still holds.
    fn finish(&mut self, out: &mut Vec<f32>) -> Result<(), BackendError> {
        match self.resampler.take() {
            Some(resampler) => resampler.finish(out),
            None => Ok(()),
        }
    }
}

fn gains(input: &Channels, outputs: usize) -> Vec<Vec<f32>> {
    let count = input.count();
    if count == outputs {
        let row = |i| (0..outputs).map(|o| f32::from(o == i)).collect();
        return (0..count).map(row).collect();
    }
    // Fold to left and right first.
    let sides: Vec<[f32; 2]> = match input {
        _ if count == 1 => vec![[1.0, 1.0]],
        Channels::Positioned(positions) => positions.iter().map(sides_of).collect(),
        _ => (0..count)
            .map(|i| if i % 2 == 0 { [1.0, 0.0] } else { [0.0, 1.0] })
            .collect(),
    };
    let sum = |side: usize| sides.iter().map(|gain| gain[side]).sum::<f32>();
    let scale = 1.0 / sum(0).max(sum(1)).max(1.0); // cannot clip
    let row = |[left, right]: &[f32; 2]| {
        let mut row = vec![0.0; outputs];
        match &mut row[..] {
            [mono] => *mono = (left + right) / 2.0 * scale,
            [l, r, ..] => (*l, *r) = (left * scale, right * scale),
            [] => {}
        }
        row
    };
    sides.iter().map(row).collect()
}

/// Left and right gain of a speaker in a stereo downmix.
fn sides_of(position: Position) -> [f32; 2] {
    const HALF_POWER: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let left = Position::REAR_LEFT
        | Position::SIDE_LEFT
        | Position::FRONT_LEFT_CENTER
        | Position::FRONT_LEFT_WIDE
        | Position::TOP_FRONT_LEFT
        | Position::TOP_REAR_LEFT
        | Position::TOP_SIDE_LEFT
        | Position::BOTTOM_FRONT_LEFT;
    let right = Position::REAR_RIGHT
        | Position::SIDE_RIGHT
        | Position::FRONT_RIGHT_CENTER
        | Position::FRONT_RIGHT_WIDE
        | Position::TOP_FRONT_RIGHT
        | Position::TOP_REAR_RIGHT
        | Position::TOP_SIDE_RIGHT
        | Position::BOTTOM_FRONT_RIGHT;
    match position {
        Position::FRONT_LEFT => [1.0, 0.0],
        Position::FRONT_RIGHT => [0.0, 1.0],
        Position::LFE1 | Position::LFE2 => [0.0, 0.0],
        _ if left.contains(position) => [HALF_POWER, 0.0],
        _ if right.contains(position) => [0.0, HALF_POWER],
        _ => [HALF_POWER, HALF_POWER],
    }
}

struct RateConverter {
    fft: Fft<f32>,
    channels: usize,
    rates: (u64, u64),
    /// Interleaved samples that do not fill a block yet.
    input: Vec<f32>,
    /// Frames of the filter's delay still to be dropped.
    delay: usize,
    taken: u64,
    given: u64,
}

impl RateConverter {
    fn new(rate: u32, output: OutputFormat) -> Result<Self, BackendError> {
        let fft = Fft::new_custom(
            rate as usize,
            output.rate as usize,
            1024,
            1,
            output.channels,
            WindowFunction::BlackmanHarris2,
            FixedSync::Input,
        )
        .map_err(|_| BackendError::Media)?;
        Ok(Self {
            delay: fft.output_delay(),
            fft,
            channels: output.channels,
            rates: (rate.into(), output.rate.into()),
            input: Vec::new(),
            taken: 0,
            given: 0,
        })
    }

    fn convert(&mut self, out: &mut Vec<f32>) -> Result<(), BackendError> {
        let mut used = 0;
        loop {
            let frames = self.fft.input_frames_next();
            let Some(block) = self.input.get(used..used + frames * self.channels) else {
                break;
            };
            let block = InterleavedSlice::new(block, self.channels, frames)
                .map_err(|_| BackendError::Media)?;
            let made = self.fft.output_frames_next();
            let at = out.len();
            out.resize(at + made * self.channels, 0.0);
            let mut target = InterleavedSlice::new_mut(&mut out[at..], self.channels, made)
                .map_err(|_| BackendError::Media)?;
            self.fft
                .process_into_buffer(&block, &mut target, None)
                .map_err(|_| BackendError::Media)?;
            let dropped = self.delay.min(made);
            self.delay -= dropped;
            out.drain(at..at + dropped * self.channels);
            used += frames * self.channels;
            self.taken += frames as u64;
            self.given += (made - dropped) as u64;
        }
        self.input.drain(..used);
        Ok(())
    }

    fn finish(mut self, out: &mut Vec<f32>) -> Result<(), BackendError> {
        let taken = self.taken + (self.input.len() / self.channels) as u64;
        let wanted = (taken * self.rates.1).div_ceil(self.rates.0);
        while self.given < wanted {
            let block = self.fft.input_frames_next() * self.channels;
            self.input.resize(block, 0.0);
            self.convert(out)?;
        }
        out.truncate(out.len() - (self.given - wanted) as usize * self.channels);
        Ok(())
    }
}

// ---- player

/// Plays one track at a time on the default output device.
pub struct AudioPlayer {
    device: Arc<dyn OutputDevice>,
    volume: f32,
    current: Option<(Arc<Shared>, bool)>,
}

impl Default for AudioPlayer {
    fn default() -> Self {
        Self::with_output(Arc::new(DefaultDevice))
    }
}

impl AudioPlayer {
    pub fn with_output(device: Arc<dyn OutputDevice>) -> Self {
        Self {
            device,
            volume: 1.0,
            current: None,
        }
    }

    fn shared(&self) -> Option<&Arc<Shared>> {
        self.current.as_ref().map(|(shared, _)| shared)
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl AudioBackend for AudioPlayer {
    type Source = AudioSource;

    /// A stream that cannot seek starts where it was requested; `start_ms` is then only what the position counts from.
    fn load(&mut self, source: AudioSource, start_ms: u64, play: bool) {
        self.stop();
        let shared = Arc::new(Shared {
            playback: Mutex::new(Playback {
                format: None,
                samples: VecDeque::new(),
                playing: play,
                volume: self.volume,
                loading: true,
                primed: false,
                eof: false,
                ended: false,
                error: None,
                stop: false,
                seek_to: None,
                base_ms: start_ms,
                played: 0,
                heard: 0,
                silent: 0,
                duration_ms: None,
            }),
            command: Condvar::new(),
            interrupt: Arc::default(),
        });
        self.current = Some((shared.clone(), source.seekable()));
        let device = self.device.clone();
        let for_thread = shared.clone();
        let spawned = thread::Builder::new()
            .name("audio-decode".into())
            .spawn(move || {
                let run = || decode_thread(&for_thread, &source, start_ms, &*device);
                // A decoder that panics on a broken file must not leave the player waiting.
                let result =
                    catch_unwind(AssertUnwindSafe(run)).unwrap_or(Err(BackendError::Media));
                if let Err(mut error) = result {
                    // The player tries again from here, as it does when the output is lost.
                    if matches!(&source, AudioSource::Stream { job, .. } if job.transfer_failed()) {
                        error = BackendError::Resource;
                    }
                    for_thread.fail(error);
                }
            });
        if spawned.is_err() {
            shared.fail(BackendError::Resource);
        }
    }

    fn play(&mut self) {
        if self.status() == BackendStatus::Ended {
            self.seek(0);
        }
        if let Some(shared) = self.shared() {
            shared.lock().playing = true;
            shared.command.notify_all();
        }
    }

    fn pause(&mut self) {
        if let Some(shared) = self.shared() {
            shared.lock().playing = false;
            shared.command.notify_all();
        }
    }

    fn stop(&mut self) {
        if let Some((shared, _)) = self.current.take() {
            shared.stop(); // the thread ends by itself; a slow device or server must not block the caller
        }
    }

    fn seek(&mut self, ms: u64) {
        if let Some((shared, true)) = &self.current {
            shared.seek(ms);
        }
    }

    fn position_ms(&self) -> u64 {
        self.shared().map_or(0, |shared| {
            let p = shared.lock();
            let rate = p.format.map_or(1, |format| format.rate);
            p.base_ms + p.heard * 1000 / u64::from(rate)
        })
    }

    fn duration_ms(&self) -> Option<u64> {
        self.shared()?.lock().duration_ms
    }

    fn seekable(&self) -> bool {
        self.current.as_ref().is_some_and(|(_, seekable)| *seekable)
    }

    fn status(&self) -> BackendStatus {
        let Some(shared) = self.shared() else {
            return BackendStatus::Idle;
        };
        let p = shared.lock();
        match p.error {
            Some(error) => BackendStatus::Failed(error),
            None if p.ended => BackendStatus::Ended,
            None if p.loading => BackendStatus::Loading,
            None if !p.playing => BackendStatus::Paused,
            None if !p.primed && !p.ready() => BackendStatus::Stalled,
            None => BackendStatus::Playing,
        }
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        if let Some(shared) = self.shared() {
            shared.lock().volume = self.volume;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::growing::Failure;
    use crate::stream_cache::{RemoteFetch, StreamCache, StreamRequest};
    use std::io;
    use std::path::Path;
    use std::process::Command;
    use std::time::Instant;

    const STEREO: OutputFormat = OutputFormat {
        rate: 48_000,
        channels: 2,
    };

    /// A sound card that only plays when the test pulls samples from it.
    struct FakeDevice {
        format: Option<OutputFormat>,
        opened: Mutex<Option<Feed>>,
        running: Arc<AtomicBool>,
    }

    struct FakeStream(Arc<AtomicBool>);

    impl OutputStream for FakeStream {
        fn run(&mut self, on: bool) -> bool {
            self.0.store(on, Ordering::SeqCst);
            true
        }
    }

    impl OutputDevice for FakeDevice {
        fn open(&self, feed: Feed) -> Option<(OutputFormat, Box<dyn OutputStream>)> {
            *self.opened.lock().unwrap() = Some(feed);
            Some((self.format?, Box::new(FakeStream(self.running.clone()))))
        }
    }

    struct Rig {
        player: AudioPlayer,
        device: Arc<FakeDevice>,
    }

    impl Rig {
        fn new(format: impl Into<Option<OutputFormat>>) -> Self {
            let device = Arc::new(FakeDevice {
                format: format.into(),
                opened: Mutex::new(None),
                running: Arc::default(),
            });
            let player = AudioPlayer::with_output(device.clone());
            Self { player, device }
        }

        fn load(&mut self, path: &Path, start_ms: u64) {
            self.player
                .load(AudioSource::LocalFile(path.to_owned()), start_ms, true);
        }

        fn wait_until(&self, what: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !what(self) {
                assert!(Instant::now() < deadline, "{:?}", self.player.status());
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn wait_for(&self, status: BackendStatus) {
            self.wait_until(|rig| rig.player.status() == status);
        }

        fn feed(&self) -> Feed {
            self.device.opened.lock().unwrap().clone().unwrap()
        }

        /// One block of 480 frames; returns only what came from the track.
        fn pull(&self, latency_ms: u64) -> Vec<f32> {
            let feed = self.feed();
            let channels = self.device.format.unwrap().channels;
            let before = feed.0.lock().played;
            let mut block = vec![9.0; 480 * channels];
            feed.fill(&mut block, Duration::from_millis(latency_ms));
            let frames = (feed.0.lock().played - before) as usize;
            assert!(block[frames * channels..].iter().all(|&s| s == 0.0));
            block.truncate(frames * channels);
            block
        }

        fn play_to_end(&self) -> Vec<f32> {
            let mut heard = Vec::new();
            self.wait_until(|rig| rig.player.status() != BackendStatus::Loading);
            let deadline = Instant::now() + Duration::from_secs(20);
            while self.player.status() != BackendStatus::Ended {
                let status = self.player.status();
                assert!(!matches!(status, BackendStatus::Failed(_)), "{status:?}");
                assert!(Instant::now() < deadline);
                let block = self.pull(0);
                if block.is_empty() {
                    thread::sleep(Duration::from_millis(1));
                }
                heard.extend(block);
            }
            heard
        }
    }

    /// 16-bit WAV with one value per frame and channel.
    fn wav(rate: u32, channels: u16, frames: u32, value: impl Fn(u32, u16) -> i16) -> Vec<u8> {
        let size = frames * u32::from(channels) * 2;
        let mut out = Vec::new();
        out.extend(b"RIFF");
        out.extend((36 + size).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(channels.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * u32::from(channels) * 2).to_le_bytes());
        out.extend((channels * 2).to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(size.to_le_bytes());
        for frame in 0..frames {
            for channel in 0..channels {
                out.extend(value(frame, channel).to_le_bytes());
            }
        }
        out
    }

    fn ramp(frame: u32, channel: u16) -> i16 {
        (frame % 30_000) as i16 * if channel == 0 { 1 } else { -1 }
    }

    /// Two seconds: 440 Hz, then 880 Hz.
    fn two_tones(rate: u32) -> Vec<u8> {
        wav(rate, 2, rate * 2, |frame, _| {
            let hz = if frame < rate { 440.0 } else { 880.0 };
            let phase = f64::from(frame) * hz / f64::from(rate) * std::f64::consts::TAU;
            (phase.sin() * 16_000.0) as i16
        })
    }

    fn write(dir: &tempfile::TempDir, name: &str, data: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, data).unwrap();
        path
    }

    /// Frequency of the left channel, from its rising zero crossings.
    fn frequency(samples: &[f32], format: OutputFormat) -> f64 {
        let left: Vec<f32> = samples.iter().copied().step_by(format.channels).collect();
        let rising: Vec<usize> = (1..left.len())
            .filter(|&i| left[i - 1] < 0.0 && left[i] >= 0.0)
            .collect();
        let span = rising.last().unwrap() - rising[0];
        (rising.len() - 1) as f64 * f64::from(format.rate) / span as f64
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |peak, s| s.abs().max(peak))
    }

    #[test]
    fn plays_every_sample_and_ends_after_they_were_heard() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir, "a.wav", &wav(48_000, 2, 48_000, ramp));
        let mut rig = Rig::new(STEREO);
        assert_eq!(rig.player.status(), BackendStatus::Idle);
        rig.load(&path, 0);
        rig.wait_for(BackendStatus::Playing);
        assert!(rig.player.seekable());
        assert_eq!(rig.player.duration_ms(), Some(1000));
        let mut heard = Vec::new();
        while heard.len() < 96_000 {
            rig.wait_until(|rig| {
                let p = rig.feed().0;
                let p = p.lock();
                p.eof || p.samples.len() >= 960
            });
            heard.extend(rig.pull(50));
            let handed_over = heard.len() as u64 / 96;
            let position = rig.player.position_ms();
            assert_eq!(position, handed_over.saturating_sub(60)); // latency and the block itself
        }
        for (i, sample) in heard.iter().enumerate() {
            let expected = ramp(i as u32 / 2, i as u16 % 2);
            assert_eq!(*sample, f32::from(expected) / 32768.0, "sample {i}");
        }
        assert_eq!(rig.player.status(), BackendStatus::Playing);
        for _ in 0..5 {
            assert!(rig.pull(50).is_empty());
            assert_eq!(rig.player.status(), BackendStatus::Playing);
        }
        rig.pull(50);
        assert_eq!(rig.player.status(), BackendStatus::Ended);
        assert_eq!(rig.player.position_ms(), 1000);
        rig.wait_until(|rig| !rig.device.running.load(Ordering::SeqCst));

        rig.player.play(); // starts over
        rig.wait_for(BackendStatus::Playing);
        assert_eq!(rig.pull(0)[2..4], heard[2..4]);
        rig.player.stop();
        assert_eq!(rig.player.status(), BackendStatus::Idle);
        assert_eq!(rig.player.position_ms(), 0);
    }

    #[test]
    fn pause_and_volume() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir, "a.wav", &wav(48_000, 2, 96_000, |_, _| 16_384));
        let mut rig = Rig::new(STEREO);
        rig.player.set_volume(0.5);
        rig.player.load(AudioSource::LocalFile(path), 0, false);
        rig.wait_for(BackendStatus::Paused);
        assert!(rig.pull(0).is_empty());
        assert!(!rig.device.running.load(Ordering::SeqCst));
        rig.player.play();
        rig.wait_until(|rig| rig.device.running.load(Ordering::SeqCst));
        assert!(rig.pull(0).iter().all(|&s| s == 0.25));
        rig.player.set_volume(7.0);
        assert!(rig.pull(0).iter().all(|&s| s == 0.5));
        rig.player.pause();
        assert_eq!(rig.player.status(), BackendStatus::Paused);
        let position = rig.player.position_ms();
        assert!(rig.pull(0).is_empty() && rig.player.position_ms() == position);
        rig.wait_until(|rig| !rig.device.running.load(Ordering::SeqCst));
    }

    #[test]
    fn seeks_to_the_exact_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir, "a.wav", &wav(48_000, 2, 144_000, ramp));
        let mut rig = Rig::new(STEREO);
        let expect = |rig: &Rig, ms: u64| {
            rig.wait_for(BackendStatus::Playing);
            assert_eq!(rig.player.position_ms(), ms);
            let first = f32::from(ramp(ms as u32 * 48, 0)) / 32768.0;
            assert_eq!(rig.pull(0)[0], first, "at {ms}");
        };
        rig.load(&path, 1234);
        expect(&rig, 1234);
        for ms in [2500, 10, 0, 2999] {
            rig.player.seek(ms);
            assert_eq!(rig.player.position_ms(), ms);
            expect(&rig, ms);
        }
        rig.play_to_end();
        rig.player.seek(500);
        expect(&rig, 500);
        rig.player.seek(5000); // beyond the end
        assert!(rig.play_to_end().is_empty());
        rig.load(&path, 5000);
        rig.wait_for(BackendStatus::Ended);
    }

    #[test]
    fn resamples_to_the_device_rate() {
        let dir = tempfile::tempdir().unwrap();
        for (from, to) in [(44_100, 48_000), (96_000, 44_100), (8_000, 48_000)] {
            let path = write(&dir, "a.wav", &two_tones(from));
            let format = OutputFormat {
                rate: to,
                channels: 2,
            };
            let mut rig = Rig::new(format);
            rig.load(&path, 0);
            let heard = rig.play_to_end();
            let second = to as usize * 2;
            assert_eq!(heard.len(), second * 2);
            assert_eq!(rig.player.position_ms(), 2000);
            assert!((frequency(&heard[..second], format) - 440.0).abs() < 1.0);
            assert!((frequency(&heard[second..], format) - 880.0).abs() < 2.0);
            assert!((peak(&heard[second / 4..second / 2]) - 0.488).abs() < 0.01);
        }
    }

    #[test]
    fn maps_channels() {
        let mono = Channels::Positioned(Position::FRONT_CENTER);
        let stereo = Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT);
        let surround = Channels::Positioned(Position::from_count(6).unwrap());
        assert_eq!(gains(&mono, 2), [[1.0, 1.0]]);
        assert_eq!(gains(&mono, 1), [[1.0]]);
        assert_eq!(gains(&mono, 4), [[1.0, 1.0, 0.0, 0.0]]);
        assert_eq!(gains(&stereo, 2), [[1.0, 0.0], [0.0, 1.0]]);
        assert_eq!(gains(&stereo, 1), [[0.5], [0.5]]);
        assert_eq!(gains(&stereo, 3), [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        let fold = gains(&surround, 2);
        assert_eq!(fold[3], [0.0, 0.0]); // LFE
        assert_eq!(fold[2][0], fold[2][1]);
        assert!(fold[4][0] > 0.0 && fold[4][1] == 0.0);
        for side in 0..2 {
            let sum: f32 = fold.iter().map(|row| row[side]).sum();
            assert!((sum - 1.0).abs() < 1e-6);
        }

        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir, "a.wav", &wav(48_000, 1, 48_000, |_, _| 8192));
        let mut rig = Rig::new(STEREO);
        rig.load(&path, 0);
        let heard = rig.play_to_end();
        assert!(heard.len() == 96_000 && heard.iter().all(|&s| s == 0.25));
    }

    #[test]
    fn reports_failures() {
        let dir = tempfile::tempdir().unwrap();
        let good = write(&dir, "a.wav", &wav(48_000, 2, 48_000, ramp));
        let junk = write(&dir, "b.mp3", &[0x55; 5000]);
        let mut rig = Rig::new(STEREO);
        for path in [&junk, &dir.path().join("missing.flac")] {
            rig.load(path, 0);
            rig.wait_for(BackendStatus::Failed(BackendError::Media));
        }
        rig.load(&good, 200);
        rig.wait_for(BackendStatus::Playing);
        rig.pull(0);
        rig.feed().device_lost();
        let lost = BackendStatus::Failed(BackendError::Resource);
        assert_eq!(rig.player.status(), lost);
        assert_eq!(rig.player.position_ms(), 200); // where to resume
        assert!(rig.pull(0).is_empty());

        let mut rig = Rig::new(None);
        rig.load(&good, 0);
        rig.wait_for(lost);
    }

    /// Encodes with ffmpeg; `None` where it is not installed.
    fn encode(wav: &Path, name: &str, arguments: &[&str]) -> Option<PathBuf> {
        let out = wav.with_file_name(name);
        let mut command = Command::new("ffmpeg");
        command
            .args(["-nostdin", "-v", "error", "-y", "-i"])
            .arg(wav);
        match command.args(arguments).arg(&out).status() {
            Ok(status) => assert!(status.success(), "{name}"),
            Err(_) => {
                eprintln!("ffmpeg is not installed: {name} was not tested");
                return None;
            }
        }
        Some(out)
    }

    #[test]
    fn plays_and_seeks_compressed_formats() {
        let dir = tempfile::tempdir().unwrap();
        let wav = write(&dir, "a.wav", &two_tones(48_000));
        // The allowance in ms covers the padding that AAC streams do not mark.
        let formats: [(&str, &[&str], f64); 8] = [
            ("a.flac", &[], 0.0),
            ("a.mp3", &["-b:a", "128k"], 0.0),
            ("vbr.mp3", &["-q:a", "4"], 0.0),
            ("a.opus", &["-c:a", "libopus"], 0.0),
            ("a.m4a", &["-c:a", "aac"], 50.0),
            ("a.aac", &["-c:a", "aac"], 50.0),
            ("alac.m4a", &["-c:a", "alac"], 0.0),
            ("a.ogg", &["-c:a", "vorbis", "-strict", "-2"], 25.0),
        ];
        for (name, arguments, allowance) in formats {
            let Some(path) = encode(&wav, name, arguments) else {
                continue;
            };
            let mut rig = Rig::new(STEREO);
            rig.load(&path, 0);
            let heard = rig.play_to_end();
            let ms = heard.len() as f64 / 96.0;
            assert!((ms - 2000.0).abs() <= allowance + 0.5, "{name}: {ms} ms");
            assert!(
                (frequency(&heard[9600..86_400], STEREO) - 440.0).abs() < 2.0,
                "{name}"
            );
            assert!(
                (frequency(&heard[105_600..180_000], STEREO) - 880.0).abs() < 4.0,
                "{name}"
            );

            for start in [500, 1500] {
                rig.player.seek(start);
                let heard = rig.play_to_end();
                let hz = if start < 1000 { 440.0 } else { 880.0 };
                let left = heard.len() as f64 / 96.0;
                let expected = ms - start as f64;
                assert!(
                    (left - expected).abs() < 2.0,
                    "{name}: {left} ms from {start}"
                );
                assert!(
                    (frequency(&heard[4800..38_400], STEREO) - hz).abs() < 6.0,
                    "{name}"
                );
            }
            // The switch to the second tone is where it belongs after a seek.
            rig.player.seek(900);
            let after_seek = rig.play_to_end();
            let whole = &heard[900 * 96..];
            let error = |shift: usize| -> f32 {
                let pairs = after_seek[4800..24_000].iter().zip(&whole[4800 + shift..]);
                pairs.map(|(a, b)| (a - b).abs()).sum::<f32>() / 19_200.0
            };
            assert!(error(0) < 0.001, "{name}: {}", error(0));
        }
    }

    // ---- streams

    #[derive(Clone)]
    struct Slow {
        data: Vec<u8>,
        /// Reads hang until the gate opens.
        hang: bool,
        fail_from: usize,
        gate: Arc<AtomicBool>,
        /// A slow link: this long for every 4 KiB.
        crawl_ms: u64,
    }

    impl Slow {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                hang: false,
                fail_from: usize::MAX,
                gate: Arc::default(),
                crawl_ms: 0,
            }
        }
    }

    impl RemoteFetch for Slow {
        fn size(&self) -> u64 {
            self.data.len() as u64
        }
        fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
            let offset = offset as usize;
            if self.hang {
                while !self.gate.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            if offset >= self.fail_from {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            let mut data = &self.data[offset..];
            if self.crawl_ms > 0 {
                thread::sleep(Duration::from_millis(self.crawl_ms));
                data = &data[..data.len().min(4096)];
            }
            io::Read::read(&mut data, buffer)
        }
        fn run(&mut self, on_chunk: &mut dyn FnMut(&[u8]), _: &AtomicBool) -> io::Result<()> {
            self.data.chunks(700).for_each(on_chunk);
            Ok(())
        }
    }

    fn stream(cache: &StreamCache, name: &str, fetch: Slow, kbps: Option<u32>) -> AudioSource {
        let job = cache.acquire(StreamRequest {
            source_id: "s".into(),
            path: name.into(),
            kbps,
            start_secs: 0.0,
            bytes_per_second: 192_000,
            open: Box::new(move |_| Ok(Box::new(fetch.clone()))),
        });
        AudioSource::Stream {
            job,
            name_hint: name.into(),
            seekable: kbps.is_none(),
        }
    }

    #[test]
    fn a_waiting_stream_stalls_and_still_obeys() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let mut fetch = Slow::new(wav(48_000, 2, 480_000, ramp));
        fetch.crawl_ms = 40; // half of what the music needs
        let mut rig = Rig::new(STEREO);
        rig.player
            .load(stream(&cache, "a.wav", fetch, None), 0, true);
        rig.wait_for(BackendStatus::Playing);
        rig.wait_until(|rig| {
            rig.pull(0);
            rig.player.status() == BackendStatus::Stalled
        });
        assert!(!cache.buffer_state().complete);

        let before = Instant::now();
        rig.player.seek(100); // already here, although the thread waits for the network
        assert!(before.elapsed() < Duration::from_millis(50));
        rig.wait_for(BackendStatus::Playing);
        assert_eq!(rig.pull(0)[0], f32::from(ramp(4800, 0)) / 32768.0);

        rig.player.seek(9000); // the download jumps there
        rig.wait_for(BackendStatus::Playing);
        assert_eq!(rig.pull(0)[0], f32::from(ramp(432_000, 0)) / 32768.0);
        rig.play_to_end();
        assert_eq!(rig.player.position_ms(), 10_000);
        assert!(!cache.buffer_state().complete);
    }

    /// A jump in a track that is still arriving must not need everything before it.
    #[test]
    fn a_compressed_stream_seeks_beyond_the_download() {
        let dir = tempfile::tempdir().unwrap();
        let tones = wav(48_000, 2, 960_000, |frame, _| {
            let hz = if frame < 480_000 { 440.0 } else { 880.0 };
            let phase = f64::from(frame) * hz / 48_000.0 * std::f64::consts::TAU;
            (phase.sin() * 16_000.0) as i16
        });
        let wav = write(&dir, "a.wav", &tones);
        let aac = ["-c:a", "aac", "-b:a", "320k", "-aac_coder", "fast"];
        for (name, arguments) in [("a.mp3", &["-b:a", "320k"][..]), ("a.m4a", &aac)] {
            let Some(path) = encode(&wav, name, arguments) else {
                return;
            };
            let data = std::fs::read(path).unwrap();
            let cache = StreamCache::new(&dir.path().join("stream"));
            let mut fetch = Slow::new(data);
            fetch.crawl_ms = 10;
            let source = stream(&cache, name, fetch, None);
            let AudioSource::Stream { job, .. } = source.clone() else {
                unreachable!()
            };
            let mut rig = Rig::new(STEREO);
            rig.player.load(source, 16_000, true);
            rig.wait_for(BackendStatus::Playing);
            assert!(
                job.file
                    .first_gap(0)
                    .is_some_and(|(start, _)| start < 300_000),
                "{name}"
            );
            assert_eq!(rig.player.position_ms(), 16_000, "{name}");
            let heard: Vec<f32> = (0..10).flat_map(|_| rig.pull(0)).collect();
            assert!((frequency(&heard, STEREO) - 880.0).abs() < 10.0, "{name}");
        }
    }

    #[test]
    fn stopping_a_waiting_stream_returns_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let mut fetch = Slow::new(wav(48_000, 2, 48_000, ramp));
        let gate = fetch.gate.clone();
        fetch.hang = true;
        let source = stream(&cache, "a.wav", fetch, None);
        let AudioSource::Stream { job, .. } = source.clone() else {
            unreachable!()
        };
        let mut rig = Rig::new(STEREO);
        rig.player.load(source, 0, true);
        rig.wait_until(|_| job.file.snapshot().waiting_ms > 0);
        assert_eq!(rig.player.status(), BackendStatus::Loading);
        let before = Instant::now();
        rig.player.stop();
        assert!(before.elapsed() < Duration::from_millis(50));
        rig.wait_until(|_| job.file.snapshot().waiting_ms == 0); // the thread let go
        gate.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_broken_stream_fails() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let mut fetch = Slow::new(wav(48_000, 2, 480_000, ramp));
        fetch.fail_from = 64 * 1024;
        let source = stream(&cache, "a.wav", fetch, None);
        let AudioSource::Stream { job, .. } = source.clone() else {
            unreachable!()
        };
        let mut rig = Rig::new(STEREO);
        rig.player.load(source, 0, true);
        rig.wait_for(BackendStatus::Failed(BackendError::Resource)); // the player loads it again
        assert_eq!(job.file.failure(), Some(Failure::Transfer));
    }

    #[test]
    fn data_saver_stream_plays_without_size_or_seeking() {
        let dir = tempfile::tempdir().unwrap();
        let wav = write(&dir, "a.wav", &two_tones(48_000));
        let Some(opus) = encode(&wav, "a.opus", &["-c:a", "libopus"]) else {
            return;
        };
        let cache = StreamCache::new(&dir.path().join("stream"));
        let fetch = Slow::new(std::fs::read(opus).unwrap());
        let source = stream(&cache, "a.flac", fetch, Some(96));
        let mut rig = Rig::new(STEREO);
        rig.player.load(source, 60_000, true); // the server started the transcode there
        rig.wait_for(BackendStatus::Playing);
        assert!(!rig.player.seekable());
        assert_eq!(rig.player.duration_ms(), None);
        rig.player.seek(0); // ignored
        assert_eq!(rig.player.position_ms(), 60_000);
        assert_eq!(rig.play_to_end().len(), 2 * 96_000);
        assert_eq!(rig.player.position_ms(), 62_000);
    }

    #[test]
    fn a_dropped_connection_is_not_heard() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let good = Slow::new(wav(48_000, 2, 96_000, ramp));
        let mut connections = 0;
        let job = cache.acquire(StreamRequest {
            source_id: "s".into(),
            path: "a.wav".into(),
            kbps: None,
            start_secs: 0.0,
            bytes_per_second: 192_000,
            open: Box::new(move |_| {
                connections += 1;
                let mut fetch = good.clone();
                fetch.fail_from = 100_000 * connections;
                Ok(Box::new(fetch))
            }),
        });
        let source = AudioSource::Stream {
            job,
            name_hint: "a.wav".into(),
            seekable: true,
        };
        let mut rig = Rig::new(STEREO);
        rig.player.load(source, 0, true);
        let heard = rig.play_to_end();
        assert_eq!(heard.len(), 192_000);
        for (i, sample) in heard.iter().enumerate() {
            let expected = f32::from(ramp(i as u32 / 2, i as u16 % 2)) / 32768.0;
            assert_eq!(*sample, expected, "sample {i}");
        }
    }

    /// The player then asks for a transcode from the position that was reached.
    #[test]
    fn a_broken_transcode_keeps_its_position() {
        struct Breaks(Vec<u8>, Arc<AtomicBool>);
        impl RemoteFetch for Breaks {
            fn size(&self) -> u64 {
                0
            }
            fn read_at(&mut self, _: u64, _: &mut [u8]) -> io::Result<usize> {
                unreachable!()
            }
            fn run(&mut self, on_chunk: &mut dyn FnMut(&[u8]), _: &AtomicBool) -> io::Result<()> {
                on_chunk(&self.0);
                while !self.1.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let wav = write(&dir, "a.wav", &two_tones(48_000));
        let Some(opus) = encode(&wav, "a.opus", &["-c:a", "libopus", "-page_duration", "1"]) else {
            return;
        };
        let mut data = std::fs::read(opus).unwrap();
        data.truncate(data.len() / 2);
        let cache = StreamCache::new(&dir.path().join("stream"));
        let broken = Arc::new(AtomicBool::new(false));
        let gate = broken.clone();
        let job = cache.acquire(StreamRequest {
            source_id: "s".into(),
            path: "a.flac".into(),
            kbps: Some(96),
            start_secs: 60.0,
            bytes_per_second: 12_000,
            open: Box::new(move |_| Ok(Box::new(Breaks(data.clone(), gate.clone())))),
        });
        let source = AudioSource::Stream {
            job,
            name_hint: "a.flac".into(),
            seekable: false,
        };
        let mut rig = Rig::new(STEREO);
        rig.player.load(source, 60_000, true);
        rig.wait_for(BackendStatus::Playing);
        rig.wait_until(|rig| {
            rig.pull(0);
            rig.player.position_ms() >= 60_300
        });
        broken.store(true, Ordering::SeqCst);
        rig.wait_until(|rig| {
            rig.pull(0);
            rig.player.status() == BackendStatus::Failed(BackendError::Resource)
        });
        assert!((60_300..62_000).contains(&rig.player.position_ms()));
    }
}
