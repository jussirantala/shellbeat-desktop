//! The play queue and the playback state machine. No threads and no UI: the owner sends [`Command`]s, forwards the
//! library's events and calls [`Player::tick`].

use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{Duration, Instant};

use crate::model::{Repeat, TrackRef};
use crate::queue::{QueueState, advance_index, shuffle_order, unshuffle_order};

const MAX_AUDIO_RECONNECTS: u32 = 3;
/// With no network every remote track fails at once; skipping on would run through the whole queue and lose the
/// listening position.
const MAX_FAILURES_IN_ROW: u32 = 5;
const STUCK_CHECKS: u32 = 5;
const RESTART_THRESHOLD_MS: u64 = 3000;
const BUFFER_POLL: Duration = Duration::from_millis(400);
const STUCK_POLL: Duration = Duration::from_secs(1);
const STATUS_POLL: Duration = Duration::from_millis(100);
const AUTOSAVE: Duration = Duration::from_secs(15);
const SAVE_DELAY: Duration = Duration::from_secs(1);
const ERROR_NOTICE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendStatus {
    Idle,
    Loading,
    Playing,
    Paused,
    Stalled,
    Ended,
    Failed(BackendError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendError {
    /// The output device or the connection to the server: loading again may help.
    Resource,
    /// The source cannot be decoded or read.
    Media,
}

/// `load` replaces the previous source at once: from then on `status` and `position_ms` describe the new one (`Loading`
/// until audio is ready, position `start_ms`). `Playing` and `Paused` mean that the source could be decoded. After
/// `Ended` or `Failed` the position stays where it was.
pub trait AudioBackend {
    type Source;
    fn load(&mut self, source: Self::Source, start_ms: u64, play: bool);
    fn play(&mut self);
    fn pause(&mut self);
    fn stop(&mut self);
    fn seek(&mut self, ms: u64);
    fn position_ms(&self) -> u64;
    fn duration_ms(&self) -> Option<u64>;
    fn seekable(&self) -> bool;
    fn status(&self) -> BackendStatus;
    fn set_volume(&mut self, volume: f32);
}

/// Details of a library track, ready to show.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub artist_label: String,
    pub album_label: String,
    pub album_key: String,
    pub album_artist_label: String,
    pub duration_secs: u32,
    pub indexed_duration_ms: u64,
    pub bitrate: u32,
    pub format: String,
    pub source_label: String,
    /// The track is not in the library; title and artist come from the queue entry.
    pub missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackPlan {
    Original { label: String },
    Transcode { kbps: u32, label: String },
    CheckEncoder,
    AskOriginal { source_name: String, reason: String },
}

/// The read-ahead of the active remote stream, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamState {
    pub active: bool,
    pub complete: bool,
    /// The decoder has waited for data for at least 300 ms.
    pub underrun: bool,
    pub ahead: u64,
    pub reserve: u64,
}

/// What the player needs from the library. An empty source id means a local file.
pub trait PlayerLibrary {
    type Source;
    fn scanning(&self) -> bool;
    fn is_available(&self, source: &str, path: &str) -> bool;
    fn is_switched_off(&self, source: &str, path: &str) -> bool;
    fn track_info(&self, source: &str, path: &str) -> Option<TrackInfo>;
    fn playback_plan(&self, source: &str, path: &str) -> PlaybackPlan;
    fn open_original(&mut self, source: &str, path: &str) -> Option<Self::Source>;
    fn open_transcoded(
        &mut self,
        source: &str,
        path: &str,
        kbps: u32,
        start_ms: u64,
    ) -> Option<Self::Source>;
    /// Answered later through [`Player::encoder_changed`].
    fn check_encoder(&mut self, source: &str);
    fn allow_original(&mut self, source: &str);
    fn stream_state(&self) -> StreamState;
    fn stop_streaming(&mut self);
    fn load_queue(&mut self) -> QueueState;
    /// Without `items_changed` only the position, index and modes need to be written.
    fn save_queue(&mut self, state: &QueueState, items_changed: bool);
}

type Lib<'a, B> = dyn PlayerLibrary<Source = <B as AudioBackend>::Source> + 'a;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Previous,
    SeekTo(u64),
    /// Milliseconds, relative to the position.
    SeekBy(i64),
    SetVolume(f32),
    SetRepeat(Repeat),
    SetShuffle(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    Stopped,
    Playing,
    Paused,
}

/// Data saver cannot provide a smaller stream of the current track: the original is played only if the user agrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityQuestion {
    pub source_name: String,
    pub reason: String,
}

/// Commands carry no time, so a restarted timer gets its deadline on the next tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Timer {
    #[default]
    Off,
    Armed,
    Due(Instant),
}

impl Timer {
    fn fired(&mut self, now: Instant, interval: Duration) -> bool {
        match *self {
            Timer::Off => false,
            Timer::Armed => {
                *self = Timer::Due(now + interval);
                false
            }
            Timer::Due(at) if now < at => false,
            Timer::Due(_) => {
                *self = Timer::Off;
                true
            }
        }
    }

    fn repeated(&mut self, running: bool, now: Instant, interval: Duration) -> bool {
        if !running {
            *self = Timer::Off;
            return false;
        }
        let fired = self.fired(now, interval);
        if *self == Timer::Off {
            *self = Timer::Due(now + interval);
        }
        fired
    }
}

pub struct Player<B: AudioBackend> {
    backend: B,
    /// `position_ms` is the position of a current track that is not loaded.
    queue: QueueState,
    now_playing: Option<TrackInfo>,
    /// Stored index of every shown entry; those of switched-off sources are hidden.
    visible: Vec<usize>,
    off_entries: usize,
    /// The entry that was kept visible by the last sync because it plays; `None` when the rows are out of date.
    synced_pin: Option<Option<usize>>,
    volume: f32,

    /// False after a restart until the user presses play.
    loaded: bool,
    /// The backend was told to play. See `playing()`.
    running: bool,
    was_playing: bool,
    /// Stop pressed or the queue ended: reported as Stopped until playback starts again.
    stopped: bool,
    /// The backend is paused while the read-ahead refills.
    buffering: bool,
    buffer_progress: f32,

    /// Data saver sends a stream that cannot seek, so a seek restarts it at `stream_offset`. 0: the original plays.
    transcode_kbps: u32,
    quality_label: String,
    stream_offset: u64,
    /// Play was pressed: the track starts when the encoder check or the library index is ready.
    waiting_for_encoder: bool,
    start_after_index: bool,
    question: Option<QualityQuestion>,

    playback_failed: bool,
    skip_failed: bool,
    failure_streak: u32,
    failure_source: String,
    audio_reconnects: u32,
    stuck_checks: u32,
    stuck_position: Option<u64>,

    restored: bool,
    items_saved: bool,

    save_timer: Timer,
    notice_timer: Timer,
    buffer_timer: Timer,
    stuck_timer: Timer,
    autosave_timer: Timer,
}

