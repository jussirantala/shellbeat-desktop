//! What the player asks from the library.

use super::Library;
use super::remote::opener;
use super::sources::EncoderState;
use super::view::or_unknown;
use crate::audio::AudioSource;
use crate::i18n::{tr, tr_args};
use crate::index::is_in_folder;
use crate::playback::{PlaybackPlan, PlayerLibrary, StreamState, TrackInfo};
use crate::queue::QueueState;
use crate::scan_local::decode_path;
use crate::settings::{self, QualityMode, QueuePosition};
use crate::stream_cache::StreamRequest;
use crate::tags::{file_name, suffix};
use crate::transcode::{opus_kbps_for_preset, original_small_enough};

/// The wait of the decoder that counts as an underrun.
const UNDERRUN_MS: u64 = 300;

fn original() -> PlaybackPlan {
    PlaybackPlan::Original {
        label: String::new(),
    }
}

impl Library {
    /// `transcode` is a bit rate and a start in seconds.
    fn open_stream(
        &self,
        source: &str,
        path: &str,
        bytes_per_second: u64,
        transcode: Option<(u32, f64)>,
    ) -> AudioSource {
        let sessions = self.stream_sessions.clone();
        let request = StreamRequest {
            source_id: source.to_owned(),
            path: path.to_owned(),
            kbps: transcode.map(|(kbps, _)| kbps),
            start_secs: transcode.map_or(0.0, |(_, start)| start),
            bytes_per_second,
            open: opener(self.access.clone(), source, path, transcode, sessions),
        };
        AudioSource::Stream {
            job: self.stream.acquire(request),
            name_hint: match transcode {
                Some(_) => "stream.opus".to_owned(),
                None => file_name(path).to_owned(),
            },
            seekable: transcode.is_none(),
        }
    }

    fn source_label(&self, id: &str) -> String {
        if id.is_empty() {
            return tr("Local").to_owned();
        }
        let mut label = tr("SFTP").to_owned();
        if let Some(source) = self.settings.source(id) {
            label += &format!(" · {}", source.name);
            if self.access.preference.alternative_in_use(id) {
                label += &format!(" · {}", tr("Alternative address"));
            }
        }
        label
    }
}

impl PlayerLibrary for Library {
    type Source = AudioSource;

    fn scanning(&self) -> bool {
        Library::scanning(self)
    }

    fn is_available(&self, source: &str, path: &str) -> bool {
        self.view.row_of(source, path).is_some()
    }

    fn is_switched_off(&self, source: &str, path: &str) -> bool {
        if !source.is_empty() {
            return self.settings.source(source).is_some_and(|s| !s.enabled);
        }
        let mut folders = self.settings.folders.iter();
        let mut containing = folders
            .by_ref()
            .filter(|folder| is_in_folder(path, folder))
            .peekable();
        containing.peek().is_some() && !containing.any(|folder| self.folder_enabled(folder))
    }

    fn track_info(&self, source: &str, path: &str) -> Option<TrackInfo> {
        let row = self.view.row_of(source, path)?;
        let track = &self.view.tracks[row];
        let album = self.view.album(self.view.index.key_for_row(row))?;
        Some(TrackInfo {
            title: track.title.clone(),
            artist: track.artist.clone(),
            artist_label: or_unknown(&track.artist, "Unknown artist"),
            album_label: album.label.clone(),
            album_key: album.key.clone(),
            album_artist_label: album.artist_label.clone(),
            duration_secs: track.duration_secs,
            indexed_duration_ms: track.indexed_duration_ms,
            bitrate: track.bitrate,
            format: suffix(&track.path).to_uppercase(),
            source_label: self.source_label(&track.source_id),
            missing: false,
        })
    }

    fn playback_plan(&self, source: &str, path: &str) -> PlaybackPlan {
        let Some(server) = self.settings.source(source) else {
            return original();
        };
        if self.settings.quality_mode == QualityMode::Original
            || self.originals_allowed.contains(source)
        {
            return original();
        }
        if self.encoders.get(source).is_some_and(|e| e.should_retry()) {
            return PlaybackPlan::CheckEncoder;
        }
        match self.encoder_state(source) {
            EncoderState::Unknown | EncoderState::Checking => PlaybackPlan::CheckEncoder,
            EncoderState::Missing(reason) | EncoderState::Failed(reason) => {
                PlaybackPlan::AskOriginal {
                    source_name: server.name.clone(),
                    reason,
                }
            }
            EncoderState::Available => {
                let preset = usize::from(self.settings.quality_preset);
                let Some(kbps) = opus_kbps_for_preset(preset) else {
                    return original();
                };
                let track = self.view.track(source, path);
                if track.is_some_and(|t| original_small_enough(t.bitrate, kbps)) {
                    let format = suffix(path).to_uppercase();
                    let label = tr_args("%1 · Original, already small", &[&format]);
                    return PlaybackPlan::Original { label };
                }
                let label = tr_args("Opus %1 kbps · Data saver", &[&kbps.to_string()]);
                PlaybackPlan::Transcode { kbps, label }
            }
        }
    }

    fn open_original(&mut self, source: &str, path: &str) -> Option<AudioSource> {
        let track = self.view.track(source, path)?;
        if track.source_id.is_empty() {
            return Some(AudioSource::LocalFile(decode_path(&track.path)));
        }
        let bytes_per_second = if track.bitrate > 0 {
            u64::from(track.bitrate) / 8
        } else {
            let average = track.size.checked_div(track.duration_secs.into());
            average.unwrap_or(32_000)
        };
        Some(self.open_stream(&track.source_id, &track.path, bytes_per_second, None))
    }

    fn open_transcoded(
        &mut self,
        source: &str,
        path: &str,
        kbps: u32,
        start_ms: u64,
    ) -> Option<AudioSource> {
        if source.is_empty() || !self.is_available(source, path) {
            return None;
        }
        let start = start_ms as f64 / 1000.0;
        Some(self.open_stream(source, path, u64::from(kbps) * 125, Some((kbps, start))))
    }

    fn check_encoder(&mut self, source: &str) {
        Library::check_encoder(self, source);
    }

    fn allow_original(&mut self, source: &str) {
        self.originals_allowed.insert(source.to_owned());
    }

    fn stream_state(&self) -> StreamState {
        let state = self.stream.buffer_state();
        StreamState {
            active: state.active,
            complete: state.complete,
            underrun: state.waiting_ms >= UNDERRUN_MS,
            ahead: state.ahead,
            reserve: state.reserve,
        }
    }

    fn stop_streaming(&mut self) {
        self.stream.shutdown();
        self.stream_sessions.abort_sessions();
    }

    fn load_queue(&mut self) -> QueueState {
        settings::load_queue(&self.data_dir)
    }

    fn save_queue(&mut self, state: &QueueState, items_changed: bool) {
        let result = if items_changed {
            settings::save_queue(&self.data_dir, state)
        } else {
            let position = QueuePosition {
                count: state.items.len(),
                index: state.index.unwrap_or(0),
                position_ms: state.position_ms,
                shuffle: state.shuffle,
                repeat: state.repeat,
            };
            settings::save_queue_position(&self.data_dir, &position)
        };
        self.report_save(result);
    }
}
