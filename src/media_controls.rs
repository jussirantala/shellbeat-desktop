//! System media controls: Now Playing on macOS, the media transport controls on Windows, nothing elsewhere.

#[cfg(any(target_os = "macos", windows))]
pub use system::MediaControls;

#[cfg(not(any(target_os = "macos", windows)))]
pub use none::MediaControls;

#[cfg(not(any(target_os = "macos", windows)))]
mod none {
    use std::{ffi::c_void, path::Path, sync::mpsc::Sender};

    use crate::playback::{AudioBackend, Command, Player};

    pub struct MediaControls;

    impl MediaControls {
        pub fn new(
            _: Option<*mut c_void>,
            _: Sender<Command>,
            _: impl Fn() + Send + 'static,
        ) -> Self {
            Self
        }

        pub fn update<B: AudioBackend>(&mut self, _: &Player<B>, _: Option<&Path>) {}
    }
}

#[cfg(any(target_os = "macos", windows))]
mod system {
    use std::ffi::c_void;
    use std::path::Path;
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    use souvlaki::{
        MediaControlEvent, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
        SeekDirection,
    };

    use crate::playback::{AudioBackend, Command, PlayState, Player};

    /// For the fast-forward and rewind buttons, which name no amount.
    const SEEK_STEP: Duration = Duration::from_secs(10);
    const POSITION_STEP_MS: u64 = 1000;

    #[derive(Default, PartialEq)]
    struct Metadata {
        title: String,
        artist: String,
        album: String,
        duration_ms: u64,
        cover_url: Option<String>,
    }

    pub struct MediaControls {
        /// `None` when the system refused them; the app works without.
        controls: Option<souvlaki::MediaControls>,
        metadata: Metadata,
        playback: Option<(PlayState, u64)>,
        #[cfg(target_os = "macos")]
        shuffle: Option<bool>,
    }

    impl MediaControls {
        /// Call on the UI thread. `hwnd` is the main window, needed on Windows only. Requests from the system go to
        /// `commands`, then `wake` is called; both may happen on another thread.
        pub fn new(
            hwnd: Option<*mut c_void>,
            commands: Sender<Command>,
            wake: impl Fn() + Send + 'static,
        ) -> Self {
            let controls = if cfg!(windows) && hwnd.is_none() {
                None // souvlaki panics without a window
            } else {
                let config = PlatformConfig {
                    display_name: "Shellbeat",
                    dbus_name: "shellbeat",
                    hwnd,
                };
                souvlaki::MediaControls::new(config)
                    .ok()
                    .and_then(|mut controls| {
                        let forward = move |event| {
                            if let Some(command) = command_for(event)
                                && commands.send(command).is_ok()
                            {
                                wake();
                            }
                        };
                        controls.attach(forward).ok().map(|()| controls)
                    })
            };
            Self {
                controls,
                metadata: Metadata::default(),
                playback: None,
                #[cfg(target_os = "macos")]
                shuffle: None,
            }
        }

        /// Cheap enough to call on every frame: the system only hears about changes. `cover` is an image file.
        pub fn update<B: AudioBackend>(&mut self, player: &Player<B>, cover: Option<&Path>) {
            let Some(controls) = &mut self.controls else {
                return;
            };
            let metadata = player
                .now_playing()
                .map_or_else(Metadata::default, |info| Metadata {
                    title: info.title.clone(),
                    artist: info.artist_label.clone(),
                    album: info.album_label.clone(),
                    duration_ms: player.duration_ms(),
                    cover_url: cover.map(file_url),
                });
            if metadata != self.metadata {
                // Windows publishes nothing at all when it cannot read the cover.
                if publish(controls, &metadata, metadata.cover_url.as_deref()).is_err() {
                    let _ = publish(controls, &metadata, None);
                }
                self.metadata = metadata;
                self.playback = None; // macOS drops the position together with the old metadata
            }

            let (state, position) = (player.play_state(), player.position_ms());
            if self
                .playback
                .is_none_or(|(s, p)| s != state || p.abs_diff(position) >= POSITION_STEP_MS)
            {
                let progress = Some(MediaPosition(Duration::from_millis(position)));
                let _ = controls.set_playback(match state {
                    PlayState::Stopped => MediaPlayback::Stopped,
                    PlayState::Playing => MediaPlayback::Playing { progress },
                    PlayState::Paused => MediaPlayback::Paused { progress },
                });
                self.playback = Some((state, position));
            }

            #[cfg(target_os = "macos")]
            if self.shuffle != Some(player.shuffle()) {
                self.shuffle = Some(player.shuffle());
                let _ = controls.set_shuffle(self.shuffle);
            }
        }
    }