impl<B: AudioBackend> Player<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            queue: QueueState::default(),
            now_playing: None,
            visible: Vec::new(),
            off_entries: 0,
            synced_pin: None,
            volume: 1.0,
            loaded: false,
            running: false,
            was_playing: false,
            stopped: false,
            buffering: false,
            buffer_progress: 0.0,
            transcode_kbps: 0,
            quality_label: String::new(),
            stream_offset: 0,
            waiting_for_encoder: false,
            start_after_index: false,
            question: None,
            playback_failed: false,
            skip_failed: false,
            failure_streak: 0,
            failure_source: String::new(),
            audio_reconnects: 0,
            stuck_checks: 0,
            stuck_position: None,
            restored: false,
            items_saved: false,
            save_timer: Timer::Off,
            notice_timer: Timer::Off,
            buffer_timer: Timer::Off,
            stuck_timer: Timer::Off,
            autosave_timer: Timer::Off,
        }
    }

    // ---- state for the UI

    pub fn current(&self) -> Option<&TrackRef> {
        self.queue.items.get(self.queue.index?)
    }

    pub fn has_track(&self) -> bool {
        self.current().is_some()
    }

    pub fn is_current(&self, source: &str, path: &str) -> bool {
        self.current()
            .is_some_and(|c| c.source == source && c.path == path)
    }

    pub fn now_playing(&self) -> Option<&TrackInfo> {
        self.now_playing.as_ref()
    }

    /// Stored index of the current entry.
    pub fn current_index(&self) -> Option<usize> {
        self.queue.index
    }

    /// Every stored entry, including hidden ones.
    pub fn items(&self) -> &[TrackRef] {
        &self.queue.items
    }

    /// Stored index of each shown row, ascending.
    pub fn visible_rows(&self) -> &[usize] {
        &self.visible
    }

    pub fn playing(&self) -> bool {
        self.running || self.buffering
    }

    pub fn play_state(&self) -> PlayState {
        if !self.has_track() {
            PlayState::Stopped
        } else if self.playing() {
            PlayState::Playing
        } else if self.stopped {
            PlayState::Stopped
        } else {
            PlayState::Paused
        }
    }

    /// Share (0 to 1) of the reserve that resumes playback, while the player waits for data.
    pub fn buffering(&self) -> Option<f32> {
        self.buffering.then_some(self.buffer_progress)
    }

    pub fn position_ms(&self) -> u64 {
        if self.loaded {
            self.stream_offset + self.backend.position_ms()
        } else {
            self.queue.position_ms
        }
    }

    /// 0 when unknown.
    pub fn duration_ms(&self) -> u64 {
        let Some(info) = &self.now_playing else {
            return 0;
        };
        if info.indexed_duration_ms > 0 {
            return info.indexed_duration_ms;
        }
        let decoded = if self.loaded && self.transcode_kbps == 0 {
            self.backend.duration_ms()
        } else {
            None
        };
        decoded
            .filter(|&ms| ms > 0)
            .unwrap_or(u64::from(info.duration_secs) * 1000)
    }

    pub fn seekable(&self) -> bool {
        !self.loaded || self.transcode_kbps > 0 || self.backend.seekable()
    }

    pub fn has_next(&self) -> bool {
        self.has_track()
            && !self.visible.is_empty()
            && (self.queue.repeat != Repeat::Off || self.visible.last().copied() > self.queue.index)
    }

    pub fn has_previous(&self) -> bool {
        self.has_track() && !self.visible.is_empty()
    }

    pub fn shuffle(&self) -> bool {
        self.queue.shuffle
    }

    pub fn repeat(&self) -> Repeat {
        self.queue.repeat
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Bit rate of the Data saver stream, 0 when the original plays.
    pub fn transcode_kbps(&self) -> u32 {
        self.transcode_kbps
    }

    pub fn quality_label(&self) -> &str {
        &self.quality_label
    }

    pub fn waiting_for_encoder(&self) -> bool {
        self.waiting_for_encoder
    }

    /// The current track cannot be played.
    pub fn playback_failed(&self) -> bool {
        self.playback_failed
    }

    /// Also for a moment after a failed track was skipped.
    pub fn show_playback_error(&self) -> bool {
        self.playback_failed || self.notice_timer != Timer::Off
    }

    pub fn quality_question(&self) -> Option<&QualityQuestion> {
        self.question.as_ref()
    }

    /// When `tick` has work next; `None` while idle.
    pub fn next_tick_in(&self, now: Instant) -> Option<Duration> {
        if self.skip_failed {
            return Some(Duration::ZERO);
        }
        // Nothing changes by itself while paused.
        let watched =
            self.loaded && (self.playing() || self.backend.status() == BackendStatus::Loading);
        let timers = [
            self.save_timer,
            self.notice_timer,
            self.buffer_timer,
            self.stuck_timer,
            self.autosave_timer,
        ];
        timers
            .into_iter()
            .filter_map(|timer| match timer {
                Timer::Off => None,
                Timer::Armed => Some(Duration::ZERO),
                Timer::Due(at) => Some(at.saturating_duration_since(now)),
            })
            .chain(watched.then_some(STATUS_POLL))
            .min()
    }

    // ---- input

    pub fn command(&mut self, command: Command, lib: &mut Lib<B>) {
        match command {
            Command::Play if self.playing() => {}
            Command::Pause if !self.playing() => {}
            Command::Play | Command::Pause | Command::Toggle => self.toggle(lib),
            Command::Stop => self.stop(lib),
            Command::Next => self.next(lib),
            Command::Previous => self.previous(lib),
            Command::SeekTo(ms) => self.seek_clamped(ms, lib),
            Command::SeekBy(offset) => {
                self.seek_clamped(self.position_ms().saturating_add_signed(offset), lib)
            }
            Command::SetVolume(volume) => {
                if volume.is_finite() {
                    self.volume = volume.clamp(0.0, 1.0);
                    self.backend.set_volume(self.volume);
                }
            }
            Command::SetRepeat(repeat) => {
                if repeat != self.queue.repeat {
                    self.queue.repeat = repeat;
                    self.save_soon();
                }
            }
            Command::SetShuffle(on) => self.set_shuffle(on),
        }
        self.reconcile(lib);
    }

    pub fn tick(&mut self, now: Instant, lib: &mut Lib<B>) {
        if std::mem::take(&mut self.skip_failed) {
            self.advance_after_failure(lib);
        }
        self.observe_backend(lib);
        if self
            .buffer_timer
            .repeated(self.loaded && self.playing(), now, BUFFER_POLL)
        {
            self.poll_buffer(lib);
        }
        if self
            .stuck_timer
            .repeated(self.loaded && self.running, now, STUCK_POLL)
        {
            self.check_output(lib);
        }
        self.notice_timer.fired(now, ERROR_NOTICE);
        let autosave = self.autosave_timer.repeated(self.playing(), now, AUTOSAVE);
        if self.save_timer.fired(now, SAVE_DELAY) || autosave {
            self.save_now(lib);
        }
        self.reconcile(lib);
    }

    /// Restores the saved queue, paused. Nothing is saved before this was called.
    pub fn restore(&mut self, lib: &mut Lib<B>) {
        if self.restored {
            return;
        }
        self.restored = true;
        let saved = lib.load_queue();
        if saved.items.is_empty() {
            return;
        }
        let position = saved.position_ms;
        let index = saved.index.unwrap_or(0).min(saved.items.len() - 1);
        self.queue = QueueState {
            index: Some(index),
            ..saved
        };
        self.items_changed();
        self.prepare_current(position, lib);
        self.settle_current(lib);
        self.reconcile(lib);
    }

    /// Also to be called when the window loses focus and before the app quits.
    pub fn save_now(&mut self, lib: &mut Lib<B>) {
        if !self.restored {
            return;
        }
        self.queue.position_ms = self.position_ms();
        lib.save_queue(&self.queue, !self.items_saved);
        self.items_saved = true;
    }

    /// The library index changed or a scan started or finished.
    pub fn scan_changed(&mut self, lib: &mut Lib<B>) {
        if lib.scanning() {
            return;
        }
        self.settle_current(lib);
        if self.start_after_index {
            self.start_current(self.queue.position_ms, lib);
        } else if let Some(info) = self.current().map(|item| info_of(item, lib)) {
            // A track that is still loaded keeps its details when its source was just switched off.
            if !info.missing || !self.loaded {
                self.now_playing = Some(info);
            }
        }
        self.reconcile(lib);
    }

    /// Sources or folders were added, removed or switched on or off.
    pub fn sources_changed(&mut self, lib: &mut Lib<B>) {
        self.synced_pin = None;
        self.settle_current(lib);
        self.reconcile(lib);
    }

    pub fn source_address_changed(&mut self, source: &str, lib: &mut Lib<B>) {
        let Some(item) = self.current().filter(|item| item.source == source) else {
            return;
        };
        let info = info_of(item, lib);
        if !info.missing {
            self.now_playing = Some(info);
        }
    }

    pub fn encoder_changed(&mut self, source: &str, lib: &mut Lib<B>) {
        if self.waiting_for_encoder && self.current().is_some_and(|item| item.source == source) {
            self.start_current(self.queue.position_ms, lib);
            self.reconcile(lib);
        }
    }

    pub fn answer_quality_question(&mut self, play_original: bool, lib: &mut Lib<B>) {
        if self.question.take().is_none() || !play_original {
            return;
        }
        if let Some(item) = self.current() {
            lib.allow_original(&item.source);
            self.start_current(self.queue.position_ms, lib);
            self.reconcile(lib);
        }
    }

    // ---- queue

    /// Replaces the queue and starts `items[index]`. With shuffle on, the rest is shuffled.
    pub fn play_queue(&mut self, items: Vec<TrackRef>, index: usize, lib: &mut Lib<B>) {
        if items.is_empty() {
            return;
        }
        let index = index.min(items.len() - 1);
        self.queue.items = items;
        self.queue.index = Some(index);
        if self.queue.shuffle {
            self.shuffle_items(index);
        }
        self.items_changed();
        self.start_current(0, lib);
        self.save_soon();
        self.reconcile(lib);
    }

    pub fn play_shuffled(&mut self, items: Vec<TrackRef>, lib: &mut Lib<B>) {
        if items.is_empty() {
            return;
        }
        self.queue.shuffle = true;
        let index = (random_seed() % items.len() as u64) as usize;
        self.play_queue(items, index, lib);
    }

    pub fn play_next(&mut self, items: Vec<TrackRef>, lib: &mut Lib<B>) {
        let Some(index) = self.queue.index else {
            return self.add_to_queue(items, lib);
        };
        if items.is_empty() {
            return;
        }
        self.queue.items.splice(index + 1..index + 1, items);
        self.items_changed();
        self.save_soon();
        self.reconcile(lib);
    }

    pub fn add_to_queue(&mut self, items: Vec<TrackRef>, lib: &mut Lib<B>) {
        if items.is_empty() {
            return;
        }
        let was_empty = self.queue.items.is_empty();
        self.queue.items.extend(items);
        self.items_changed();
        if was_empty {
            self.queue.index = Some(0);
            self.prepare_current(0, lib);
        } else if !self.has_track() {
            self.settle_current(lib); // the new entries may be the first available ones
        }
        self.save_soon();
        self.reconcile(lib);
    }

    pub fn clear_queue(&mut self, lib: &mut Lib<B>) {
        self.show_empty_player(lib);
        self.queue.items.clear();
        self.items_changed();
        self.save_soon();
        self.reconcile(lib);
    }

    // The rows below are positions in `visible_rows()`; a stale row does nothing.

    pub fn jump_to_visible(&mut self, row: usize, lib: &mut Lib<B>) {
        if let Some(&index) = self.visible.get(row) {
            self.jump_to(index, lib);
        }
    }

    pub fn remove_visible(&mut self, row: usize, lib: &mut Lib<B>) {
        if let Some(&index) = self.visible.get(row) {
            self.remove_at(index, lib);
        }
    }

    pub fn move_visible(&mut self, from: usize, to: usize, lib: &mut Lib<B>) {
        if let (Some(&from), Some(&to)) = (self.visible.get(from), self.visible.get(to)) {
            self.move_item(from, to, lib);
        }
    }

    /// Moves a shown entry right behind the current one.
    pub fn play_next_visible(&mut self, row: usize, lib: &mut Lib<B>) {
        let (Some(&index), Some(current)) = (self.visible.get(row), self.queue.index) else {
            return;
        };
        if index != current {
            self.move_item(
                index,
                if index < current {
                    current
                } else {
                    current + 1
                },
                lib,
            );
        }
    }

    fn jump_to(&mut self, index: usize, lib: &mut Lib<B>) {
        self.queue.index = Some(index);
        self.start_current(0, lib);
        self.save_soon();
        self.reconcile(lib);
    }

    fn remove_at(&mut self, index: usize, lib: &mut Lib<B>) {
        let was_playing = self.playing();
        self.queue.items.remove(index);
        self.items_changed();
        if self.queue.items.is_empty() {
            return self.clear_queue(lib);
        }
        if let Some(current) = self.queue.index {
            if index < current {
                self.queue.index = Some(current - 1);
            } else if index == current {
                self.queue.index = Some(if current < self.queue.items.len() {
                    current
                } else {
                    0
                });
                if was_playing {
                    self.start_current(0, lib);
                } else {
                    lib.stop_streaming();
                    self.prepare_current(0, lib);
                }
            }
        }
        self.save_soon();
        self.settle_current(lib); // the entry that moved up may belong to a switched-off source
        self.reconcile(lib);
    }

    fn move_item(&mut self, from: usize, to: usize, lib: &mut Lib<B>) {
        if from == to {
            return;
        }
        let item = self.queue.items.remove(from);
        self.queue.items.insert(to, item);
        self.queue.index = self.queue.index.map(|current| {
            if from == current {
                to
            } else if from < current && to >= current {
                current - 1
            } else if from > current && to <= current {
                current + 1
            } else {
                current
            }
        });
        self.items_changed();
        self.save_soon();
        self.reconcile(lib);
    }

    /// Turning shuffle on keeps the current track first; turning it off restores the original order.
    fn set_shuffle(&mut self, on: bool) {
        if on == self.queue.shuffle {
            return;
        }
        self.queue.shuffle = on;
        if let Some(current) = self.queue.index.filter(|_| self.queue.items.len() > 1) {
            if on {
                self.shuffle_items(current);
            } else {
                let positions: Vec<usize> = self.queue.items.iter().map(|item| item.orig).collect();
                let order = unshuffle_order(&positions);
                self.reorder(&order, current);
                self.queue.items.iter_mut().for_each(|item| item.orig = 0);
            }
            self.items_changed();
        }
        self.save_soon();
    }

    /// Every item remembers its position before the shuffle.
    fn shuffle_items(&mut self, current: usize) {
        let order = shuffle_order(self.queue.items.len(), Some(current), random_seed());
        self.reorder(&order, current);
        for (item, position) in self.queue.items.iter_mut().zip(order) {
            item.orig = position + 1;
        }
    }

    fn reorder(&mut self, order: &[usize], current: usize) {
        self.queue.items = order
            .iter()
            .map(|&i| std::mem::take(&mut self.queue.items[i]))
            .collect();
        self.queue.index = order.iter().position(|&i| i == current);
    }

    fn items_changed(&mut self) {
        self.items_saved = false;
        self.synced_pin = None;
    }

    // ---- entries of switched-off sources

    /// Follows up on what an operation changed, once it is complete.
    fn reconcile(&mut self, lib: &mut Lib<B>) {
        self.sync_visible(lib);
        if self.was_playing != self.playing() {
            self.was_playing = self.playing();
            if self.off_entries > 0 {
                self.settle_current(lib);
                self.sync_visible(lib);
            }
            self.save_now(lib);
        }
    }

    /// The playing track stays shown while it plays, even if its source was just switched off.
    fn sync_visible(&mut self, lib: &Lib<B>) {
        let pin = self.queue.index.filter(|_| self.playing());
        if self.synced_pin == Some(pin) || (self.synced_pin.is_some() && self.off_entries == 0) {
            return;
        }
        self.synced_pin = Some(pin);
        self.visible.clear();
        self.off_entries = 0;
        for (i, item) in self.queue.items.iter().enumerate() {
            let off = lib.is_switched_off(&item.source, &item.path);
            self.off_entries += usize::from(off);
            if !off || pin == Some(i) {
                self.visible.push(i);
            }
        }
    }

    fn advance(&self, step: i32, repeat: Repeat, user: bool, lib: &Lib<B>) -> Option<usize> {
        let available: Vec<bool> = self
            .queue
            .items
            .iter()
            .map(|item| lib.is_available(&item.source, &item.path))
            .collect();
        advance_index(&available, self.queue.index?, step, repeat, user)
    }

    /// The next entry after the current one that is available and whose source is on.
    fn next_on_index(&self, lib: &Lib<B>) -> Option<usize> {
        let current = self.queue.index?;
        let playable: Vec<bool> = self
            .queue
            .items
            .iter()
            .map(|item| can_play(item, lib))
            .collect();
        advance_index(&playable, current, 1, self.queue.repeat, true)
            .filter(|&index| index != current)
    }

    /// The player as with an empty queue, while the stored entries stay in the queue.
    fn show_empty_player(&mut self, lib: &mut Lib<B>) {
        self.unload();
        lib.stop_streaming();
        self.forget_pending_start();
        self.skip_failed = false;
        self.notice_timer = Timer::Off;
        self.playback_failed = false;
        self.queue.index = None;
        self.queue.position_ms = 0;
        self.now_playing = None;
    }

    /// A current entry that is not playing and whose source is switched off moves the selection to the next available
    /// entry without starting it, or shows the empty player. With the empty player, the first available entry is
    /// selected again when one appears.
    fn settle_current(&mut self, lib: &mut Lib<B>) {
        if self.queue.items.is_empty() || self.skip_failed {
            return;
        }
        let Some(item) = self.current() else {
            if let Some(index) = self.queue.items.iter().position(|item| can_play(item, lib)) {
                self.queue.index = Some(index);
                self.prepare_current(0, lib);
                self.save_soon();
            }
            return;
        };
        if self.playing() || !lib.is_switched_off(&item.source, &item.path) {
            return;
        }
        let target = self.next_on_index(lib);
        if target.is_none() && lib.scanning() {
            return; // the index is still being built: settle again when it is complete
        }
        if self.loaded {
            lib.stop_streaming();
        }
        if target.is_some() {
            self.queue.index = target;
            self.prepare_current(0, lib);
        } else {
            self.show_empty_player(lib);
        }
        self.save_soon();
    }

    // ---- playback

    /// Shows the current entry; nothing is loaded or streamed yet.
    fn prepare_current(&mut self, position_ms: u64, lib: &Lib<B>) {
        self.skip_failed = false;
        let Some(info) = self.current().map(|item| info_of(item, lib)) else {
            return;
        };
        self.unload();
        self.forget_pending_start();
        self.now_playing = Some(info);
        self.playback_failed = false;
        self.stopped = false;
        self.queue.position_ms = position_ms;
        self.play_as_original(String::new());
    }

    fn start_current(&mut self, seek_ms: u64, lib: &mut Lib<B>) {
        self.skip_failed = false;
        self.forget_pending_start();
        let Some(mut item) = self.current().cloned() else {
            return;
        };
        self.stopped = false;
        self.unload();
        let switched_off = lib.is_switched_off(&item.source, &item.path);
        let available = lib.is_available(&item.source, &item.path);
        if !switched_off && !available && lib.scanning() {
            // The saved queue is restored before the library index is complete: wait for it instead of skipping.
            self.prepare_current(seek_ms, lib);
            self.start_after_index = true;
            return;
        }
        if switched_off || !available {
            let Some(skip) = self.next_on_index(lib) else {
                if switched_off {
                    // Nothing playable is left and no file is at fault: not an error.
                    self.show_empty_player(lib);
                    self.save_soon();
                } else {
                    self.prepare_current(0, lib);
                    self.playback_failed = true;
                }
                return;
            };
            self.queue.index = Some(skip);
            item = self.queue.items[skip].clone();
        }
        if item.source.is_empty() {
            lib.stop_streaming(); // nothing may keep downloading for the previous remote track
        }
        self.playback_failed = false;
        self.audio_reconnects = 0;
        self.now_playing = Some(info_of(&item, lib));
        self.queue.position_ms = seek_ms;
        self.play_as_original(String::new());
        // The original never plays in Data saver mode without the encoder check or the user's consent.
        match lib.playback_plan(&item.source, &item.path) {
            PlaybackPlan::CheckEncoder => {
                self.waiting_for_encoder = true;
                lib.check_encoder(&item.source);
            }
            PlaybackPlan::AskOriginal {
                source_name,
                reason,
            } => {
                self.question = Some(QualityQuestion {
                    source_name,
                    reason,
                });
            }
            PlaybackPlan::Transcode { kbps, label } => {
                self.transcode_kbps = kbps;
                self.quality_label = label;
                self.load_current(seek_ms, true, lib);
            }
            PlaybackPlan::Original { label } => {
                self.play_as_original(label);
                self.load_current(seek_ms, true, lib);
            }
        }
    }

    fn play_as_original(&mut self, label: String) {
        self.transcode_kbps = 0;
        self.quality_label = label;
        self.stream_offset = 0;
    }

    /// Opens the current entry at `position_ms` in the quality that was chosen for it.
    fn load_current(&mut self, position_ms: u64, play: bool, lib: &mut Lib<B>) {
        let Some(item) = self.current() else { return };
        let transcoded = self.transcode_kbps > 0;
        let source = if transcoded {
            lib.open_transcoded(&item.source, &item.path, self.transcode_kbps, position_ms)
        } else {
            lib.open_original(&item.source, &item.path)
        };
        let Some(source) = source else {
            return self.fail_playback();
        };
        self.stream_offset = if transcoded { position_ms } else { 0 };
        self.backend
            .load(source, if transcoded { 0 } else { position_ms }, play);
        self.loaded = true;
        self.running = play;
        self.buffering = false;
        self.stuck_checks = 0;
        self.stuck_position = None;
    }

    fn unload(&mut self) {
        self.backend.stop();
        self.loaded = false;
        self.running = false;
        self.buffering = false;
    }

    fn forget_pending_start(&mut self) {
        self.waiting_for_encoder = false;
        self.start_after_index = false;
        self.question = None;
    }

    fn resume(&mut self) {
        self.running = true;
        self.backend.play();
    }

    fn toggle(&mut self, lib: &mut Lib<B>) {
        if !self.loaded {
            self.start_current(self.queue.position_ms, lib);
        } else if self.playing() {
            self.buffering = false;
            self.running = false;
            self.backend.pause();
        } else if self.backend.status() == BackendStatus::Ended {
            self.start_current(0, lib); // paused in the moment the track ended
        } else {
            self.resume();
        }
    }

    /// Playback ends and the track is rewound; Play starts it again from 0.
    fn stop(&mut self, lib: &mut Lib<B>) {
        if !self.has_track() {
            return;
        }
        lib.stop_streaming();
        self.prepare_current(0, lib);
        self.stopped = true;
        self.save_soon();
    }

    fn next(&mut self, lib: &mut Lib<B>) {
        match self.advance(1, self.queue.repeat, true, lib) {
            None => self.stop(lib),
            Some(index) if Some(index) == self.queue.index && self.loaded => {
                self.seek(0, lib);
                if self.loaded {
                    self.buffering = false;
                    self.resume();
                }
            }
            Some(index) => {
                self.queue.index = Some(index);
                self.start_current(0, lib);
                self.save_soon();
            }
        }
    }

    fn previous(&mut self, lib: &mut Lib<B>) {
        if self.position_ms() > RESTART_THRESHOLD_MS {
            return self.seek(0, lib);
        }
        match self.advance(-1, self.queue.repeat, true, lib) {
            None => self.seek(0, lib),
            index => {
                self.queue.index = index;
                self.start_current(0, lib);
                self.save_soon();
            }
        }
    }

    fn seek_clamped(&mut self, ms: u64, lib: &mut Lib<B>) {
        let duration = self.duration_ms();
        self.seek(if duration > 0 { ms.min(duration) } else { ms }, lib);
    }

    fn seek(&mut self, ms: u64, lib: &mut Lib<B>) {
        if !self.has_track() {
            return;
        }
        if !self.loaded {
            self.queue.position_ms = ms;
        } else if self.transcode_kbps > 0 {
            self.load_current(ms, self.playing(), lib);
        } else {
            self.backend.seek(ms);
        }
    }

    fn observe_backend(&mut self, lib: &mut Lib<B>) {
        if !self.loaded {
            return;
        }
        match self.backend.status() {
            BackendStatus::Playing | BackendStatus::Paused => self.failure_streak = 0,
            BackendStatus::Ended if self.running => self.track_ended(lib),
            BackendStatus::Failed(BackendError::Resource) => {
                if !self.reconnect_audio(self.playing(), lib) {
                    self.fail_playback();
                }
            }
            BackendStatus::Failed(BackendError::Media) => self.fail_playback(),
            _ => {}
        }
    }

    fn track_ended(&mut self, lib: &mut Lib<B>) {
        match self.advance(1, self.queue.repeat, false, lib) {
            None => self.stop(lib),
            index => {
                self.queue.index = index; // may equal the current one: the track repeats
                self.start_current(0, lib);
                self.save_soon();
            }
        }
    }

    /// The output (a Bluetooth headset reconnects) or the server can disappear: reopen at the same position, a few times
    /// at most.
    fn reconnect_audio(&mut self, play: bool, lib: &mut Lib<B>) -> bool {
        if !self.loaded || self.audio_reconnects >= MAX_AUDIO_RECONNECTS {
            return false;
        }
        self.audio_reconnects += 1;
        self.load_current(self.position_ms(), play, lib);
        true
    }

    /// Playing, not waiting for the network, yet the position stands still: the audio output is gone.
    fn check_output(&mut self, lib: &mut Lib<B>) {
        let position = Some(self.backend.position_ms());
        let moved = position != self.stuck_position;
        if moved && self.stuck_position.is_some() {
            self.audio_reconnects = 0;
        }
        self.stuck_position = position;
        if moved
            || matches!(
                self.backend.status(),
                BackendStatus::Stalled | BackendStatus::Loading | BackendStatus::Ended
            )
        {
            self.stuck_checks = 0;
            return;
        }
        self.stuck_checks += 1;
        if self.stuck_checks >= STUCK_CHECKS {
            self.reconnect_audio(true, lib);
        }
    }

    fn fail_playback(&mut self) {
        if !self.has_track() || self.playback_failed {
            return;
        }
        self.unload();
        self.queue.position_ms = 0;
        self.playback_failed = true;
        self.notice_timer = Timer::Armed;
        self.skip_failed = true;
    }

    fn advance_after_failure(&mut self, lib: &mut Lib<B>) {
        if !self.playback_failed {
            return;
        }
        let Some(source) = self.current().map(|item| item.source.clone()) else {
            return;
        };
        if source != self.failure_source {
            self.failure_streak = 0;
            self.failure_source = source;
        }
        self.failure_streak += 1;
        if self.failure_streak >= MAX_FAILURES_IN_ROW {
            self.failure_streak = 0;
        } else if let Some(index) = self.advance(1, Repeat::Off, true, lib) {
            // Don't wrap or repeat a failed file, even with Repeat enabled.
            self.queue.index = Some(index);
            self.start_current(0, lib);
        }
        self.save_soon();
    }

    /// The player waited for data: pause it until the reserve is buffered, then play on.
    fn poll_buffer(&mut self, lib: &Lib<B>) {
        if self.current().is_none_or(|item| item.source.is_empty()) {
            self.buffering = false;
            return;
        }
        let state = lib.stream_state();
        let enough = !state.active || state.complete || state.ahead >= state.reserve;
        if self.buffering && enough {
            self.buffering = false;
            self.resume();
        } else if self.buffering {
            self.buffer_progress = state.ahead as f32 / state.reserve as f32;
        } else if self.running
            && !enough
            && (state.underrun || self.backend.status() == BackendStatus::Stalled)
        {
            self.buffer_progress = state.ahead as f32 / state.reserve as f32;
            self.buffering = true;
            self.running = false;
            self.backend.pause();
        }
    }

    fn save_soon(&mut self) {
        self.save_timer = Timer::Armed;
    }
}

