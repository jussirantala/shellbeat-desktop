//! Album artwork: folder artwork, then a picture embedded in a track, then (opt-in) an online lookup. Results are
//! scaled down and cached on disk per album.

use crate::lyrics::hex;
use crate::online::{self, CoverLookup};
use crate::scan_local::{decode_path, encode_name};
use crate::settings::{read_bounded, write_atomic};
use crate::tags::{self, ReadSeek};
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Longest side of a stored cover.
const STORED_SIZE: u32 = 512;
const MAX_COVER_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 16384;
const ONLINE_MISS_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const ONLINE_FAILURE_AGE: Duration = Duration::from_secs(3600);

const FOLDER_COVER_NAMES: [&str; 9] = [
    "cover.jpg",
    "folder.jpg",
    "front.jpg",
    "albumart.jpg",
    "cover.png",
    "folder.png",
    "front.png",
    "cover.jpeg",
    "folder.jpeg",
];

/// Online lookup by artist and album.
type Fetch<'a> = dyn Fn(&str, &str) -> CoverLookup + 'a;

/// Files of the library by source id (empty for local files) and path.
///
/// An implementation for servers reuses one session, replaces one that was idle for 30 seconds or fails once, does not
/// contact a server again for a minute after a failed connection, and never contacts a disabled source.
pub trait FileAccess {
    /// The whole file; `None` when it cannot be read or is larger than `max_bytes`.
    fn read(&self, source: &str, path: &str, max_bytes: u64) -> Option<Vec<u8>>;
    /// Names of the files (not folders) directly in a folder.
    fn list(&self, source: &str, dir: &str) -> Option<Vec<String>>;
    fn open(&self, source: &str, path: &str) -> Option<Box<dyn ReadSeek>>;
}

/// The local half of [`FileAccess`]; it knows no servers.
pub struct LocalFiles;

impl FileAccess for LocalFiles {
    fn read(&self, source: &str, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
        source.is_empty().then_some(())?;
        read_bounded(&decode_path(path), max_bytes).ok()
    }

    fn list(&self, source: &str, dir: &str) -> Option<Vec<String>> {
        source.is_empty().then_some(())?;
        let entries = std::fs::read_dir(decode_path(dir)).ok()?.flatten();
        let files = entries.filter(|entry| entry.path().is_file());
        Some(files.map(|entry| encode_name(&entry.file_name())).collect())
    }

    fn open(&self, source: &str, path: &str) -> Option<Box<dyn ReadSeek>> {
        source.is_empty().then_some(())?;
        let file = std::fs::File::open(decode_path(path)).ok()?;
        Some(Box::new(std::io::BufReader::new(file)))
    }
}

/// Length of the folder part of a path, including its last separator.
pub(crate) fn folder_len(source_id: &str, path: &str) -> usize {
    let separator = |c: char| c == '/' || (source_id.is_empty() && std::path::is_separator(c));
    path.rfind(separator).map_or(0, |i| i + 1)
}

/// An album (or a single track) and the tracks its cover may come from, in order of preference.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct CoverRequest {
    /// The library's key of the album, the same for every folder of a merged album; empty for a single track.
    pub album_key: String,
    /// Source id and path.
    pub members: Vec<(String, String)>,
    pub artist: String,
    pub album: String,
}

impl CoverRequest {
    /// One cover per album: a request without an album key shares the cover of its folder, artist and album.
    fn key(&self) -> String {
        if !self.album_key.is_empty() {
            return self.album_key.clone();
        }
        let (source, path) = self
            .members
            .first()
            .map_or(("", ""), |(source, path)| (source, path));
        let folder = &path[..folder_len(source, path)];
        format!("{source}\n{folder}\n{}\n{}", self.artist, self.album)
    }
}

#[derive(Default)]
struct Misses {
    /// Counts the rescans, so that a search started before one does not record its miss after it.
    revision: u64,
    /// Albums without artwork in their files.
    files: HashSet<String>,
    /// Online lookups that got no answer.
    online: HashMap<String, Instant>,
}

