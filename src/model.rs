//! Types shared by every module.

use serde::{Deserialize, Serialize};

/// A music file with its tags. `source_id` is empty for local files.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Track {
    pub source_id: String,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    /// Lowercase MusicBrainz ids in tag order.
    pub artist_mbids: Vec<String>,
    pub album_artist_mbids: Vec<String>,
    pub release_mbid: String,
    /// Set only when the tag held several values; then `artist` holds them joined with ", ".
    pub artist_values: Vec<String>,
    pub album_artist_values: Vec<String>,
    pub number: u32,
    pub year: i32,
    pub duration_secs: u32,
    /// Verified segment timeline of a local fragmented MP4, 0 otherwise.
    pub indexed_duration_ms: u64,
    pub bitrate: u32,
    pub sample_rate: u32,
    pub lossless: bool,
    /// False when the audio properties could not be read; such a cached row is read again.
    pub has_audio_properties: bool,
    pub size: u64,
    pub mtime: i64,
}

/// A track identified by source and path, so it survives rescans. Title and artist are display snapshots.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackRef {
    pub source: String,
    pub path: String,
    pub title: String,
    pub artist: String,
    /// Position before shuffling plus one; 0 when never shuffled.
    pub orig: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanMode {
    /// ffprobe on the server, SFTP reads as the fallback.
    #[default]
    Auto,
    SftpOnly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SftpSource {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub root: String,
    pub use_key: bool,
    pub scan_mode: ScanMode,
    pub enabled: bool,
    /// Second address of the same server; empty when there is none.
    pub alt_host: String,
    /// 0 means the main port.
    pub alt_port: u16,
}

impl Default for SftpSource {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: String::new(),
            port: 22,
            user: String::new(),
            root: String::new(),
            use_key: false,
            scan_mode: ScanMode::Auto,
            enabled: true,
            alt_host: String::new(),
            alt_port: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}