fn can_play<S>(item: &TrackRef, lib: &(dyn PlayerLibrary<Source = S> + '_)) -> bool {
    lib.is_available(&item.source, &item.path) && !lib.is_switched_off(&item.source, &item.path)
}

fn info_of<S>(item: &TrackRef, lib: &(dyn PlayerLibrary<Source = S> + '_)) -> TrackInfo {
    lib.track_info(&item.source, &item.path)
        .filter(|info| !info.title.is_empty())
        .unwrap_or_else(|| TrackInfo {
            title: if item.title.is_empty() {
                item.path.clone()
            } else {
                item.title.clone()
            },
            artist_label: item.artist.clone(),
            missing: true,
            ..TrackInfo::default()
        })
}

fn random_seed() -> u64 {
    RandomState::new().build_hasher().finish()
}

pub fn format_time(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;
    use BackendStatus as Status;

    #[derive(Default)]
    struct FakeBackend {
        source: String,
        status: Option<Status>,
        position: u64,
        duration: Option<u64>,
        volume: f32,
    }

    impl AudioBackend for FakeBackend {
        type Source = String;
        fn load(&mut self, source: String, start_ms: u64, play: bool) {
            self.source = source;
            self.position = start_ms;
            self.status = Some(if play {
                Status::Playing
            } else {
                Status::Paused
            });
        }
        fn play(&mut self) {
            self.status = Some(Status::Playing);
        }
        fn pause(&mut self) {
            self.status = Some(Status::Paused);
        }
        fn stop(&mut self) {
            self.status = None;
            self.position = 0;
        }
        fn seek(&mut self, ms: u64) {
            self.position = ms;
        }
        fn position_ms(&self) -> u64 {
            self.position
        }
        fn duration_ms(&self) -> Option<u64> {
            self.duration
        }
        fn seekable(&self) -> bool {
            true
        }
        fn status(&self) -> Status {
            self.status.unwrap_or(Status::Idle)
        }
        fn set_volume(&mut self, volume: f32) {
            self.volume = volume;
        }
    }

    #[derive(Default)]
    struct FakeLibrary {
        scanning: bool,
        /// Sources whose tracks are not in the index.
        missing: HashSet<&'static str>,
        switched_off: HashSet<&'static str>,
        labels: HashMap<&'static str, &'static str>,
        /// Every file fails to open.
        broken: bool,
        plan: Option<PlaybackPlan>,
        attempts: Vec<String>,
        encoder_checks: usize,
        allowed: Vec<String>,
        stream: StreamState,
        stream_stops: usize,
        saved: QueueState,
        queue_saves: usize,
        position_saves: usize,
        off_queries: std::cell::Cell<usize>,
    }

    impl PlayerLibrary for FakeLibrary {
        type Source = String;
        fn scanning(&self) -> bool {
            self.scanning
        }
        fn is_available(&self, source: &str, _: &str) -> bool {
            !self.missing.contains(source) && !self.switched_off.contains(source)
        }
        fn is_switched_off(&self, source: &str, _: &str) -> bool {
            self.off_queries.set(self.off_queries.get() + 1);
            self.switched_off.contains(source)
        }
        fn track_info(&self, source: &str, path: &str) -> Option<TrackInfo> {
            self.is_available(source, path).then(|| TrackInfo {
                title: path.into(),
                source_label: self.labels.get(source).copied().unwrap_or_default().into(),
                ..TrackInfo::default()
            })
        }
        fn playback_plan(&self, _: &str, _: &str) -> PlaybackPlan {
            self.plan.clone().unwrap_or(PlaybackPlan::Original {
                label: String::new(),
            })
        }
        fn open_original(&mut self, _: &str, path: &str) -> Option<String> {
            self.attempts.push(path.into());
            (!self.broken).then(|| path.into())
        }
        fn open_transcoded(
            &mut self,
            _: &str,
            path: &str,
            kbps: u32,
            start_ms: u64,
        ) -> Option<String> {
            self.attempts.push(format!("{path}@{kbps}+{start_ms}"));
            (!self.broken).then(|| path.into())
        }
        fn check_encoder(&mut self, _: &str) {
            self.encoder_checks += 1;
        }
        fn allow_original(&mut self, source: &str) {
            self.allowed.push(source.into());
            self.plan = None;
        }
        fn stream_state(&self) -> StreamState {
            self.stream
        }
        fn stop_streaming(&mut self) {
            self.stream_stops += 1;
        }
        fn load_queue(&mut self) -> QueueState {
            self.saved.clone()
        }
        fn save_queue(&mut self, state: &QueueState, items_changed: bool) {
            self.saved = state.clone();
            if items_changed {
                self.queue_saves += 1;
            } else {
                self.position_saves += 1;
            }
        }
    }

    fn refs(entries: &[(&str, &str)]) -> Vec<TrackRef> {
        entries
            .iter()
            .map(|&(source, path)| TrackRef {
                source: source.into(),
                path: path.into(),
                ..TrackRef::default()
            })
            .collect()
    }

    struct Rig {
        player: Player<FakeBackend>,
        lib: FakeLibrary,
        now: Instant,
    }

    impl Rig {
        fn new(lib: FakeLibrary) -> Self {
            Self {
                player: Player::new(FakeBackend::default()),
                lib,
                now: Instant::now(),
            }
        }

        /// A paused queue with nothing loaded.
        fn paused(entries: &[(&str, &str)], index: usize) -> Self {
            let mut rig = Self::new(FakeLibrary {
                saved: QueueState {
                    items: refs(entries),
                    index: Some(index),
                    ..QueueState::default()
                },
                ..FakeLibrary::default()
            });
            rig.player.restore(&mut rig.lib);
            rig
        }

        fn playing(entries: &[(&str, &str)], index: usize) -> Self {
            let mut rig = Self::new(FakeLibrary::default());
            rig.player.play_queue(refs(entries), index, &mut rig.lib);
            rig
        }

        fn command(&mut self, command: Command) {
            self.player.command(command, &mut self.lib);
        }

        fn tick(&mut self, ms: u64) {
            self.now += Duration::from_millis(ms);
            self.player.tick(self.now, &mut self.lib);
        }

        fn status(&mut self, status: Status) {
            self.player.backend.status = Some(status);
        }

        fn sources_changed(&mut self) {
            self.player.sources_changed(&mut self.lib);
        }

        fn attempts(&mut self) -> Vec<String> {
            std::mem::take(&mut self.lib.attempts)
        }

        fn index(&self) -> Option<usize> {
            self.player.current_index()
        }

        fn title(&self) -> &str {
            self.player.now_playing().map_or("", |info| &info.title)
        }

        fn stored(&self) -> Vec<&str> {
            self.player
                .items()
                .iter()
                .map(|item| item.path.as_str())
                .collect()
        }

        fn shown(&self) -> Vec<&str> {
            self.player
                .visible_rows()
                .iter()
                .map(|&i| self.player.items()[i].path.as_str())
                .collect()
        }
    }

    #[test]
    fn removing_a_row_updates_rows() {
        let mut rig = Rig::paused(&[("", "first"), ("", "middle"), ("", "last")], 0);
        rig.player.remove_visible(1, &mut rig.lib);
        assert_eq!(rig.stored(), ["first", "last"]);
        assert_eq!(rig.shown(), ["first", "last"]);
        rig.player.remove_visible(7, &mut rig.lib);
        assert_eq!(rig.stored().len(), 2);
    }

    #[test]
    fn removing_the_current_track_keeps_the_play_state() {
        let mut rig = Rig::playing(&[("", "a"), ("", "b"), ("", "c")], 1);
        rig.player.remove_visible(1, &mut rig.lib);
        assert_eq!((rig.title(), rig.player.playing()), ("c", true));
        rig.command(Command::Pause);
        rig.player.remove_visible(1, &mut rig.lib);
        assert_eq!(
            (rig.title(), rig.player.playing(), rig.index()),
            ("a", false, Some(0))
        );
        rig.player.remove_visible(0, &mut rig.lib);
        assert!(!rig.player.has_track() && rig.player.now_playing().is_none());
    }

    #[test]
    fn unplayable_tracks_are_skipped_without_repeating() {
        let mut rig = Rig::new(FakeLibrary {
            broken: true,
            ..FakeLibrary::default()
        });
        rig.command(Command::SetRepeat(Repeat::One));
        rig.player.play_queue(
            refs(&[("", "segments.m4a"), ("", "truncated.m4a")]),
            0,
            &mut rig.lib,
        );
        assert!(rig.player.show_playback_error());
        assert_eq!(rig.lib.attempts.len(), 1);
        for _ in 0..5 {
            rig.tick(40);
        }
        assert_eq!(rig.attempts(), ["segments.m4a", "truncated.m4a"]);
        assert_eq!(rig.index(), Some(1));
        assert!(rig.player.playback_failed && !rig.player.playing());
    }

    #[test]
    fn skipping_stops_after_five_failures_in_a_row() {
        let paths: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
        let entries: Vec<(&str, &str)> = paths.iter().map(|path| ("S", path.as_str())).collect();
        let mut rig = Rig::new(FakeLibrary {
            broken: true,
            ..FakeLibrary::default()
        });
        rig.player.play_queue(refs(&entries), 0, &mut rig.lib);
        for _ in 0..20 {
            rig.tick(10);
        }
        assert_eq!(rig.lib.attempts.len(), 5);
        assert_eq!(rig.index(), Some(4));
        assert!(rig.player.playback_failed);
    }

    #[test]
    fn a_playable_track_resets_the_failure_streak_and_the_notice_expires() {
        let mut rig = Rig::playing(&[("S", "a"), ("S", "b")], 0);
        rig.status(Status::Failed(BackendError::Media));
        rig.tick(10);
        assert!(rig.player.playback_failed && rig.index() == Some(0));
        rig.tick(10);
        assert!(rig.index() == Some(1) && rig.player.playing() && rig.player.show_playback_error());
        assert_eq!(rig.player.failure_streak, 0);
        rig.tick(2900);
        assert!(rig.player.show_playback_error());
        rig.tick(200);
        assert!(!rig.player.show_playback_error());
    }

    #[test]
    fn state_follows_commands() {
        let mut rig = Rig::new(FakeLibrary::default());
        assert_eq!(rig.player.play_state(), PlayState::Stopped);
        rig.player
            .add_to_queue(refs(&[("", "a"), ("", "b")]), &mut rig.lib);
        assert_eq!(rig.player.play_state(), PlayState::Paused);
        assert!(rig.player.has_next() && rig.title() == "a");
        rig.command(Command::Pause);
        assert!(rig.lib.attempts.is_empty());
        rig.command(Command::Next);
        assert_eq!(
            (rig.title(), rig.player.play_state()),
            ("b", PlayState::Playing)
        );
        rig.command(Command::Play);
        assert_eq!(rig.attempts(), ["b"]);
        assert!(!rig.player.has_next());
        rig.command(Command::SetRepeat(Repeat::All));
        assert!(rig.player.has_next());
        rig.player.clear_queue(&mut rig.lib);
        assert_eq!(
            (rig.title(), rig.player.play_state()),
            ("", PlayState::Stopped)
        );
    }

    #[test]
    fn volume_is_bounded() {
        let mut rig = Rig::new(FakeLibrary::default());
        rig.command(Command::SetVolume(0.5));
        rig.command(Command::SetVolume(f32::NAN));
        assert_eq!((rig.player.volume(), rig.player.backend.volume), (0.5, 0.5));
        rig.command(Command::SetVolume(3.0));
        assert_eq!(rig.player.volume(), 1.0);
    }

    #[test]
    fn stop_rewinds_and_next_on_a_single_track_restarts_or_stops() {
        let mut rig = Rig::paused(&[("", "only")], 0);
        rig.command(Command::SeekTo(5000));
        assert_eq!(rig.player.position_ms(), 5000);
        rig.command(Command::Stop);
        assert_eq!(
            (rig.player.play_state(), rig.player.position_ms()),
            (PlayState::Stopped, 0)
        );
        assert!(rig.player.has_track());
        rig.command(Command::Toggle);
        assert_eq!(
            (rig.attempts(), rig.player.play_state()),
            (vec!["only".to_string()], PlayState::Playing)
        );

        rig.command(Command::Next);
        assert_eq!(
            (rig.player.play_state(), rig.index()),
            (PlayState::Stopped, Some(0))
        );
        assert!(rig.lib.attempts.is_empty());
        for repeat in [Repeat::All, Repeat::One] {
            rig.command(Command::Stop);
            rig.command(Command::SetRepeat(repeat));
            rig.command(Command::Next);
            assert_eq!(
                (rig.attempts(), rig.player.play_state()),
                (vec!["only".to_string()], PlayState::Playing)
            );
        }
        rig.player.backend.position = 9000;
        rig.command(Command::Next);
        assert_eq!((rig.player.position_ms(), rig.lib.attempts.len()), (0, 0)); // rewound, not loaded again
    }

    #[test]
    fn natural_end_repeats_wraps_or_stops() {
        let mut rig = Rig::new(FakeLibrary::default());
        rig.command(Command::SetRepeat(Repeat::One));
        rig.player
            .play_queue(refs(&[("", "first"), ("", "second")]), 0, &mut rig.lib);
        rig.status(Status::Ended);
        rig.tick(100);
        assert_eq!(rig.attempts(), ["first", "first"]);
        rig.command(Command::Next);
        assert_eq!(rig.index(), Some(1));
        rig.command(Command::SetRepeat(Repeat::All));
        rig.status(Status::Ended);
        rig.tick(100);
        assert_eq!(
            (rig.index(), rig.attempts()),
            (Some(0), vec!["second".into(), "first".into()])
        );

        // Pausing in the moment the track ends keeps it paused; Play starts it over.
        rig.status(Status::Ended);
        rig.command(Command::Pause);
        rig.status(Status::Ended);
        rig.tick(100);
        assert_eq!(
            (rig.player.play_state(), rig.index()),
            (PlayState::Paused, Some(0))
        );
        rig.command(Command::Play);
        assert_eq!(rig.attempts(), ["first"]);

        rig.command(Command::SetRepeat(Repeat::Off));
        rig.command(Command::Next);
        rig.player.backend.position = 2000;
        rig.status(Status::Ended);
        rig.tick(100);
        assert_eq!(
            (rig.player.play_state(), rig.index()),
            (PlayState::Stopped, Some(1))
        );
        assert_eq!(rig.player.position_ms(), 0);
    }

    #[test]
    fn previous_rewinds_after_three_seconds() {
        let mut rig = Rig::playing(&[("", "a"), ("", "b")], 1);
        rig.player.backend.position = 3001;
        rig.command(Command::Previous);
        assert_eq!((rig.index(), rig.player.position_ms()), (Some(1), 0));
        rig.command(Command::Previous);
        assert_eq!(rig.index(), Some(0));
        rig.player.backend.position = 2000;
        rig.command(Command::Previous);
        assert_eq!((rig.index(), rig.player.position_ms()), (Some(0), 0));
    }

    #[test]
    fn duration_prefers_the_indexed_milliseconds() {
        let mut rig = Rig::playing(&[("", "a")], 0);
        rig.player.backend.duration = Some(24_900);
        rig.player.now_playing = Some(TrackInfo {
            duration_secs: 25,
            indexed_duration_ms: 24_988,
            ..TrackInfo::default()
        });
        assert_eq!(rig.player.duration_ms(), 24_988);
        rig.command(Command::SeekBy(60_000));
        assert_eq!(rig.player.position_ms(), 24_988);
        rig.command(Command::SeekBy(-60_000));
        assert_eq!(rig.player.position_ms(), 0);
        rig.player.now_playing = Some(TrackInfo {
            duration_secs: 2,
            ..TrackInfo::default()
        });
        assert_eq!(rig.player.duration_ms(), 24_900);
        rig.player.backend.duration = None;
        assert_eq!(rig.player.duration_ms(), 2000);
    }

    #[test]
    fn entries_of_a_missing_source_are_skipped() {
        let mut rig = Rig::paused(&[("A", "a"), ("B", "b"), ("A", "c")], 0);
        rig.lib.missing.insert("B");
        rig.command(Command::Next);
        assert_eq!((rig.index(), rig.attempts()), (Some(2), vec!["c".into()]));
        rig.command(Command::Previous);
        assert_eq!((rig.index(), rig.attempts()), (Some(0), vec!["a".into()]));
        rig.player.jump_to_visible(1, &mut rig.lib);
        assert_eq!((rig.index(), rig.attempts()), (Some(2), vec!["c".into()]));

        // A loaded track keeps its details when its source goes away.
        rig.lib.missing.insert("A");
        rig.player.scan_changed(&mut rig.lib);
        assert_eq!((rig.title(), rig.index()), ("c", Some(2)));
        assert!(!rig.player.now_playing().unwrap().missing);
    }

    #[test]
    fn nothing_available_is_an_error_without_a_notice() {
        let mut rig = Rig::paused(&[("A", "a"), ("A", "b")], 0);
        rig.lib.missing.insert("A");
        rig.command(Command::Play);
        assert!(
            rig.player.playback_failed && rig.lib.attempts.is_empty() && rig.index() == Some(0)
        );
        rig.tick(10);
        assert_eq!(rig.index(), Some(0));
    }

    #[test]
    fn switched_off_entries_are_hidden_and_mapped_back() {
        let mut rig = Rig::paused(
            &[
                ("A", "a1"),
                ("B", "b1"),
                ("A", "a2"),
                ("B", "b2"),
                ("A", "a3"),
            ],
            0,
        );
        rig.lib.switched_off.insert("B");
        rig.sources_changed();
        assert_eq!(rig.shown(), ["a1", "a2", "a3"]);
        assert_eq!(rig.player.visible_rows(), [0, 2, 4]);
        assert_eq!(rig.stored(), ["a1", "b1", "a2", "b2", "a3"]);
        assert!(rig.player.has_next());

        rig.player.move_visible(0, 2, &mut rig.lib);
        assert_eq!(rig.shown(), ["a2", "a3", "a1"]);
        assert_eq!(rig.stored(), ["b1", "a2", "b2", "a3", "a1"]);
        assert_eq!(rig.index(), Some(4));
        rig.player.remove_visible(1, &mut rig.lib);
        assert_eq!(rig.stored(), ["b1", "a2", "b2", "a1"]);
        assert_eq!((rig.index(), rig.player.has_next()), (Some(3), false));
        rig.player.play_next_visible(0, &mut rig.lib);
        assert_eq!(rig.stored(), ["b1", "b2", "a1", "a2"]);
        assert_eq!((rig.shown(), rig.index()), (vec!["a1", "a2"], Some(2)));
        rig.player.jump_to_visible(1, &mut rig.lib);
        assert_eq!((rig.index(), rig.attempts()), (Some(3), vec!["a2".into()]));

        rig.lib.switched_off.clear();
        rig.sources_changed();
        assert_eq!(
            (rig.shown(), rig.index()),
            (vec!["b1", "b2", "a1", "a2"], Some(3))
        );
    }

    #[test]
    fn current_entry_of_a_switched_off_source_moves_on() {
        let mut rig = Rig::paused(&[("A", "a1"), ("B", "b1"), ("B", "b2"), ("A", "a2")], 1);
        assert_eq!(rig.title(), "b1");
        rig.lib.switched_off.insert("B");
        rig.sources_changed();
        assert_eq!((rig.index(), rig.title()), (Some(3), "a2"));
        assert!(rig.lib.attempts.is_empty() && !rig.player.loaded && !rig.player.playback_failed);

        rig.lib.switched_off.insert("A");
        rig.sources_changed();
        assert_eq!(
            (rig.index(), rig.title(), rig.player.play_state()),
            (None, "", PlayState::Stopped)
        );
        assert!(
            rig.shown().is_empty() && rig.stored().len() == 4 && !rig.player.show_playback_error()
        );
        rig.command(Command::Toggle);
        rig.command(Command::Next);
        rig.player.jump_to(0, &mut rig.lib);
        assert_eq!(rig.index(), None);
        assert!(rig.lib.attempts.is_empty() && !rig.player.show_playback_error());

        rig.lib.switched_off.remove("A");
        rig.sources_changed();
        assert_eq!((rig.index(), rig.title()), (Some(0), "a1"));
        assert!(rig.lib.attempts.is_empty());
    }

    #[test]
    fn playing_track_of_a_switched_off_source_plays_on_then_moves_on() {
        let mut rig = Rig::playing(&[("A", "a1"), ("B", "b1"), ("B", "b2"), ("A", "a2")], 1);
        rig.attempts();
        rig.lib.switched_off.insert("B");
        rig.sources_changed();
        assert_eq!((rig.index(), rig.title()), (Some(1), "b1"));
        assert_eq!(rig.shown(), ["a1", "b1", "a2"]);
        rig.command(Command::Pause);
        assert_eq!((rig.index(), rig.shown()), (Some(3), vec!["a1", "a2"]));
        assert!(rig.lib.attempts.is_empty() && !rig.player.playing());
    }

    #[test]
    fn restored_entry_of_a_switched_off_source_moves_on() {
        let mut rig = Rig::new(FakeLibrary {
            switched_off: ["B"].into(),
            saved: QueueState {
                items: refs(&[("B", "b1"), ("B", "b2"), ("A", "a1")]),
                index: Some(0),
                position_ms: 4000,
                ..QueueState::default()
            },
            ..FakeLibrary::default()
        });
        rig.player.restore(&mut rig.lib);
        assert_eq!(
            (rig.index(), rig.title(), rig.player.position_ms()),
            (Some(2), "a1", 0)
        );
        assert!(rig.shown().len() == 1 && rig.lib.attempts.is_empty());
    }

    #[test]
    fn switched_off_current_waits_for_the_index_when_nothing_is_known() {
        let mut rig = Rig::new(FakeLibrary {
            scanning: true,
            missing: ["A"].into(),
            switched_off: ["B"].into(),
            saved: QueueState {
                items: refs(&[("B", "b1"), ("A", "a1")]),
                index: Some(0),
                ..QueueState::default()
            },
            ..FakeLibrary::default()
        });
        rig.player.restore(&mut rig.lib);
        assert_eq!(rig.index(), Some(0));
        rig.lib.missing.clear();
        rig.lib.scanning = false;
        rig.player.scan_changed(&mut rig.lib);
        assert_eq!(rig.index(), Some(1));
    }

    #[test]
    fn queue_restores_before_the_index_is_ready_and_play_waits_for_it() {
        let mut items = refs(&[("A", "a.mp3"), ("", "b.mp3")]);
        items[0].title = "Saved title".into();
        let mut rig = Rig::new(FakeLibrary {
            scanning: true,
            missing: ["A"].into(),
            saved: QueueState {
                items,
                index: Some(0),
                position_ms: 4000,
                ..QueueState::default()
            },
            ..FakeLibrary::default()
        });
        rig.player.restore(&mut rig.lib);
        assert_eq!(
            (rig.title(), rig.player.position_ms(), rig.shown().len()),
            ("Saved title", 4000, 2)
        );
        rig.command(Command::Toggle);
        assert!(
            rig.index() == Some(0) && rig.lib.attempts.is_empty() && !rig.player.playback_failed
        );
        rig.lib.missing.clear();
        rig.lib.scanning = false;
        rig.player.scan_changed(&mut rig.lib);
        assert_eq!(
            (rig.lib.attempts.len(), rig.player.position_ms()),
            (1, 4000)
        );
        assert!(rig.player.playing());

        let label = |rig: &Rig| rig.player.now_playing().unwrap().source_label.clone();
        rig.lib.labels.insert("A", "Alternative address");
        rig.player.source_address_changed("B", &mut rig.lib);
        assert_eq!(label(&rig), "");
        rig.player.source_address_changed("A", &mut rig.lib);
        assert_eq!(label(&rig), "Alternative address");
        assert_eq!(rig.attempts(), ["a.mp3"]);
    }

    #[test]
    fn buffering_keeps_the_playing_state() {
        let mut rig = Rig::playing(&[("S", "remote"), ("", "local")], 0);
        rig.lib.stream = StreamState {
            active: true,
            underrun: true,
            ahead: 400,
            reserve: 1000,
            complete: false,
        };
        rig.tick(0);
        rig.tick(400);
        assert_eq!(
            (rig.player.buffering(), rig.player.play_state()),
            (Some(0.4), PlayState::Playing)
        );
        assert_eq!(rig.player.backend.status, Some(Status::Paused));
        rig.lib.stream.ahead = 1000;
        rig.tick(400);
        assert_eq!(
            (rig.player.buffering(), rig.player.backend.status),
            (None, Some(Status::Playing))
        );

        // Pausing while buffering stays paused when the reserve is there.
        rig.lib.stream.ahead = 0;
        rig.tick(400);
        assert!(rig.player.buffering().is_some());
        rig.command(Command::Pause);
        rig.lib.stream.complete = true;
        rig.tick(400);
        assert_eq!(rig.player.play_state(), PlayState::Paused);

        rig.lib.stream_stops = 0;
        rig.command(Command::Stop);
        assert_eq!(rig.lib.stream_stops, 1);
        // A local track cancels the download and never buffers, whatever the stale stream state says.
        rig.command(Command::Next);
        assert_eq!(rig.lib.stream_stops, 2);
        rig.lib.stream.complete = false;
        rig.tick(400);
        rig.tick(400);
        assert_eq!(rig.player.buffering(), None);
    }

    #[test]
    fn data_saver_waits_for_the_encoder_and_seeks_by_restarting() {
        let mut rig = Rig::paused(&[("S", "a"), ("S", "b")], 0);
        rig.lib.plan = Some(PlaybackPlan::CheckEncoder);
        rig.command(Command::SeekTo(7000));
        rig.command(Command::Play);
        assert!(
            rig.player.waiting_for_encoder()
                && rig.lib.encoder_checks == 1
                && rig.lib.attempts.is_empty()
        );
        rig.player.encoder_changed("other", &mut rig.lib);
        assert!(rig.lib.attempts.is_empty());
        rig.lib.plan = Some(PlaybackPlan::Transcode {
            kbps: 96,
            label: "Opus".into(),
        });
        rig.player.encoder_changed("S", &mut rig.lib);
        assert_eq!(
            (rig.attempts(), rig.player.position_ms()),
            (vec!["a@96+7000".into()], 7000)
        );
        assert_eq!(
            (rig.player.quality_label(), rig.player.transcode_kbps()),
            ("Opus", 96)
        );
        rig.player.backend.position = 500;
        assert_eq!(rig.player.position_ms(), 7500);
        rig.command(Command::Pause);
        rig.command(Command::SeekTo(1000));
        assert_eq!(
            (rig.attempts(), rig.player.position_ms()),
            (vec!["a@96+1000".into()], 1000)
        );
        assert_eq!(rig.player.play_state(), PlayState::Paused);

        // Stop ends the wait for the encoder.
        rig.lib.plan = Some(PlaybackPlan::CheckEncoder);
        rig.command(Command::Next);
        rig.command(Command::Stop);
        rig.player.encoder_changed("S", &mut rig.lib);
        assert!(rig.lib.attempts.is_empty());
    }

    #[test]
    fn original_plays_in_data_saver_only_with_consent() {
        let ask = PlaybackPlan::AskOriginal {
            source_name: "Server".into(),
            reason: "ffmpeg not found".into(),
        };
        let mut rig = Rig::paused(&[("S", "a")], 0);
        rig.lib.plan = Some(ask);
        rig.command(Command::Play);
        assert_eq!(rig.player.quality_question().unwrap().source_name, "Server");
        rig.player.answer_quality_question(false, &mut rig.lib);
        assert!(rig.lib.attempts.is_empty() && rig.lib.allowed.is_empty() && !rig.player.playing());
        rig.command(Command::Play);
        rig.player.answer_quality_question(true, &mut rig.lib);
        assert_eq!(
            (rig.attempts(), rig.lib.allowed.len()),
            (vec!["a".into()], 1)
        );
        assert!(rig.player.quality_question().is_none() && rig.player.playing());
    }

    #[test]
    fn a_lost_output_is_reopened_three_times() {
        let mut rig = Rig::playing(&[("", "a")], 0);
        rig.player.backend.position = 5000;
        for _ in 0..3 {
            rig.status(Status::Failed(BackendError::Resource));
            rig.tick(10);
            assert!(rig.player.playing() && rig.player.position_ms() == 5000);
        }
        assert_eq!(rig.attempts().len(), 4);
        rig.status(Status::Failed(BackendError::Resource));
        rig.tick(10);
        assert!(rig.player.playback_failed && rig.lib.attempts.is_empty());
    }

    #[test]
    fn a_position_that_stands_still_reopens_the_output() {
        let mut rig = Rig::playing(&[("", "a")], 0);
        rig.attempts();
        rig.player.backend.position = 5000;
        for _ in 0..7 {
            rig.tick(1000);
        }
        assert_eq!((rig.attempts().len(), rig.player.position_ms()), (1, 5000));
        for _ in 0..60 {
            rig.tick(1000);
        }
        assert_eq!(rig.attempts().len(), 2); // three in all
        rig.player.backend.position = 6000;
        rig.tick(1000);
        assert_eq!(rig.player.audio_reconnects, 0);
        rig.status(Status::Stalled);
        for _ in 0..10 {
            rig.tick(1000);
        }
        assert!(rig.lib.attempts.is_empty());
    }

    #[test]
    fn shuffle_keeps_the_current_track_first_and_can_be_undone() {
        let paths: Vec<String> = (0..50).map(|i| format!("t{i}")).collect();
        let entries: Vec<(&str, &str)> = paths.iter().map(|path| ("", path.as_str())).collect();
        let mut rig = Rig::paused(&entries, 7);
        rig.command(Command::SetShuffle(true));
        assert_eq!((rig.index(), rig.stored()[0]), (Some(0), "t7"));
        assert_ne!(
            rig.stored()[1..8],
            ["t0", "t1", "t2", "t3", "t4", "t5", "t6"]
        );
        rig.player.play_next(refs(&[("", "added")]), &mut rig.lib);
        rig.command(Command::SetShuffle(false));
        assert_eq!((rig.index(), rig.stored()[50]), (Some(7), "added"));
        assert_eq!(rig.stored()[..50], paths);
        assert!(rig.player.items().iter().all(|item| item.orig == 0));

        rig.player.play_shuffled(refs(&entries), &mut rig.lib);
        assert!(rig.player.shuffle() && rig.index() == Some(0) && rig.player.playing());
    }

    #[test]
    fn saves_are_debounced_and_write_the_items_only_when_they_changed() {
        let mut rig = Rig::new(FakeLibrary::default());
        rig.player
            .add_to_queue(refs(&[("", "a"), ("", "b")]), &mut rig.lib);
        rig.tick(0);
        rig.tick(1000);
        assert_eq!(rig.lib.queue_saves, 0); // not restored yet
        rig.player.restore(&mut rig.lib);
        rig.command(Command::SetRepeat(Repeat::All));
        rig.tick(0);
        rig.tick(900);
        assert_eq!(
            (rig.lib.queue_saves, rig.player.next_tick_in(rig.now)),
            (0, Some(Duration::from_millis(100)))
        );
        rig.tick(100);
        assert_eq!((rig.lib.queue_saves, rig.lib.position_saves), (1, 0));
        assert_eq!(rig.player.next_tick_in(rig.now), None);
        rig.command(Command::Play);
        assert_eq!((rig.lib.queue_saves, rig.lib.position_saves), (1, 1));
        rig.player.backend.position = 14_000;
        rig.tick(0);
        rig.tick(15_000);
        assert_eq!(
            (rig.lib.position_saves, rig.lib.saved.position_ms),
            (2, 14_000)
        );
        rig.player.remove_visible(1, &mut rig.lib);
        rig.player.save_now(&mut rig.lib);
        assert_eq!(rig.lib.queue_saves, 2);
    }

    #[test]
    fn a_large_queue_is_not_walked_while_it_plays() {
        let items: Vec<TrackRef> = (0..25_000)
            .map(|i| TrackRef {
                source: if i % 2 == 0 { "A" } else { "B" }.into(),
                path: format!("t{i}"),
                ..TrackRef::default()
            })
            .collect();
        let mut rig = Rig::new(FakeLibrary {
            switched_off: ["B"].into(),
            ..FakeLibrary::default()
        });
        rig.player.play_queue(items, 0, &mut rig.lib);
        assert_eq!(rig.player.visible_rows().len(), 12_500);
        rig.lib.off_queries.set(0);
        for _ in 0..100 {
            rig.tick(16);
        }
        assert_eq!(rig.lib.off_queries.get(), 0);
    }

    #[test]
    fn time_is_formatted_in_minutes() {
        assert_eq!(
            ["0:00", "1:05", "61:01"],
            [0, 65_999, 3_661_000].map(format_time)
        );
    }
}
