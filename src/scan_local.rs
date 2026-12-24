//! Finds the music files below the local folders and reads the new and changed ones.

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use crate::model::Track;
use crate::tags::{cached_track_is_current, is_music_file_name, read_local_track};

#[derive(Debug, Default, PartialEq)]
pub struct LocalScan {
    pub tracks: Vec<Track>,
    pub unavailable_folders: usize,
}

/// Reads every music file below the folders. Files whose entry in `cached` (by canonical path) is still current are not
/// read again. When `cancel` becomes true the scan ends early with the tracks read so far.
pub fn scan(folders: &[String], cached: &HashMap<String, Track>, cancel: &AtomicBool) -> LocalScan {
    let mut result = LocalScan::default();
    let mut seen = HashSet::new();
    for folder in folders {
        if cancel.load(Ordering::Relaxed) {
            return result;
        }
        if fs::read_dir(folder).is_err() {
            result.unavailable_folders += 1;
            continue;
        }
        let mut pending = vec![PathBuf::from(folder)];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                if cancel.load(Ordering::Relaxed) {
                    return result;
                }
                let name = entry.file_name();
                // Does not follow symbolic links, which are neither files nor directories here.
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if name.to_string_lossy().starts_with('.') || is_hidden(&metadata) {
                    continue;
                }
                if metadata.is_dir() {
                    pending.push(entry.path());
                    continue;
                }
                if !metadata.is_file() || !name.to_str().is_some_and(is_music_file_name) {
                    continue;
                }
                let Some(path) = canonical_path(&entry.path()) else {
                    continue;
                };
                if !seen.insert(path.clone()) {
                    continue;
                }
                let (size, mtime) = (metadata.len(), modified_secs(&metadata));
                let known = cached
                    .get(&path)
                    .filter(|track| cached_track_is_current(track, size, mtime));
                result.tracks.push(known.cloned().unwrap_or_else(|| Track {
                    size,
                    mtime,
                    ..read_local_track(&path)
                }));
            }
        }
    }
    result
}

/// The form in which track paths are stored. Folders must be stored in the same form to match their tracks.
/// `None` when the path does not exist or is not valid Unicode.
pub fn canonical_path(path: &Path) -> Option<String> {
    let path = fs::canonicalize(path).ok()?.into_os_string();
    let path = path.into_string().ok()?;
    #[cfg(windows)]
    let path = without_verbatim_prefix(path);
    Some(path)
}

/// Windows canonical paths start with `\\?\`, which is not how folders are written or shown.
#[cfg(any(windows, test))]
fn without_verbatim_prefix(path: String) -> String {
    match path.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => rest.to_owned(),
        },
        None => path,
    }
}

fn modified_secs(metadata: &Metadata) -> i64 {
    let Ok(modified) = metadata.modified() else {
        return 0;
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as i64,
        Err(before) => -(before.duration().as_secs() as i64),
    }
}

#[cfg(windows)]
fn is_hidden(metadata: &Metadata) -> bool {
    const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
    std::os::windows::fs::MetadataExt::file_attributes(metadata) & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(windows))]
fn is_hidden(_metadata: &Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title<'a>(scan: &'a LocalScan, path: &str) -> &'a str {
        let track = scan.tracks.iter().find(|track| track.path == path);
        &track.expect("scanned track").title
    }

    #[test]
    fn scans_folders_and_reuses_current_cache_entries() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("lib");
        fs::create_dir_all(library.join("sub/.hidden")).unwrap();
        for name in [
            "1.mp3",
            "sub/2.MP3",
            "sub/3.flac",
            "notes.txt",
            "._1.mp3",
            "sub/.hidden/4.mp3",
        ] {
            fs::write(library.join(name), [0x42; 200]).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(library.join("1.mp3"), library.join("link.mp3")).unwrap();
            std::os::unix::fs::symlink(&library, library.join("sub/loop")).unwrap();
        }
        let folder = library.to_str().unwrap().to_owned();
        let missing = dir.path().join("missing").to_str().unwrap().to_owned();
        let running = AtomicBool::new(false);
        let nothing = HashMap::new();

        let first = scan(&[folder.clone(), missing], &nothing, &running);
        assert_eq!((first.tracks.len(), first.unavailable_folders), (3, 1));
        assert!(first.tracks.iter().all(|t| t.size == 200 && t.mtime > 0));
        let twice = scan(&[folder.clone(), folder.clone()], &nothing, &running);
        assert_eq!(twice.tracks.len(), 3);

        let folders = [folder];
        let two = canonical_path(&library.join("sub/2.MP3")).unwrap();
        assert_eq!(title(&first, &two), "2");
        let mut cached: HashMap<String, Track> = first
            .tracks
            .into_iter()
            .map(|track| (track.path.clone(), track))
            .collect();
        cached.get_mut(&two).unwrap().title = "Cached title".into();
        let rescan = |cached: &HashMap<String, Track>| {
            title(&scan(&folders, cached, &running), &two).to_owned()
        };
        assert_eq!(rescan(&cached), "Cached title");
        // A changed time or size, or a row that was not read completely, reads the file again.
        for change in [
            |track: &mut Track| track.mtime -= 5,
            |track: &mut Track| track.size += 1,
            |track: &mut Track| track.has_audio_properties = false,
        ] {
            let mut stale = cached.clone();
            change(stale.get_mut(&two).unwrap());
            assert_eq!(rescan(&stale), "2");
        }

        let cancelled = scan(&folders, &nothing, &AtomicBool::new(true));
        assert!(cancelled.tracks.is_empty());
    }

    #[test]
    fn windows_paths_lose_the_verbatim_prefix() {
        let plain = |path: &str| without_verbatim_prefix(path.to_owned());
        assert_eq!(plain(r"\\?\C:\Music\a.mp3"), r"C:\Music\a.mp3");
        assert_eq!(plain(r"\\?\UNC\nas\music"), r"\\nas\music");
        assert_eq!(plain(r"D:\a.mp3"), r"D:\a.mp3");
    }
}
