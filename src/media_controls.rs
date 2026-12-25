//! System media controls: Now Playing on macOS, the media transport controls on Windows, nothing elsewhere.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::model::Repeat;
use crate::playback::{AudioBackend, Command, PlayState, Player};

/// The system counts the position on by itself; it hears about differences of this size, and now and then anyway.
const POSITION_STEP_MS: u64 = 1000;
const POSITION_REFRESH: Duration = Duration::from_secs(5);
/// For skip, fast-forward and rewind buttons.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
const SKIP_SECONDS: f64 = 10.0;

type Forward = Arc<dyn Fn(Command) + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
struct Track {
    title: String,
    artist: String,
    album: String,
    /// 0 when unknown.
    duration_ms: u64,
    cover: Option<PathBuf>,
}

/// What the system shows, apart from the position.
#[derive(Clone, Debug, PartialEq)]
struct State {
    track: Option<Track>,
    play: PlayState,
    /// The position moves: playing, and not waiting for data.
    running: bool,
    next: bool,
    previous: bool,
    seekable: bool,
    /// The queue holds nothing but the current track.
    alone: bool,
    repeat: Repeat,
    shuffle: bool,
}

impl State {
    fn of<B: AudioBackend>(player: &Player<B>, cover: Option<&Path>) -> Self {
        let track = player.now_playing().map(|info| Track {
            title: info.title.clone(),
            artist: info.artist_label.clone(),
            album: info.album_label.clone(),
            duration_ms: player.duration_ms(),
            cover: cover.map(Path::to_path_buf),
        });
        let play = player.play_state();
        Self {
            play,
            running: play == PlayState::Playing && player.buffering().is_none(),
            next: player.has_next(),
            previous: player.has_previous(),
            seekable: track.is_some() && player.seekable(),
            alone: player.visible_rows().len() <= 1,
            repeat: player.repeat(),
            shuffle: player.shuffle(),
            track,
        }
    }
}

struct Shown {
    state: State,
    position_ms: u64,
    at: Instant,
}

impl Shown {
    fn is_outdated(&self, state: &State, position_ms: u64, now: Instant) -> bool {
        let elapsed = if state.running {
            now.saturating_duration_since(self.at)
        } else {
            Duration::ZERO
        };
        let expected = Duration::from_millis(self.position_ms) + elapsed;
        self.state != *state
            || elapsed >= POSITION_REFRESH
            || Duration::from_millis(position_ms).abs_diff(expected)
                >= Duration::from_millis(POSITION_STEP_MS)
    }
}

pub struct MediaControls {
    /// `None` when the system refused them; the app works without.
    system: Option<platform::System>,
    shown: Option<Shown>,
}

impl MediaControls {
    /// Call on the UI thread. `hwnd` is the main window, needed on Windows only. Requests from the system go to
    /// `commands`, then `wake` is called; both may happen on another thread.
    pub fn new(
        hwnd: Option<*mut c_void>,
        commands: Sender<Command>,
        wake: impl Fn() + Send + 'static,
    ) -> Self {
        let wake = Mutex::new(wake);
        let forward = Arc::new(move |command| {
            if commands.send(command).is_ok()
                && let Ok(wake) = wake.lock()
            {
                wake();
            }
        });
        Self {
            system: platform::System::new(hwnd, forward),
            shown: None,
        }
    }

    /// Cheap enough to call on every frame: the system only hears about changes. `cover` is an image file.
    pub fn update<B: AudioBackend>(&mut self, player: &Player<B>, cover: Option<&Path>) {
        let Some(system) = &mut self.system else {
            return;
        };
        let (state, position_ms, at) = (
            State::of(player, cover),
            player.position_ms(),
            Instant::now(),
        );
        let shown = self.shown.as_ref();
        if shown.is_none_or(|shown| shown.is_outdated(&state, position_ms, at)) {
            let new_track = shown.is_none_or(|shown| shown.state.track != state.track);
            system.publish(&state, position_ms, new_track);
            self.shown = Some(Shown {
                state,
                position_ms,
                at,
            });
        }
    }
}

/// Requests of the system in its own terms; both systems number the repeat modes alike.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
mod request {
    use super::{Command, Repeat};

