//! Finds the music files below the local folders and reads the new and changed ones.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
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
        if fs::read_dir(decode_path(folder)).is_err() {
            result.unavailable_folders += 1;
            continue;
        }
        let mut pending = vec![decode_path(folder)];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                if cancel.load(Ordering::Relaxed) {
                    return result;
                }
                let name = encode_name(&entry.file_name());
                // Does not follow symbolic links, which are neither files nor directories here.
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if name.starts_with('.') || is_hidden(&metadata) {
                    continue;
                }
                if metadata.is_dir() {
                    pending.push(entry.path());
                    continue;
                }
                if !metadata.is_file() || !is_music_file_name(&name) {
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

/// The form in which track paths are stored. Folders must be stored in the same form to match their tracks, and every
/// local path goes through [`decode_path`] before a file is opened. `None` when the path does not exist.
pub fn canonical_path(path: &Path) -> Option<String> {
    let path = encode_name(fs::canonicalize(path).ok()?.as_os_str());
    #[cfg(windows)]
    let path = without_verbatim_prefix(path);
    Some(path)
}

/// Stands before the hexadecimal digits of something that is not Unicode: a byte, or a UTF-16 unit on Windows. A name
/// that really contains this noncharacter has it escaped as well, so that every name survives the round trip.
const ESCAPE: char = '\u{ffff}';

#[cfg(not(windows))]
pub(crate) fn encode_name(name: &OsStr) -> String {
    let mut text = String::new();
    for chunk in std::os::unix::ffi::OsStrExt::as_bytes(name).utf8_chunks() {
        text += &chunk
            .valid()
            .replace(ESCAPE, "\u{ffff}EF\u{ffff}BF\u{ffff}BF");
        for byte in chunk.invalid() {
            text += &format!("{ESCAPE}{byte:02X}");
        }
    }
    text
}

#[cfg(windows)]
pub(crate) fn encode_name(name: &OsStr) -> String {
    let units = std::os::windows::ffi::OsStrExt::encode_wide(name);
    let mut text = String::new();
    for unit in char::decode_utf16(units) {
        match unit.map_err(|e| e.unpaired_surrogate()) {
            Ok(ESCAPE) => text += "\u{ffff}FFFF",
            Ok(c) => text.push(c),
            Err(unit) => text += &format!("{ESCAPE}{unit:04X}"),
        }
    }
    text
}

/// The file that a stored local path stands for.
pub fn decode_path(text: &str) -> PathBuf {
    #[cfg(not(windows))]
    const DIGITS: usize = 2;
    #[cfg(windows)]
    const DIGITS: usize = 4;
    let mut parts = text.split(ESCAPE);
    let mut path = OsString::from(parts.next().unwrap_or_default());
    for part in parts {
        let escaped = part.split_at_checked(DIGITS);
        match escaped.and_then(|(code, rest)| Some((u16::from_str_radix(code, 16).ok()?, rest))) {
            Some((code, rest)) => {
                #[cfg(not(windows))]
                path.push::<&OsStr>(std::os::unix::ffi::OsStrExt::from_bytes(&[code as u8]));
                #[cfg(windows)]
                path.push::<OsString>(std::os::windows::ffi::OsStringExt::from_wide(&[code]));
                path.push(rest);
            }
            None => path.push(part),
        }
    }
    path.into()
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

    /// "Bj\xf6rk.mp3" in Latin-1, or half a surrogate pair on Windows: no valid Unicode.
    fn odd_name() -> OsString {
        #[cfg(not(windows))]
        let name = std::os::unix::ffi::OsStringExt::from_vec(b"Bj\xf6rk.mp3".to_vec());
        #[cfg(windows)]
        let name = {
            let mut units: Vec<u16> = "Bj.mp3".encode_utf16().collect();
            units.insert(2, 0xd800);
            std::os::windows::ffi::OsStringExt::from_wide(&units)
        };
        name
    }

    #[test]
    fn every_name_survives_the_round_trip() {
        let escape = OsString::from("a\u{ffff}F6\u{ffff}");
        let mut encoded = HashSet::new();
        for name in ["", "/m/ä b.mp3", "\u{ffff}", "x\u{fffd}"]
            .map(OsString::from)
            .into_iter()
            .chain([odd_name(), escape])
        {
            let text = encode_name(&name);
            assert_eq!(decode_path(&text), Path::new(&name));
            assert_eq!(encode_name(decode_path(&text).as_os_str()), text);
            assert!(encoded.insert(text));
        }
        assert_eq!(encode_name(OsStr::new("/m/ä.mp3")), "/m/ä.mp3");
        // Text that no name encodes to still opens nothing worse than itself.
        assert_eq!(decode_path("a\u{ffff}zz"), Path::new("azz"));
    }

    #[test]
    fn names_that_are_not_unicode_are_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let file = folder.join(odd_name());
        let shown = Path::new(&odd_name()).with_extension("");
        if fs::write(&file, [0x42; 200]).is_err() {
            // APFS refuses such names, other file systems on a Mac do not.
            eprintln!("skipped: the file system wants Unicode names");
            let title = read_local_track(&encode_name(file.as_os_str())).title;
            assert_eq!(title, shown.to_string_lossy());
            return;
        }
        let folders = [canonical_path(&folder).unwrap()];
        let running = AtomicBool::new(false);
        let found = scan(&folders, &HashMap::new(), &running).tracks;
        assert_eq!(found.len(), 1);
        assert!(found[0].path.starts_with(&folders[0]) && found[0].has_audio_properties);
        assert_eq!(found[0].title, shown.to_string_lossy());
        assert_eq!(fs::read(decode_path(&found[0].path)).unwrap(), [0x42; 200]);
    }

    #[test]
    fn windows_paths_lose_the_verbatim_prefix() {
        let plain = |path: &str| without_verbatim_prefix(path.to_owned());
        assert_eq!(plain(r"\\?\C:\Music\a.mp3"), r"C:\Music\a.mp3");
        assert_eq!(plain(r"\\?\UNC\nas\music"), r"\\nas\music");
        assert_eq!(plain(r"D:\a.mp3"), r"D:\a.mp3");
    }
}
