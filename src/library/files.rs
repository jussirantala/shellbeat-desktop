//! Saving a copy of a track, and lyrics.

use std::path::{Component, Path};
use std::sync::Arc;

use super::remote::{Access, Cancel, opener};
use super::{EncoderState, Library, LibraryEvent, Message};
use crate::download::{self, Convert, Input, Outcome};
use crate::i18n::{number, tr, tr_args};
use crate::index::is_in_folder;
use crate::lyrics::{LyricsResult, find_lyrics};
use crate::scan_local::decode_path;
use crate::ssh;
use crate::tags::{file_name, suffix};
use crate::transcode::{Codec, ffmpeg_mp3_command, mp3_kbps_for_original};

/// The running download or the last one.
pub struct Download {
    pub file_name: String,
    pub mp3: bool,
    pub state: DownloadState,
    source: String,
    path: String,
    cancel: Arc<Cancel>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DownloadState {
    /// The finished fraction, `None` while connecting.
    Running(Option<f64>),
    Saved,
    /// Why, ready to show.
    Failed(String),
}

/// The formats a track can be saved in, ready to show.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadFormats {
    /// Such as "Original (FLAC, 1,411 kbps)".
    pub original: String,
    /// Such as "MP3 (320 kbps)", when the server can convert the track.
    pub mp3: Option<String>,
    /// Whether it can is not known yet.
    pub checking: bool,
}

impl Library {
    pub fn can_download(&self, source: &str, path: &str) -> bool {
        self.view.row_of(source, path).is_some()
            && if source.is_empty() {
                self.enabled_folders().any(|f| is_in_folder(path, f))
            } else {
                self.settings.is_source_enabled(source)
            }
    }

    /// Asks the server for its MP3 encoder when that is not known; [`LibraryEvent::DownloadChanged`] follows. Not for
    /// every frame: a login that failed is tried again after a while.
    pub fn check_mp3_encoder(&mut self, source: &str, path: &str) {
        if self.is_convertible(source, path)
            && self.known_encoder(source, Codec::Mp3) == EncoderState::Unknown
        {
            self.start_encoder_check(source, Codec::Mp3);
        }
    }

    /// A track of a server; an MP3 would only lose quality.
    fn is_convertible(&self, source: &str, path: &str) -> bool {
        !source.is_empty() && suffix(path) != "mp3" && self.can_download(source, path)
    }

    pub fn download_formats(&self, source: &str, path: &str) -> DownloadFormats {
        let format = suffix(path).to_uppercase();
        let bitrate = self.view.track(source, path).map_or(0, |t| t.bitrate);
        let original = match (format.as_str(), bitrate) {
            ("", _) => tr("Original").to_owned(),
            (format, 0) => tr_args("Original (%1)", &[format]),
            (format, _) => {
                let kbps = number(((bitrate + 500) / 1000).max(1));
                tr_args("Original (%1, %2 kbps)", &[format, &kbps])
            }
        };
        let mut formats = DownloadFormats {
            original,
            ..DownloadFormats::default()
        };
        if !self.is_convertible(source, path) {
            return formats;
        }
        match self.codec_state(source, Codec::Mp3) {
            EncoderState::Unknown | EncoderState::Checking => formats.checking = true,
            EncoderState::Available => {
                let kbps = mp3_kbps_for_original(bitrate).to_string();
                formats.mp3 = Some(tr_args("MP3 (%1 kbps)", &[&kbps]));
            }
            EncoderState::Missing(_) | EncoderState::Failed(_) => {}
        }
        formats
    }

    /// Saves a track in `folder`, the original file under its own name or an MP3 that the server makes of it; see
    /// [`Self::download`]. The error is ready to show.
    pub fn download_track(
        &mut self,
        source: &str,
        path: &str,
        folder: &Path,
        mp3: bool,
    ) -> Result<(), String> {
        let error = |text| Err(tr(text).to_owned());
        if self.downloading() {
            return error("Another track is already downloading.");
        }
        if !self.can_download(source, path) {
            return error("This track is no longer available.");
        }
        if !folder.is_dir() || tempfile::tempfile_in(folder).is_err() {
            return error("Choose a writable download folder.");
        }
        if mp3 && self.download_formats(source, path).mp3.is_none() {
            return error("This server cannot convert this track to MP3.");
        }
        let name = download_name(source, path, mp3);
        if !is_plain_name(&name) {
            return error("This track has an invalid filename.");
        }
        let (access, reporter) = (self.access.clone(), self.reporter.clone());
        let (from, track) = (source.to_owned(), path.to_owned());
        let destination = folder.join(if source.is_empty() {
            decode_path(file_name(path))
        } else {
            name.clone().into()
        });
        let known = self.view.track(source, path);
        let (bitrate, seconds) = known.map_or((0, 0), |t| (t.bitrate, t.duration_secs));
        let kbps = mp3_kbps_for_original(bitrate);
        let cancel = self.spawn(
            true,
            move |cancel| {
                let input = if from.is_empty() {
                    Input::Local(decode_path(&track))
                } else if mp3 {
                    Input::Converted {
                        convert: converter(access, from, track, kbps, cancel.clone()),
                        expected: u64::from(seconds) * u64::from(kbps) * 125,
                    }
                } else {
                    Input::Remote(opener(access, &from, &track, None, cancel.clone()))
                };
                let mut progress = |fraction| reporter.send(Message::DownloadProgress(fraction));
                download::run(input, &destination, &mut progress, &cancel.flag)
            },
            Message::Downloaded,
        );
        self.download = Some(Download {
            file_name: name,
            mp3,
            state: DownloadState::Running(None),
            source: source.to_owned(),
            path: path.to_owned(),
            cancel,
        });
        self.emit(LibraryEvent::DownloadChanged);
        Ok(())
    }