    pub fn seek_to(seconds: f64) -> Option<Command> {
        let ms = (seconds * 1000.0).round();
        ms.is_finite().then_some(Command::SeekTo(ms as u64))
    }

    /// Negative goes back.
    pub fn skip(seconds: f64) -> Option<Command> {
        let ms = (seconds * 1000.0).round();
        ms.is_finite().then_some(Command::SeekBy(ms as i64))
    }

    pub fn repeat_code(repeat: Repeat) -> i32 {
        match repeat {
            Repeat::Off => 0,
            Repeat::One => 1,
            Repeat::All => 2,
        }
    }

    pub fn set_repeat(code: i32) -> Option<Command> {
        [Repeat::Off, Repeat::One, Repeat::All]
            .into_iter()
            .find(|&repeat| repeat_code(repeat) == code)
            .map(Command::SetRepeat)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AnyThread, Message};
    use objc2_app_kit::NSImage;
    use objc2_core_foundation::CGSize;
    use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};
    use objc2_media_player::*;

    use super::{Command, Forward, PlayState, SKIP_SECONDS, State, request};

    pub struct System {
        info: Retained<MPNowPlayingInfoCenter>,
        commands: Retained<MPRemoteCommandCenter>,
        targets: Vec<(Retained<MPRemoteCommand>, Retained<AnyObject>)>,
        artwork: Option<Retained<MPMediaItemArtwork>>,
    }

    // SAFETY (whole module): documented calls with arguments of the documented types, made on the UI thread.
    impl System {
        pub fn new(_: Option<*mut c_void>, forward: Forward) -> Option<Self> {
            let commands = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };
            let mut system = Self {
                info: unsafe { MPNowPlayingInfoCenter::defaultCenter() },
                commands: commands.clone(),
                targets: Vec::new(),
                artwork: None,
            };
            unsafe {
                for (command, request) in [
                    (commands.playCommand(), Command::Play),
                    (commands.pauseCommand(), Command::Pause),
                    (commands.togglePlayPauseCommand(), Command::Toggle),
                    (commands.stopCommand(), Command::Stop),
                    (commands.nextTrackCommand(), Command::Next),
                    (commands.previousTrackCommand(), Command::Previous),
                ] {
                    system.on(&command, &forward, move |_| Some(request));
                }
                system.on(
                    &commands.changePlaybackPositionCommand(),
                    &forward,
                    |event| {
                        let event = event.downcast_ref::<MPChangePlaybackPositionCommandEvent>()?;
                        request::seek_to(event.positionTime())
                    },
                );
                for (command, sign) in [
                    (commands.skipForwardCommand(), 1.0),
                    (commands.skipBackwardCommand(), -1.0),
                ] {
                    let interval = NSNumber::new_f64(SKIP_SECONDS);
                    command.setPreferredIntervals(&NSArray::from_retained_slice(&[interval]));
                    system.on(&command, &forward, move |event| {
                        let event = event.downcast_ref::<MPSkipIntervalCommandEvent>()?;
                        request::skip(sign * event.interval())
                    });
                }
                system.on(&commands.changeRepeatModeCommand(), &forward, |event| {
                    let event = event.downcast_ref::<MPChangeRepeatModeCommandEvent>()?;
                    request::set_repeat(event.repeatType().0.try_into().ok()?)
                });
                system.on(&commands.changeShuffleModeCommand(), &forward, |event| {
                    let event = event.downcast_ref::<MPChangeShuffleModeCommandEvent>()?;
                    Some(Command::SetShuffle(
                        event.shuffleType() != MPShuffleType::Off,
                    ))
                });
            }
            Some(system)
        }

        fn on(
            &mut self,
            command: &MPRemoteCommand,
            forward: &Forward,
            request: impl Fn(&MPRemoteCommandEvent) -> Option<Command> + 'static,
        ) {
            let forward = forward.clone();
            let handler = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
                match request(unsafe { event.as_ref() }) {
                    Some(command) => {
                        forward(command);
                        MPRemoteCommandHandlerStatus::Success
                    }
                    None => MPRemoteCommandHandlerStatus::CommandFailed,
                }
            });
            let target = unsafe { command.addTargetWithHandler(&handler) };
            self.targets.push((command.retain(), target));
        }

        pub fn publish(&mut self, state: &State, position_ms: u64, new_track: bool) {
            if new_track {
                let cover = state.track.as_ref().and_then(|track| track.cover.as_ref());
                self.artwork = cover.and_then(|path| artwork(path));
            }
            let info = self.describe(state, position_ms);
            let (commands, some) = (&self.commands, state.track.is_some());
            unsafe {
                self.info.setNowPlayingInfo(info.as_deref());
                self.info.setPlaybackState(match state.play {
                    PlayState::Playing => MPNowPlayingPlaybackState::Playing,
                    PlayState::Paused => MPNowPlayingPlaybackState::Paused,
                    PlayState::Stopped => MPNowPlayingPlaybackState::Stopped,
                });
                commands.playCommand().setEnabled(some);
                commands.pauseCommand().setEnabled(some);
                commands.togglePlayPauseCommand().setEnabled(some);
                let stoppable = some && state.play != PlayState::Stopped;
                commands.stopCommand().setEnabled(stoppable);
                commands.nextTrackCommand().setEnabled(state.next);
                commands.previousTrackCommand().setEnabled(state.previous);
                let position = commands.changePlaybackPositionCommand();
                position.setEnabled(state.seekable);
                // Enabled skip commands can take the place of the next and previous buttons.
                let skip = state.seekable && state.alone;
                commands.skipForwardCommand().setEnabled(skip);
                commands.skipBackwardCommand().setEnabled(skip);
                let repeat = commands.changeRepeatModeCommand();
                repeat.setEnabled(some);
                repeat.setCurrentRepeatType(MPRepeatType(
                    request::repeat_code(state.repeat) as isize
                ));
                let shuffle = commands.changeShuffleModeCommand();
                shuffle.setEnabled(some);
                shuffle.setCurrentShuffleType(if state.shuffle {
                    MPShuffleType::Items
                } else {
                    MPShuffleType::Off
                });
            }
        }

        fn describe(
            &self,
            state: &State,
            position_ms: u64,
        ) -> Option<Retained<NSDictionary<NSString, AnyObject>>> {
            let track = state.track.as_ref()?;
            let number = |value: f64| Retained::<AnyObject>::from(NSNumber::new_f64(value));
            let mut entries = unsafe {
                vec![
                    (
                        MPNowPlayingInfoPropertyElapsedPlaybackTime,
                        number(position_ms as f64 / 1000.0),
                    ),
                    (
                        MPNowPlayingInfoPropertyPlaybackRate,
                        number(f64::from(u8::from(state.running))),
                    ),
                ]
            };
            for (key, text) in unsafe {
                [
                    (MPMediaItemPropertyTitle, &track.title),
                    (MPMediaItemPropertyArtist, &track.artist),
                    (MPMediaItemPropertyAlbumTitle, &track.album),
                ]
            } {
                if !text.is_empty() {
                    entries.push((key, NSString::from_str(text).into()));
                }
            }
            if track.duration_ms > 0 {
                let duration = number(track.duration_ms as f64 / 1000.0);
                entries.push((unsafe { MPMediaItemPropertyPlaybackDuration }, duration));
            }
            if let Some(artwork) = self.artwork.clone() {
                entries.push((unsafe { MPMediaItemPropertyArtwork }, artwork.into()));
            }
            let (keys, values): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
            Some(NSDictionary::from_retained_objects(&keys, &values))
        }
    }

    impl Drop for System {
        fn drop(&mut self) {
            unsafe {
                for (command, target) in &self.targets {
                    command.setEnabled(false);
                    command.removeTarget(Some(target));
                }
                self.info.setNowPlayingInfo(None);
                self.info
                    .setPlaybackState(MPNowPlayingPlaybackState::Stopped);
            }
        }
    }

    fn artwork(path: &Path) -> Option<Retained<MPMediaItemArtwork>> {
        let path = NSString::from_str(path.to_str()?);
        let image = NSImage::initWithContentsOfFile(NSImage::alloc(), &path)?;
        let size = image.size();
        let handler = RcBlock::new(move |_: CGSize| NonNull::from(&*image));
        Some(unsafe {
            MPMediaItemArtwork::initWithBoundsSize_requestHandler(
                MPMediaItemArtwork::alloc(),
                size,
                &handler,
            )
        })
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::path::Path;
    use std::time::Duration;

    use windows::Foundation::{TimeSpan, TypedEventHandler};
    use windows::Media::*;
    use windows::Storage::{StorageFile, Streams::RandomAccessStreamReference};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
    use windows::core::{HSTRING, Ref, Result, factory};

    use super::{Command, Forward, PlayState, SKIP_SECONDS, State, request};

    pub struct System(SystemMediaTransportControls);

    impl System {
        pub fn new(hwnd: Option<*mut c_void>, forward: Forward) -> Option<Self> {
            Self::connect(HWND(hwnd?), forward).ok()
        }

        fn connect(hwnd: HWND, forward: Forward) -> Result<Self> {
            let interop: ISystemMediaTransportControlsInterop =
                factory::<SystemMediaTransportControls, _>()?;
            // SAFETY: a stale window handle gives an error.
            let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }?;

            let send = forward.clone();
            controls.ButtonPressed(&TypedEventHandler::new(
                move |_, args: Ref<SystemMediaTransportControlsButtonPressedEventArgs>| {
                    if let Some(command) = command_for(args.ok()?.Button()?) {
                        send(command);
                    }
                    Ok(())
                },
            ))?;
            let send = forward.clone();
            controls.PlaybackPositionChangeRequested(&TypedEventHandler::new(
                move |_, args: Ref<PlaybackPositionChangeRequestedEventArgs>| {
                    let ticks = args.ok()?.RequestedPlaybackPosition()?.Duration;
                    if let Some(command) = request::seek_to(ticks as f64 / 1e7) {
                        send(command);
                    }
                    Ok(())
                },
            ))?;
            let send = forward.clone();
            controls.AutoRepeatModeChangeRequested(&TypedEventHandler::new(
                move |_, args: Ref<AutoRepeatModeChangeRequestedEventArgs>| {
                    let mode = args.ok()?.RequestedAutoRepeatMode()?;
                    if let Some(command) = request::set_repeat(mode.0) {
                        send(command);
                    }
                    Ok(())
                },
            ))?;
            controls.ShuffleEnabledChangeRequested(&TypedEventHandler::new(
                move |_, args: Ref<ShuffleEnabledChangeRequestedEventArgs>| {
                    forward(Command::SetShuffle(args.ok()?.RequestedShuffleEnabled()?));
                    Ok(())
                },
            ))?;
            Ok(Self(controls))
        }

        pub fn publish(&mut self, state: &State, position_ms: u64, new_track: bool) {
            if new_track {
                let _ = self.publish_track(state);
            }
            let _ = self.publish_state(state);
            let _ = self.publish_timeline(state, position_ms);
        }

        fn publish_track(&self, state: &State) -> Result<()> {
            let display = self.0.DisplayUpdater()?;
            display.ClearAll()?;
            if let Some(track) = &state.track {
                display.SetType(MediaPlaybackType::Music)?;
                let music = display.MusicProperties()?;
                music.SetTitle(&HSTRING::from(&track.title))?;
                music.SetArtist(&HSTRING::from(&track.artist))?;
                music.SetAlbumTitle(&HSTRING::from(&track.album))?;
                let cover = track.cover.as_deref().and_then(|path| thumbnail(path).ok());
                display.SetThumbnail(cover.as_ref())?;
            }
            display.Update()
        }

        fn publish_state(&self, state: &State) -> Result<()> {
            let (controls, some) = (&self.0, state.track.is_some());
            controls.SetPlaybackStatus(match state.play {
                _ if !some => MediaPlaybackStatus::Closed,
                PlayState::Playing => MediaPlaybackStatus::Playing,
                PlayState::Paused => MediaPlaybackStatus::Paused,
                PlayState::Stopped => MediaPlaybackStatus::Stopped,
            })?;
            controls.SetIsPlayEnabled(some)?;
            controls.SetIsPauseEnabled(some)?;
            controls.SetIsStopEnabled(some && state.play != PlayState::Stopped)?;
            controls.SetIsNextEnabled(state.next)?;
            controls.SetIsPreviousEnabled(state.previous)?;
            controls.SetIsFastForwardEnabled(state.seekable)?;
            controls.SetIsRewindEnabled(state.seekable)?;
            controls.SetAutoRepeatMode(MediaPlaybackAutoRepeatMode(request::repeat_code(
                state.repeat,
            )))?;
            controls.SetShuffleEnabled(state.shuffle)?;
            controls.SetIsEnabled(some)
        }

        fn publish_timeline(&self, state: &State, position_ms: u64) -> Result<()> {
            let duration_ms = state.track.as_ref().map_or(0, |track| track.duration_ms);
            let span = |ms| TimeSpan::from(Duration::from_millis(ms));
            let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
            timeline.SetEndTime(span(duration_ms))?;
            timeline.SetMaxSeekTime(span(if state.seekable { duration_ms } else { 0 }))?;
            timeline.SetPosition(span(position_ms.min(duration_ms)))?;
            self.0.UpdateTimelineProperties(&timeline)
        }
    }

    impl Drop for System {
        fn drop(&mut self) {
            let _ = self.0.SetIsEnabled(false);
        }
    }

    fn command_for(button: SystemMediaTransportControlsButton) -> Option<Command> {
        use SystemMediaTransportControlsButton as Button;
        match button {
            Button::Play => Some(Command::Play),
            Button::Pause => Some(Command::Pause),
            Button::Stop => Some(Command::Stop),
            Button::Next => Some(Command::Next),
            Button::Previous => Some(Command::Previous),
            Button::FastForward => request::skip(SKIP_SECONDS),
            Button::Rewind => request::skip(-SKIP_SECONDS),
            _ => None,
        }
    }

    fn thumbnail(path: &Path) -> Result<RandomAccessStreamReference> {
        // WinRT does not accept forward slashes.
        let path = HSTRING::from(path.to_string_lossy().replace('/', "\\"));
        let file = StorageFile::GetFileFromPathAsync(&path)?.join()?;
        RandomAccessStreamReference::CreateFromFile(&file)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn buttons_become_commands() {
            use SystemMediaTransportControlsButton as Button;
            for (button, command) in [
                (Button::Play, Some(Command::Play)),
                (Button::Pause, Some(Command::Pause)),
                (Button::Stop, Some(Command::Stop)),
                (Button::Next, Some(Command::Next)),
                (Button::Previous, Some(Command::Previous)),
                (Button::FastForward, Some(Command::SeekBy(10_000))),
                (Button::Rewind, Some(Command::SeekBy(-10_000))),
                (Button::Record, None),
            ] {
                assert_eq!(command_for(button), command);
            }
        }

        #[test]
        fn repeat_codes_are_those_of_windows() {
            use crate::model::Repeat;
            for (repeat, mode) in [
                (Repeat::Off, MediaPlaybackAutoRepeatMode::None),
                (Repeat::One, MediaPlaybackAutoRepeatMode::Track),
                (Repeat::All, MediaPlaybackAutoRepeatMode::List),
            ] {
                assert_eq!(request::repeat_code(repeat), mode.0);
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use std::ffi::c_void;

    use super::{Forward, State};

    pub struct System;

    impl System {
        pub fn new(_: Option<*mut c_void>, _: Forward) -> Option<Self> {
            None
        }

        pub fn publish(&mut self, _: &State, _: u64, _: bool) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TrackRef;
    use crate::playback::{BackendStatus, PlaybackPlan, PlayerLibrary, StreamState, TrackInfo};
    use crate::queue::QueueState;

    struct Silent;

    impl AudioBackend for Silent {
        type Source = ();
        fn load(&mut self, (): (), _: u64, _: bool) {}
        fn play(&mut self) {}
        fn pause(&mut self) {}
        fn stop(&mut self) {}
        fn seek(&mut self, _: u64) {}
        fn position_ms(&self) -> u64 {
            0
        }
        fn duration_ms(&self) -> Option<u64> {
            None
        }
        fn seekable(&self) -> bool {
            false
        }
        fn status(&self) -> BackendStatus {
            BackendStatus::Playing
        }
        fn set_volume(&mut self, _: f32) {}
    }

    struct Shelf;

    impl PlayerLibrary for Shelf {
        type Source = ();
        fn scanning(&self) -> bool {
            false
        }
        fn is_available(&self, _: &str, _: &str) -> bool {
            true
        }
        fn is_switched_off(&self, _: &str, _: &str) -> bool {
            false
        }
        fn track_info(&self, _: &str, path: &str) -> Option<TrackInfo> {
            Some(TrackInfo {
                title: path.into(),
                artist_label: "Artist".into(),
                album_label: "Album".into(),
                indexed_duration_ms: 90_000,
                ..TrackInfo::default()
            })
        }
        fn playback_plan(&self, _: &str, _: &str) -> PlaybackPlan {
            PlaybackPlan::Original {
                label: String::new(),
            }
        }
        fn open_original(&mut self, _: &str, _: &str) -> Option<()> {
            Some(())
        }
        fn open_transcoded(&mut self, _: &str, _: &str, _: u32, _: u64) -> Option<()> {
            None
        }
        fn check_encoder(&mut self, _: &str) {}
        fn allow_original(&mut self, _: &str) {}
        fn stream_state(&self) -> StreamState {
            StreamState::default()
        }
        fn stop_streaming(&mut self) {}
        fn load_queue(&mut self) -> QueueState {
            QueueState::default()
        }
        fn save_queue(&mut self, _: &QueueState, _: bool) {}
    }

    fn player(paths: &[&str]) -> Player<Silent> {
        let mut player = Player::new(Silent);
        let items = paths.iter().map(|&path| TrackRef {
            path: path.into(),
            ..TrackRef::default()
        });
        player.play_queue(items.collect(), 0, &mut Shelf);
        player
    }

    #[test]
    fn the_player_state_is_published() {
        let mut player = player(&["one", "two"]);
        let cover = Path::new("cover.png");
        let state = State::of(&player, Some(cover));
        let expected = State {
            track: Some(Track {
                title: "one".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_ms: 90_000,
                cover: Some(cover.into()),
            }),
            play: PlayState::Playing,
            running: true,
            next: true,
            previous: true,
            seekable: false,
            alone: false,
            repeat: Repeat::Off,
            shuffle: false,
        };
        assert_eq!(state, expected);

        player.command(Command::Next, &mut Shelf);
        assert!(!State::of(&player, None).next);
        player.command(Command::SetRepeat(Repeat::All), &mut Shelf);
        player.command(Command::SetShuffle(true), &mut Shelf);
        player.command(Command::Pause, &mut Shelf);
        let state = State::of(&player, None);
        assert!(state.next && state.shuffle && !state.running);
        assert_eq!((state.repeat, state.play), (Repeat::All, PlayState::Paused));
        assert_eq!(state.track.unwrap().cover, None);

        player.command(Command::Stop, &mut Shelf);
        assert_eq!(State::of(&player, None).play, PlayState::Stopped);
        player.clear_queue(&mut Shelf);
        let state = State::of(&player, Some(cover));
        assert_eq!((state.track, state.play), (None, PlayState::Stopped));
        assert!(!state.next && !state.previous && !state.seekable);
    }

    #[test]
    fn a_single_track_is_alone_in_the_queue() {
        assert!(State::of(&player(&["one"]), None).alone);
    }

    #[test]
    fn the_system_hears_only_about_changes() {
        let state = State::of(&player(&["one", "two"]), None);
        let at = Instant::now();
        let after = |ms| at + Duration::from_millis(ms);
        let mut shown = Shown {
            state: state.clone(),
            position_ms: 10_000,
            at,
        };
        assert!(!shown.is_outdated(&state, 12_000, after(2000)));
        assert!(!shown.is_outdated(&state, 11_001, after(2000)));
        assert!(shown.is_outdated(&state, 11_000, after(2000)), "stalled");
        assert!(shown.is_outdated(&state, 40_000, after(2000)), "seek");
        assert!(shown.is_outdated(&state, 15_000, after(5000)), "refresh");

        let paused = State {
            running: false,
            ..state.clone()
        };
        assert!(shown.is_outdated(&paused, 10_000, at));
        shown.state = paused.clone();
        assert!(!shown.is_outdated(&paused, 10_000, after(60_000)));
        assert!(shown.is_outdated(&paused, 9000, after(60_000)));
    }

    #[test]
    fn system_requests_become_commands() {
        assert_eq!(request::seek_to(1.5), Some(Command::SeekTo(1500)));
        assert_eq!(request::seek_to(-3.0), Some(Command::SeekTo(0)));
        assert_eq!(request::seek_to(f64::NAN), None);
        assert_eq!(request::seek_to(f64::INFINITY), None);
        assert_eq!(request::skip(-10.0), Some(Command::SeekBy(-10_000)));
        assert_eq!(request::skip(f64::NAN), None);
        for repeat in [Repeat::Off, Repeat::One, Repeat::All] {
            let code = request::repeat_code(repeat);
            assert_eq!(request::set_repeat(code), Some(Command::SetRepeat(repeat)));
        }
        assert_eq!(request::set_repeat(3), None);
        assert_eq!(request::set_repeat(-1), None);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_refusal_does_not_matter() {
        for hwnd in [None, Some(std::ptr::null_mut())] {
            let mut controls = MediaControls::new(hwnd, std::sync::mpsc::channel().0, || {});
            controls.update(&player(&["one"]), None);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn repeat_codes_are_those_of_macos() {
        use objc2_media_player::MPRepeatType;
        for (repeat, mode) in [
            (Repeat::Off, MPRepeatType::Off),
            (Repeat::One, MPRepeatType::One),
            (Repeat::All, MPRepeatType::All),
        ] {
            assert_eq!(request::repeat_code(repeat) as isize, mode.0);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "takes over Now Playing on this Mac for a moment"]
    fn now_playing_can_be_read_back() {
        use objc2_core_foundation::CGSize;
        use objc2_foundation::{NSNumber, NSString};
        use objc2_media_player::*;

        let dir = tempfile::tempdir().unwrap();
        let cover = dir.path().join("ä cover.png");
        image::RgbImage::new(40, 20).save(&cover).unwrap();
        let mut player = player(&["one", "two"]);
        let mut controls = MediaControls::new(None, std::sync::mpsc::channel().0, || {});
        unsafe {
            let center = MPNowPlayingInfoCenter::defaultCenter();
            let commands = MPRemoteCommandCenter::sharedCommandCenter();
            let number = |key: &NSString| {
                let value = center.nowPlayingInfo().unwrap().objectForKey(key);
                value.unwrap().downcast::<NSNumber>().unwrap().as_f64()
            };

            controls.update(&player, Some(&cover));
            let info = center.nowPlayingInfo().unwrap();
            let title = info.objectForKey(MPMediaItemPropertyTitle).unwrap();
            assert_eq!(title.downcast::<NSString>().unwrap().to_string(), "one");
            assert_eq!(number(MPMediaItemPropertyPlaybackDuration), 90.0);
            assert_eq!(number(MPNowPlayingInfoPropertyElapsedPlaybackTime), 0.0);
            assert_eq!(number(MPNowPlayingInfoPropertyPlaybackRate), 1.0);
            let artwork = info.objectForKey(MPMediaItemPropertyArtwork).unwrap();
            let artwork = artwork.downcast::<MPMediaItemArtwork>().unwrap();
            let image = artwork.imageWithSize(CGSize::new(40.0, 20.0)).unwrap();
            assert_eq!(image.size(), CGSize::new(40.0, 20.0));
            assert_eq!(center.playbackState(), MPNowPlayingPlaybackState::Playing);
            assert!(commands.nextTrackCommand().isEnabled());
            assert!(!commands.changePlaybackPositionCommand().isEnabled());

            player.command(Command::Next, &mut Shelf);
            player.command(Command::SetRepeat(Repeat::One), &mut Shelf);
            player.command(Command::SetShuffle(true), &mut Shelf);
            player.command(Command::Pause, &mut Shelf);
            controls.update(&player, None);
            let info = center.nowPlayingInfo().unwrap();
            assert!(info.objectForKey(MPMediaItemPropertyArtwork).is_none());
            assert_eq!(number(MPNowPlayingInfoPropertyPlaybackRate), 0.0);
            assert_eq!(center.playbackState(), MPNowPlayingPlaybackState::Paused);
            let repeat = commands.changeRepeatModeCommand();
            assert_eq!(repeat.currentRepeatType(), MPRepeatType::One);
            let shuffle = commands.changeShuffleModeCommand();
            assert_eq!(shuffle.currentShuffleType(), MPShuffleType::Items);

            player.clear_queue(&mut Shelf);
            controls.update(&player, None);
            assert!(center.nowPlayingInfo().is_none());
            assert!(!commands.playCommand().isEnabled());
        }
    }
}