    fn publish(
        controls: &mut souvlaki::MediaControls,
        metadata: &Metadata,
        cover_url: Option<&str>,
    ) -> Result<(), souvlaki::Error> {
        // Windows keeps the old text of a field that is left out.
        fn text(value: &str) -> Option<&str> {
            (cfg!(windows) || !value.is_empty()).then_some(value)
        }
        controls.set_metadata(MediaMetadata {
            title: text(&metadata.title),
            artist: text(&metadata.artist),
            album: text(&metadata.album),
            cover_url,
            duration: (metadata.duration_ms > 0)
                .then(|| Duration::from_millis(metadata.duration_ms)),
        })
    }

    fn command_for(event: MediaControlEvent) -> Option<Command> {
        Some(match event {
            MediaControlEvent::Play => Command::Play,
            MediaControlEvent::Pause => Command::Pause,
            MediaControlEvent::Toggle => Command::Toggle,
            MediaControlEvent::Next => Command::Next,
            MediaControlEvent::Previous => Command::Previous,
            MediaControlEvent::Stop => Command::Stop,
            MediaControlEvent::Seek(direction) => seek_by(direction, SEEK_STEP),
            MediaControlEvent::SeekBy(direction, amount) => seek_by(direction, amount),
            MediaControlEvent::SetPosition(position) => Command::SeekTo(millis(position.0)),
            MediaControlEvent::SetVolume(volume) => Command::SetVolume(volume as f32),
            MediaControlEvent::SetShuffle(on) => Command::SetShuffle(on),
            _ => return None,
        })
    }

    fn seek_by(direction: SeekDirection, amount: Duration) -> Command {
        let ms = i64::try_from(amount.as_millis()).unwrap_or(i64::MAX);
        Command::SeekBy(if direction == SeekDirection::Forward {
            ms
        } else {
            -ms
        })
    }

    fn millis(duration: Duration) -> u64 {
        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
    }

    /// souvlaki passes what follows `file://` to Windows as a plain path; macOS parses a real URL.
    #[cfg(windows)]
    fn file_url(path: &Path) -> String {
        format!("file://{}", path.display().to_string().replace('/', "\\"))
    }

    #[cfg(target_os = "macos")]
    fn file_url(path: &Path) -> String {
        use std::fmt::Write;
        use std::os::unix::ffi::OsStrExt;
        let mut url = String::from("file://");
        for &byte in path.as_os_str().as_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                url.push(char::from(byte));
            } else {
                let _ = write!(url, "%{byte:02X}");
            }
        }
        url
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn system_requests_become_commands() {
            let cases = [
                (MediaControlEvent::Toggle, Some(Command::Toggle)),
                (
                    MediaControlEvent::Seek(SeekDirection::Backward),
                    Some(Command::SeekBy(-10_000)),
                ),
                (
                    MediaControlEvent::SeekBy(SeekDirection::Forward, Duration::from_millis(1500)),
                    Some(Command::SeekBy(1500)),
                ),
                (
                    MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs(3))),
                    Some(Command::SeekTo(3000)),
                ),
                (
                    MediaControlEvent::SetPosition(MediaPosition(Duration::MAX)),
                    Some(Command::SeekTo(u64::MAX)),
                ),
                (MediaControlEvent::Quit, None),
            ];
            for (event, command) in cases {
                assert_eq!(command_for(event), command);
            }
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn cover_paths_are_percent_encoded() {
            assert_eq!(
                file_url(Path::new("/a b/ä%.jpg")),
                "file:///a%20b/%C3%A4%25.jpg"
            );
        }

        #[cfg(windows)]
        #[test]
        fn cover_paths_stay_plain() {
            assert_eq!(
                file_url(Path::new("C:\\a b/c.jpg")),
                "file://C:\\a b\\c.jpg"
            );
        }
    }
}