/// Shared by the worker threads that load covers.
pub struct Covers {
    dir: PathBuf,
    misses: Mutex<Misses>,
}

impl Covers {
    pub fn new(cache_dir: &Path) -> Self {
        Self {
            dir: cache_dir.join("covers"),
            misses: Mutex::default(),
        }
    }

    fn misses(&self) -> MutexGuard<'_, Misses> {
        self.misses.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cache_path(&self, key: &str) -> PathBuf {
        self.dir.join(hex(key) + ".jpg")
    }

    /// The cached JPEG, once the cover has been loaded.
    pub fn cached_file(&self, request: &CoverRequest) -> Option<PathBuf> {
        Some(self.cache_path(&request.key())).filter(|path| path.is_file())
    }

    /// Looks into the files of albums without a cover again; call it after a rescan and drop "no cover" results kept
    /// elsewhere.
    pub fn retry_missing(&self) {
        let mut misses = self.misses();
        misses.revision += 1;
        misses.files.clear();
    }

    /// Blocking. At most 512 pixels on the longer side; `online` allows the online lookup.
    pub fn load(
        &self,
        request: &CoverRequest,
        online: bool,
        files: &dyn FileAccess,
    ) -> Option<RgbImage> {
        self.load_with(
            request,
            online.then_some(&online::fetch_online_cover),
            files,
        )
    }

    fn load_with(
        &self,
        request: &CoverRequest,
        fetch: Option<&Fetch<'_>>,
        files: &dyn FileAccess,
    ) -> Option<RgbImage> {
        let key = request.key();
        let cached = self.cache_path(&key);
        if let Some(image) = read_bounded(&cached, MAX_COVER_BYTES)
            .ok()
            .and_then(|data| decode(&data))
        {
            return Some(image);
        }
        let image = self
            .file_cover(&key, request, files)
            .or_else(|| self.online_cover(request, fetch?))?;
        let mut jpeg = Vec::new();
        if JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode_image(&image)
            .is_ok()
        {
            // The cache is a convenience: a failed write only means searching again.
            let _ = std::fs::create_dir_all(&self.dir);
            let _ = write_atomic(&cached, &jpeg);
        }
        Some(image)
    }

    fn file_cover(
        &self,
        key: &str,
        request: &CoverRequest,
        files: &dyn FileAccess,
    ) -> Option<RgbImage> {
        let revision = {
            let misses = self.misses();
            if misses.files.contains(key) {
                return None;
            }
            misses.revision
        };
        let image = member_cover(&request.members, files);
        if image.is_none() {
            let mut misses = self.misses();
            if misses.revision == revision {
                misses.files.insert(key.to_owned());
            }
        }
        image
    }

    /// An album the services do not know is asked for again after a week, one without an answer after an hour.
    fn online_cover(&self, request: &CoverRequest, fetch: &Fetch) -> Option<RgbImage> {
        let album = format!("{}\n{}", request.artist, request.album);
        let marker = self
            .dir
            .join(hex(&format!("online-miss\n{album}")) + ".miss");
        let failed_recently = |time: &Instant| time.elapsed() < ONLINE_FAILURE_AGE;
        if online::is_recent_miss(&marker, ONLINE_MISS_AGE)
            || self
                .misses()
                .online
                .get(&album)
                .is_some_and(failed_recently)
        {
            return None;
        }
        let lookup = fetch(&request.artist, &request.album);
        if let CoverLookup::Found(data) = &lookup
            && let Some(image) = decode(data)
        {
            return Some(image);
        }
        if lookup == CoverLookup::NotFound {
            let _ = std::fs::create_dir_all(&self.dir);
            let _ = write_atomic(&marker, b"-");
        } else {
            self.misses().online.insert(album, Instant::now());
        }
        None
    }
}