    /// The status of the running or the last download.
    pub fn download(&self) -> Option<&Download> {
        self.download.as_ref()
    }

    pub fn downloading(&self) -> bool {
        self.running_download().is_some()
    }

    pub fn cancel_download(&self) {
        if let Some(download) = self.running_download() {
            download.cancel.cancel();
        }
    }

    fn running_download(&self) -> Option<&Download> {
        let running = |d: &&Download| matches!(d.state, DownloadState::Running(_));
        self.download.as_ref().filter(running)
    }

    /// The track went away or its source was switched off.
    pub(super) fn stop_impossible_download(&self) {
        if self
            .running_download()
            .is_some_and(|d| !self.can_download(&d.source, &d.path))
        {
            self.cancel_download();
        }
    }

    pub(super) fn download_progress(&mut self, fraction: f64) {
        self.set_download_state(DownloadState::Running(Some(fraction)));
    }

    pub(super) fn download_finished(&mut self, outcome: Option<Outcome>) {
        let failed = |text| DownloadState::Failed(tr(text).to_owned());
        self.set_download_state(match outcome {
            Some(Outcome::Saved) => DownloadState::Saved,
            Some(Outcome::Cancelled) => failed("Download canceled."),
            Some(Outcome::Collision) => {
                failed("A file with this name already exists. Choose another folder.")
            }
            Some(Outcome::ReadFailed) => failed("Could not read the original track."),
            Some(Outcome::ConvertFailed) => {
                failed("The server could not convert the track to MP3.")
            }
            Some(Outcome::WriteFailed) | None => failed("Could not save the track in this folder."),
        });
    }

    fn set_download_state(&mut self, state: DownloadState) {
        if let Some(download) = &mut self.download {
            download.state = state;
        }
        self.emit(LibraryEvent::DownloadChanged);
    }

    /// Looks for lyrics; the answer is [`LibraryEvent::LyricsReady`] with the same source and path.
    pub fn request_lyrics(&mut self, source: &str, path: &str) {
        let (id, file) = (source.to_owned(), path.to_owned());
        let Some(track) = self.view.track(source, path).cloned() else {
            return self.emit(LibraryEvent::LyricsReady {
                source: id,
                path: file,
                result: LyricsResult::default(),
            });
        };
        let (pool, cache_dir) = (self.covers.clone(), self.cache_dir.clone());
        let online = self.settings.online_lyrics;
        self.spawn(
            false,
            move |_| find_lyrics(&track, online, &pool.files, &cache_dir),
            move |result| Message::Lyrics(id, file, result),
        );
    }
}

/// The name of the saved file.
pub fn download_name(source: &str, path: &str, mp3: bool) -> String {
    let shown = shown_path(source, path);
    let name = file_name(&shown);
    if !mp3 {
        return name.to_owned();
    }
    let stem = name.rsplit_once('.').map(|(stem, _)| stem);
    format!("{}.mp3", stem.filter(|s| !s.is_empty()).unwrap_or(name))
}

/// Connects once, also when the conversion is run again without the cover.
fn converter(
    access: Arc<Access>,
    source: String,
    path: String,
    kbps: u32,
    sessions: Arc<Cancel>,
) -> Convert {
    let mut client = None;
    Box::new(move |cover, on_chunk, stop| {
        if client.is_none() {
            let connected = access.connect(&source, &sessions.flag).ok()?.client;
            sessions.watch(&connected);
            client = Some(connected);
        }
        let command = ffmpeg_mp3_command(&path, kbps, cover)?;
        let result = client.as_ref()?.exec(&command, b"", on_chunk, stop);
        Some(result.unwrap_or(-1))
    })
}

/// The path of a track as text for people.
pub(super) fn shown_path(source: &str, path: &str) -> String {
    if source.is_empty() {
        decode_path(path).to_string_lossy().into_owned()
    } else {
        ssh::shown_path(path)
    }
}

/// A server chooses its file names, so one must not lead out of the chosen folder (on Windows also `C:x` or `a:b`).
pub(super) fn is_plain_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(part)) if part == name)
        && parts.next().is_none()
        && !name.contains('\0')
        && !(cfg!(windows) && name.contains(['<', '>', ':', '"', '|', '?', '*']))
}
