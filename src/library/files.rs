//! Saving a copy of a track, and lyrics.

use std::path::{Component, Path};
use std::sync::Arc;

use super::remote::{Cancel, opener};
use super::{Library, LibraryEvent, Message};
use crate::download::{self, Input, Outcome};
use crate::i18n::tr;
use crate::index::is_in_folder;
use crate::lyrics::{LyricsResult, find_lyrics};
use crate::scan_local::decode_path;
use crate::ssh;
use crate::tags::file_name;

/// The running download or the last one.
pub struct Download {
    pub file_name: String,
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

impl Library {
    pub fn can_download(&self, source: &str, path: &str) -> bool {
        self.view.row_of(source, path).is_some()
            && if source.is_empty() {
                self.enabled_folders().any(|f| is_in_folder(path, f))
            } else {
                self.settings.is_source_enabled(source)
            }
    }

    /// Saves the original file under its own name in `folder`; see [`Self::download`]. The error is ready to show.
    pub fn download_track(
        &mut self,
        source: &str,
        path: &str,
        folder: &Path,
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
        let shown = shown_path(source, path);
        let name = file_name(&shown);
        if !is_plain_name(name) {
            return error("This track has an invalid filename.");
        }
        let (access, reporter) = (self.access.clone(), self.reporter.clone());
        let (from, track) = (source.to_owned(), path.to_owned());
        let destination = folder.join(if source.is_empty() {
            decode_path(file_name(path))
        } else {
            name.into()
        });
        let cancel = self.spawn(
            true,
            move |cancel| {
                let input = if from.is_empty() {
                    Input::Local(decode_path(&track))
                } else {
                    Input::Remote(opener(access, &from, &track, None, cancel.clone()))
                };
                let mut progress = |fraction| reporter.send(Message::DownloadProgress(fraction));
                download::run(input, &destination, &mut progress, &cancel.flag)
            },
            Message::Downloaded,
        );
        self.download = Some(Download {
            file_name: name.to_owned(),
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