/// Folder artwork of any member's folder first, then a picture embedded in any member.
fn member_cover(members: &[(String, String)], files: &dyn FileAccess) -> Option<RgbImage> {
    let mut folders = HashSet::new();
    members
        .iter()
        .filter_map(|(source, path)| {
            let folder = &path[..folder_len(source, path)];
            folders
                .insert((source, folder))
                .then(|| folder_cover(source, folder, files))?
        })
        .next()
        .or_else(|| {
            members.iter().find_map(|(source, path)| {
                let mut file = files.open(source, path)?;
                decode(&tags::embedded_picture(&mut *file, path)?)
            })
        })
}

fn folder_cover(source: &str, folder: &str, files: &dyn FileAccess) -> Option<RgbImage> {
    let names = files.list(source, if folder.is_empty() { "." } else { folder })?;
    FOLDER_COVER_NAMES.iter().find_map(|wanted| {
        names
            .iter()
            .filter(|name| name.eq_ignore_ascii_case(wanted))
            .find_map(|name| {
                let data = files.read(source, &format!("{folder}{name}"), MAX_COVER_BYTES)?;
                decode(&data)
            })
    })
}

/// Decodes an untrusted picture and scales it down to the stored size.
fn decode(data: &[u8]) -> Option<RgbImage> {
    let mut reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let image = if image.width() > STORED_SIZE || image.height() > STORED_SIZE {
        image.thumbnail(STORED_SIZE, STORED_SIZE)
    } else {
        image
    };
    Some(image.into_rgb8())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;

    const RED: [u8; 3] = [255, 0, 0];
    const GREEN: [u8; 3] = [0, 255, 0];
    const BLUE: [u8; 3] = [0, 0, 255];

    /// A FLAC file without audio: stream info and one more metadata block.
    pub(crate) fn flac(block_type: u8, block: &[u8]) -> Vec<u8> {
        let mut file = b"fLaC\0\0\0\x22".to_vec();
        // 4096-sample blocks, 44.1 kHz, stereo, 16 bits, one second
        file.extend([0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0]);
        file.extend([0x0a, 0xc4, 0x42, 0xf0, 0, 0, 0xac, 0x44]);
        file.extend([0; 16]);
        file.push(0x80 | block_type);
        file.extend(&(block.len() as u32).to_be_bytes()[1..]);
        file.extend(block);
        file
    }

    fn picture(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        let mut png = Cursor::new(Vec::new());
        RgbImage::from_pixel(width, height, image::Rgb(color))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        png.into_inner()
    }

    fn pictured_track(png: &[u8]) -> Vec<u8> {
        let mut block = 3u32.to_be_bytes().to_vec();
        block.extend(9u32.to_be_bytes());
        block.extend(b"image/png");
        block.extend([0; 20]); // no description, unknown dimensions
        block.extend((png.len() as u32).to_be_bytes());
        block.extend(png);
        flac(6, &block)
    }

    struct Fixture {
        dir: tempfile::TempDir,
        covers: Covers,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let covers = Covers::new(&dir.path().join("cache"));
            Self { dir, covers }
        }

        fn write(&self, name: &str, data: &[u8]) -> String {
            let path = self.dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            path.to_str().unwrap().to_owned()
        }

        /// Size and first pixel of the cover.
        fn load(&self, request: &CoverRequest) -> Option<((u32, u32), [u8; 3])> {
            let image = self.covers.load(request, false, &LocalFiles)?;
            let near = |c: u8| if c > 240 { 255 } else { c / 20 * 20 };
            Some((image.dimensions(), image.get_pixel(0, 0).0.map(near)))
        }
    }

    fn request(album_key: &str, paths: &[&String]) -> CoverRequest {
        CoverRequest {
            album_key: album_key.into(),
            members: paths
                .iter()
                .map(|path| (String::new(), path.to_string()))
                .collect(),
            artist: "Artist".into(),
            album: "Album".into(),
        }
    }

    #[test]
    fn a_miss_is_remembered_until_a_rescan_and_a_hit_is_cached() {
        let f = Fixture::new();
        let request = request("", &[&f.write("track.mp3", b"")]);
        assert_eq!(f.load(&request), None);
        let sidecar = f.write("Front.JPG", &picture(48, 32, RED)); // the content decides the format
        assert_eq!(f.load(&request), None);
        assert_eq!(f.covers.cached_file(&request), None);
        f.covers.retry_missing();
        assert_eq!(f.load(&request), Some(((48, 32), RED)));
        fs::remove_file(sidecar).unwrap();
        assert_eq!(f.load(&request), Some(((48, 32), RED)));
        assert!(f.covers.cached_file(&request).is_some());
    }

    #[test]
    fn a_merged_album_uses_any_of_its_folders() {
        let f = Fixture::new();
        let [one, two, three] =
            ["one/1.mp3", "two/2.mp3", "three/3.mp3"].map(|name| f.write(name, b"no tags"));
        let merged = request("album-key", &[&one, &two, &three]);
        assert_eq!(f.load(&merged), None);
        f.write("two/cover.png", &picture(30, 20, BLUE));
        f.covers.retry_missing();
        assert_eq!(f.load(&merged), Some(((30, 20), BLUE)));
        // The same album key with other members finds the shared cover.
        assert_eq!(
            f.load(&request("album-key", &[&one])),
            Some(((30, 20), BLUE))
        );
        // Folder artwork wins over a picture embedded in an earlier track.
        let embedded = f.write("four/4.flac", &pictured_track(&picture(16, 16, GREEN)));
        assert_eq!(
            f.load(&request("fresh", &[&embedded, &two])),
            Some(((30, 20), BLUE))
        );
        // Without folder artwork a picture embedded in any track is used.
        assert_eq!(
            f.load(&request("embedded", &[&one, &embedded])),
            Some(((16, 16), GREEN))
        );
    }

    #[test]
    fn covers_are_scaled_down_and_bad_ones_skipped() {
        let f = Fixture::new();
        let track = f.write("a/1.mp3", b"");
        f.write("a/cover.jpg", b"not a picture");
        f.write("a/folder.jpg", &vec![0; MAX_COVER_BYTES as usize + 1]);
        f.write("a/front.png", &picture(1024, 512, RED));
        assert_eq!(f.load(&request("", &[&track])), Some(((512, 256), RED)));
    }

    #[test]
    fn online_lookups_are_opt_in_and_misses_are_remembered() {
        let f = Fixture::new();
        let track = f.write("track.mp3", b"");
        let calls = Cell::new(0);
        let ask = |album: &str, answer: CoverLookup| {
            let request = CoverRequest {
                album: album.into(),
                ..request("", &[&track])
            };
            let fetch = |_: &str, _: &str| {
                calls.set(calls.get() + 1);
                answer.clone()
            };
            f.covers
                .load_with(&request, Some(&fetch), &LocalFiles)
                .is_some()
        };
        for miss in [
            CoverLookup::NotFound,
            CoverLookup::NoAnswer,
            CoverLookup::Found(b"junk".to_vec()),
        ] {
            let album = format!("{miss:?}");
            calls.set(0);
            assert!(!ask(&album, miss.clone()) && !ask(&album, miss));
            assert_eq!(calls.get(), 1);
        }
        assert!(ask("Known", CoverLookup::Found(picture(8, 8, RED))));
        // Now cached on disk.
        assert!(ask("Known", CoverLookup::NoAnswer));
    }

    #[test]
    fn folder_part() {
        assert_eq!(folder_len("id", "/m/a.mp3"), 3);
        assert_eq!(folder_len("id", "a.mp3"), 0);
        assert_eq!(folder_len("id", r"/m/a\b.mp3"), 3);
        #[cfg(windows)]
        assert_eq!(folder_len("", r"C:\m\a.mp3"), 5);
    }
}
