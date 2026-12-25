//! Persistent settings, stored credentials, private key copies and the saved queue.
//!
//! Functions take the data directory as a parameter; the application passes [`data_dir`].

use crate::i18n::Language;
use crate::model::{Repeat, SftpSource};
use crate::queue::{self, QueueState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_SETTINGS_BYTES: u64 = 16 * 1024 * 1024;
const MAX_KEY_BYTES: u64 = 65536;
const MAX_QUEUE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityMode {
    #[default]
    Original,
    DataSaver,
}

/// Outcome of the last scan of an SFTP source.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceStatus {
    pub error: String,
    /// The scanner's mode number.
    pub mode: u8,
    pub tracks: usize,
    /// Unix seconds, 0 when never scanned.
    pub time: i64,
    pub tag_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub folders: Vec<String>,
    pub disabled_folders: Vec<String>,
    pub sources: Vec<SftpSource>,
    /// "host:port" in lower case to the pinned "SHA256:..." fingerprint; use the methods below.
    pub trusted_hosts: BTreeMap<String, String>,
    pub source_status: HashMap<String, SourceStatus>,
    /// Source id to whether the alternative address worked last.
    pub address_preference: HashMap<String, bool>,
    /// Unix seconds of the last local scan, 0 when never scanned.
    pub local_scan_time: i64,
    pub quality_mode: QualityMode,
    /// 0 (64 kbps) to 4 (320 kbps).
    pub quality_preset: u8,
    pub hide_duplicates: bool,
    pub now_playing_lyrics: bool,
    pub online_covers: bool,
    pub online_lyrics: bool,
    pub online_tabs: bool,
    pub language: Language,
    /// 0 to 1.
    pub volume: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            disabled_folders: Vec::new(),
            sources: Vec::new(),
            trusted_hosts: BTreeMap::new(),
            source_status: HashMap::new(),
            address_preference: HashMap::new(),
            local_scan_time: 0,
            quality_mode: QualityMode::Original,
            quality_preset: 1,
            hide_duplicates: true,
            now_playing_lyrics: false,
            online_covers: false,
            online_lyrics: false,
            online_tabs: false,
            language: Language::System,
            volume: 1.0,
        }
    }
}

impl Settings {
    /// A missing file gives the defaults. A damaged one is kept as `settings.json.corrupt` before the defaults are
    /// used, so that the next save does not destroy it. An error means the file exists but cannot be read.
    pub fn load(dir: &Path) -> io::Result<Self> {
        let path = settings_path(dir);
        let data = match read_bounded(&path, MAX_SETTINGS_BYTES) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let Ok(mut settings) = serde_json::from_slice::<Self>(&data) else {
            fs::rename(&path, path.with_extension("json.corrupt"))?;
            return Ok(Self::default());
        };
        settings.sources.retain(|s| is_valid_id(&s.id));
        settings.quality_preset = settings.quality_preset.min(4);
        settings.volume = settings.volume.clamp(0.0, 1.0);
        Ok(settings)
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        create_private_dir(dir)?;
        write_atomic(&settings_path(dir), &serde_json::to_vec_pretty(self)?)
    }

    pub fn source(&self, id: &str) -> Option<&SftpSource> {
        self.sources.iter().find(|s| s.id == id)
    }

    /// An unknown id counts as off.
    pub fn is_source_enabled(&self, id: &str) -> bool {
        self.source(id).is_some_and(|s| s.enabled)
    }

    pub fn set_source_enabled(&mut self, id: &str, enabled: bool) {
        for source in self.sources.iter_mut().filter(|s| s.id == id) {
            source.enabled = enabled;
        }
    }

    pub fn set_folder_enabled(&mut self, path: &str, enabled: bool) {
        self.disabled_folders.retain(|p| p != path);
        if !enabled {
            self.disabled_folders.push(path.to_owned());
        }
    }

    pub fn trusted_fingerprint(&self, host: &str, port: u16) -> Option<&str> {
        self.trusted_hosts
            .get(&host_key(host, port))
            .map(String::as_str)
    }

    /// Pins the key of host:port. Anything that is not a fingerprint is ignored.
    pub fn trust(&mut self, host: &str, port: u16, fingerprint: &str) {
        if fingerprint.starts_with("SHA256:") && !host.trim().is_empty() && port > 0 {
            self.trusted_hosts
                .insert(host_key(host, port), fingerprint.to_owned());
        }
    }

    pub fn forget(&mut self, host: &str, port: u16) {
        self.trusted_hosts.remove(&host_key(host, port));
    }

    /// Drops the pin of host:port unless a source still uses it as its main or alternative address.
    pub fn forget_unused_pin(&mut self, host: &str, port: u16) {
        let key = host_key(host, port);
        let used = self.sources.iter().any(|s| {
            let alt_port = if s.alt_port > 0 { s.alt_port } else { s.port };
            host_key(&s.host, s.port) == key
                || (!s.alt_host.is_empty() && host_key(&s.alt_host, alt_port) == key)
        });
        if !used {
            self.trusted_hosts.remove(&key);
        }
    }

    /// Forgets the status, credentials and key copy of a removed source.
    pub fn remove_source_data(
        &mut self,
        dir: &Path,
        id: &str,
        secrets: &dyn Secrets,
    ) -> io::Result<()> {
        self.source_status.remove(id);
        self.address_preference.remove(id);
        // Every step runs even when an earlier one fails.
        let key = remove_key(dir, id);
        let password = secrets.remove(id, SecretKind::Password);
        let passphrase = secrets.remove(id, SecretKind::Passphrase);
        key.and(password).and(passphrase)
    }

    /// Deletes key copies that no source references. Call it at startup only.
    pub fn remove_orphan_keys(&self, dir: &Path) {
        let Ok(entries) = fs::read_dir(dir.join("keys")) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // A longer name is the temporary file of an interrupted import.
            if let Some(id) = name.get(..36)
                && is_valid_id(id)
                && (name.len() > 36 || self.source(id).is_none())
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn settings_path(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}

fn host_key(host: &str, port: u16) -> String {
    format!("{}:{port}", host.trim().to_lowercase())
}

/// The application's private data directory (`SHELLBEAT_DATA_DIR` overrides it), created when missing.
pub fn data_dir() -> io::Result<PathBuf> {
    // Local, not roaming, on Windows: key copies stay on this computer.
    let dir = app_dir("SHELLBEAT_DATA_DIR", |d| d.data_local_dir().to_path_buf())?;
    create_private_dir(&dir)?;
    Ok(dir)
}

/// The cache directory (`SHELLBEAT_CACHE_DIR` overrides it), created when missing.
pub fn cache_dir() -> io::Result<PathBuf> {
    let dir = app_dir("SHELLBEAT_CACHE_DIR", |d| d.cache_dir().to_path_buf())?;
    create_private_dir(&dir)?;
    Ok(dir)
}

fn app_dir(
    variable: &str,
    pick: impl Fn(&directories::ProjectDirs) -> PathBuf,
) -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os(variable).filter(|v| !v.is_empty()) {
        return Ok(dir.into());
    }
    directories::ProjectDirs::from("io.github", "jussirantala", "Shellbeat")
        .map(|dirs| pick(&dirs))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Replaces `path` in one step, readable by the owner only.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = PathBuf::from(temporary);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write = || {
        let mut file = options.open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

/// The whole file, or `FileTooLarge` when it holds more than `max_bytes`.
pub(crate) fn read_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)?
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() as u64 > max_bytes {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(data)
}

/// Lower-case UUID text; ids are used in file names, so nothing else is accepted.
pub fn is_valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => matches!(c, b'0'..=b'9' | b'a'..=b'f'),
        })
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretKind {
    Password,
    Passphrase,
}

/// Credentials of the sources, by source id.
pub trait Secrets: Send + Sync {
    /// `None` when nothing is stored.
    fn get(&self, id: &str, kind: SecretKind) -> io::Result<Option<String>>;
    /// An empty value removes the entry.
    fn set(&self, id: &str, kind: SecretKind, value: &str) -> io::Result<()>;
    fn remove(&self, id: &str, kind: SecretKind) -> io::Result<()>;
}

/// The keychain of the operating system.
pub struct KeyringSecrets;

impl KeyringSecrets {
    fn entry(id: &str, kind: SecretKind) -> io::Result<keyring::Entry> {
        if !is_valid_id(id) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let kind = match kind {
            SecretKind::Password => "password",
            SecretKind::Passphrase => "passphrase",
        };
        keyring::Entry::new("io.github.jussirantala.shellbeat", &format!("{id}.{kind}"))
            .map_err(keychain_error)
    }
}

/// The original error may carry the stored bytes, so only a fixed text leaves this module.
fn keychain_error(_: keyring::Error) -> io::Error {
    io::Error::other("The system keychain could not be used")
}

impl Secrets for KeyringSecrets {
    fn get(&self, id: &str, kind: SecretKind) -> io::Result<Option<String>> {
        match Self::entry(id, kind)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keychain_error(e)),
        }
    }

    fn set(&self, id: &str, kind: SecretKind, value: &str) -> io::Result<()> {
        if value.is_empty() {
            return self.remove(id, kind);
        }
        Self::entry(id, kind)?
            .set_password(value)
            .map_err(keychain_error)
    }

    fn remove(&self, id: &str, kind: SecretKind) -> io::Result<()> {
        match Self::entry(id, kind)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(keychain_error(e)),
        }
    }
}

/// Credentials that live only as long as the process, for tests.
#[derive(Default)]
pub struct MemorySecrets(Mutex<HashMap<(String, SecretKind), String>>);

impl MemorySecrets {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<(String, SecretKind), String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Secrets for MemorySecrets {
    fn get(&self, id: &str, kind: SecretKind) -> io::Result<Option<String>> {
        Ok(self.map().get(&(id.to_owned(), kind)).cloned())
    }

    fn set(&self, id: &str, kind: SecretKind, value: &str) -> io::Result<()> {
        if !is_valid_id(id) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if value.is_empty() {
            return self.remove(id, kind);
        }
        self.map().insert((id.to_owned(), kind), value.to_owned());
        Ok(())
    }

    fn remove(&self, id: &str, kind: SecretKind) -> io::Result<()> {
        self.map().remove(&(id.to_owned(), kind));
        Ok(())
    }
}

/// Where the private key copy of a source is kept; `None` for a malformed id.
pub fn key_file_path(dir: &Path, id: &str) -> Option<PathBuf> {
    is_valid_id(id).then(|| dir.join("keys").join(id))
}

pub fn has_key(dir: &Path, id: &str) -> bool {
    key_file_path(dir, id).is_some_and(|path| path.is_file())
}

/// Copies a private key chosen by the user into the private directory. The error is an English key for `tr`.
pub fn import_key(dir: &Path, id: &str, source: &Path) -> Result<(), &'static str> {
    let path = key_file_path(dir, id).ok_or("Invalid source")?;
    let data = read_bounded(source, MAX_KEY_BYTES).map_err(|e| match e.kind() {
        io::ErrorKind::FileTooLarge => "The file is too large to be a private key",
        _ => "The file cannot be read",
    })?;
    let contains = |text: &[u8]| data.windows(text.len()).any(|w| w == text);
    let is_key = contains(b"-----BEGIN") && contains(b"PRIVATE KEY-----"); // check:allow-secret (format test, no key)
    // A public key names one that the SSH agent holds.
    let text = str::from_utf8(&data).unwrap_or_default().trim();
    let is_public = russh::keys::PublicKey::from_openssh(text).is_ok();
    if !is_key && !is_public && !data.starts_with(b"PuTTY-User-Key-File-") {
        return Err("The file is not a PEM, OpenSSH or PuTTY key");
    }
    create_private_dir(dir)
        .and_then(|()| create_private_dir(&dir.join("keys")))
        .and_then(|()| write_atomic(&path, &data))
        .map_err(|_| "Cannot store the key")
}

/// Deletes the key copy of a source, for example when it switches to a password.
pub fn remove_key(dir: &Path, id: &str) -> io::Result<()> {
    match key_file_path(dir, id).map(fs::remove_file) {
        Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Splits "host" or "host:port" (IPv6 as "[::1]" or "[::1]:2222"; a bare IPv6 address has no port). The port is 0 when
/// absent.
pub fn parse_address(text: &str) -> Option<(String, u16)> {
    let text = text.trim();
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        match rest {
            "" => (host, None),
            _ => (host, Some(rest.strip_prefix(':')?)),
        }
    } else {
        match text.split_once(':') {
            Some((host, port)) if !port.contains(':') => (host, Some(port)),
            _ => (text, None), // a name, an IPv4 address or a bare IPv6 address
        }
    };
    let port = match port {
        Some(port) => port.parse().ok().filter(|p| *p > 0)?,
        None => 0,
    };
    let bad = |c: char| c == '/' || c == '\0' || c.is_whitespace();
    (!host.is_empty() && !host.contains(bad)).then(|| (host.to_owned(), port))
}

/// The inverse of [`parse_address`]; port 0 gives just the host.
pub fn format_address(host: &str, port: u16) -> String {
    match (port, host.contains(':')) {
        (0, _) => host.to_owned(),
        (_, true) => format!("[{host}]:{port}"),
        (_, false) => format!("{host}:{port}"),
    }
}

/// The part of the queue that changes during playback, kept in a small file of its own.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct QueuePosition {
    /// Length of the queue this belongs to; a position for another length is ignored.
    pub count: usize,
    pub index: usize,
    pub position_ms: u64,
    pub shuffle: bool,
    pub repeat: Repeat,
}

pub fn save_queue(dir: &Path, state: &QueueState) -> io::Result<()> {
    create_private_dir(dir)?;
    write_atomic(
        &dir.join("queue.json"),
        queue::serialize(state).as_ref() as &[u8],
    )?;
    // The full file is the newest state now.
    match fs::remove_file(dir.join("queue-position.json")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub fn save_queue_position(dir: &Path, position: &QueuePosition) -> io::Result<()> {
    create_private_dir(dir)?;
    write_atomic(
        &dir.join("queue-position.json"),
        &serde_json::to_vec(position)?,
    )
}

/// Missing or damaged files give an empty queue.
pub fn load_queue(dir: &Path) -> QueueState {
    let mut state = read_bounded(&dir.join("queue.json"), MAX_QUEUE_BYTES)
        .map(|data| queue::parse(&data))
        .unwrap_or_default();
    let position = read_bounded(&dir.join("queue-position.json"), 4096)
        .ok()
        .and_then(|data| serde_json::from_slice::<QueuePosition>(&data).ok());
    if let Some(p) = position
        && !state.items.is_empty()
        && p.count == state.items.len()
    {
        state.index = Some(p.index.min(p.count - 1));
        state.position_ms = p.position_ms;
        state.shuffle = p.shuffle;
        state.repeat = p.repeat;
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TrackRef;

    fn source(host: &str, port: u16) -> SftpSource {
        SftpSource {
            id: new_id(),
            host: host.into(),
            port,
            ..Default::default()
        }
    }

    #[test]
    fn settings_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let defaults = Settings::load(dir.path()).unwrap();
        assert_eq!(defaults, Settings::default());
        assert!(defaults.hide_duplicates && defaults.quality_preset == 1);
        assert!(!defaults.online_covers && !defaults.online_lyrics && !defaults.online_tabs);

        let mut settings = Settings {
            quality_mode: QualityMode::DataSaver,
            now_playing_lyrics: true,
            sources: vec![source("example.invalid", 22)],
            ..Default::default()
        };
        let id = settings.sources[0].id.clone();
        settings.set_source_enabled(&id, false);
        settings.save(dir.path()).unwrap();
        let loaded = Settings::load(dir.path()).unwrap();
        assert_eq!(loaded, settings);
        assert!(!loaded.is_source_enabled(&id));
        assert!(!loaded.is_source_enabled(&new_id()));
        settings.set_source_enabled(&id, true);
        assert!(settings.is_source_enabled(&id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(dir.path()), 0o700);
            assert_eq!(mode(&settings_path(dir.path())), 0o600);
        }
    }

    #[test]
    fn load_fills_missing_fields_and_drops_bad_ones() {
        let dir = tempfile::tempdir().unwrap();
        let id = new_id();
        let json = format!(
            r#"{{"quality_preset":9,"volume":7,"sources":[{{"id":"{id}","host":"h"}},{{"id":"../x","host":"h"}}]}}"#
        );
        fs::write(settings_path(dir.path()), json).unwrap();
        let loaded = Settings::load(dir.path()).unwrap();
        assert_eq!((loaded.quality_preset, loaded.volume), (4, 1.0));
        assert_eq!(loaded.sources.len(), 1);
        assert!(loaded.is_source_enabled(&id) && loaded.sources[0].port == 22);
    }

    #[test]
    fn a_damaged_file_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(settings_path(dir.path()), "{broken").unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), Settings::default());
        assert_eq!(
            fs::read(dir.path().join("settings.json.corrupt")).unwrap(),
            b"{broken"
        );
    }

    #[test]
    fn folder_switches() {
        let mut s = Settings::default();
        s.set_folder_enabled("/music/a", false);
        s.set_folder_enabled("/music/b", false);
        s.set_folder_enabled("/music/a", false);
        assert_eq!(s.disabled_folders, ["/music/b", "/music/a"]);
        s.set_folder_enabled("/music/b", true);
        assert_eq!(s.disabled_folders, ["/music/a"]);
    }

    #[test]
    fn pinned_host_keys() {
        let mut s = Settings::default();
        assert_eq!(s.trusted_fingerprint("Host.example", 22), None);
        s.trust("Host.example", 22, "SHA256:old");
        s.trust("Host.example", 22, "SHA256:new");
        assert_eq!(
            s.trusted_fingerprint("host.example", 22),
            Some("SHA256:new")
        );
        s.trust("Host.example", 22, "bogus");
        assert_eq!(
            s.trusted_fingerprint("Host.example", 22),
            Some("SHA256:new")
        );
        s.trust("Host.example", 2222, "SHA256:other");
        s.forget("Host.example", 22);
        assert_eq!(s.trusted_fingerprint("Host.example", 22), None);
        assert_eq!(
            s.trusted_fingerprint("Host.example", 2222),
            Some("SHA256:other")
        );
    }

    #[test]
    fn a_pin_goes_with_the_last_source_that_uses_it() {
        let mut s = Settings {
            sources: vec![source("pin.example", 22), source("PIN.example", 22)],
            ..Default::default()
        };
        s.sources[1].alt_host = "vpn.example".into();
        for (host, port) in [("pin.example", 22), ("vpn.example", 22)] {
            s.trust(host, port, "SHA256:aaa");
        }
        s.sources.remove(0);
        s.forget_unused_pin("pin.example", 22);
        s.forget_unused_pin("vpn.example", 22); // the alternative without a port uses the main port
        assert_eq!(s.trusted_hosts.len(), 2);
        s.sources.clear();
        s.forget_unused_pin("pin.example", 22);
        s.forget_unused_pin("vpn.example", 22);
        assert!(s.trusted_hosts.is_empty());
    }

    #[test]
    fn orphan_keys_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            sources: vec![source("h", 22)],
            ..Default::default()
        };
        let keys = dir.path().join("keys");
        fs::create_dir(&keys).unwrap();
        let kept = key_file_path(dir.path(), &s.sources[0].id).unwrap();
        let orphan = key_file_path(dir.path(), &new_id()).unwrap();
        let interrupted = keys.join(format!("{}.1-0.tmp", s.sources[0].id));
        let foreign = keys.join("not-a-uuid");
        for path in [&kept, &orphan, &interrupted, &foreign] {
            fs::write(path, "x").unwrap();
        }
        s.remove_orphan_keys(dir.path());
        assert!(kept.exists() && foreign.exists());
        assert!(!orphan.exists() && !interrupted.exists());
    }

    #[test]
    fn ids() {
        assert!(is_valid_id("0123abcd-0123-abcd-0123-0123456789ab"));
        assert!(is_valid_id(&new_id()));
        for bad in [
            "",
            "0123ABCD-0123-abcd-0123-0123456789ab",
            "0123abcd-0123-abcd-0123-0123456789abc",
            "0123abcd_0123-abcd-0123-0123456789ab",
            "../../0123-abcd-0123-0123456789ab",
            "0123abcd-0123-abcd-0123-0123456789a!",
        ] {
            assert!(!is_valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn importing_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let file = dir.path().join("id_test");
        let id = new_id();
        let import = || import_key(&data, &id, &file);
        assert_eq!(import(), Err("The file cannot be read"));
        fs::write(&file, "hello").unwrap();
        assert_eq!(import(), Err("The file is not a PEM, OpenSSH or PuTTY key"));
        fs::write(&file, vec![b'x'; 65537]).unwrap();
        assert_eq!(import(), Err("The file is too large to be a private key"));
        assert!(!has_key(&data, &id));
        let public = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f me@home\n";
        let putty = "PuTTY-User-Key-File-3: ssh-ed25519\n"; // check:allow-secret (only the first line)
        for text in [public, putty] {
            fs::write(&file, text).unwrap();
            assert_eq!(import(), Ok(()));
        }
        let fake = "-----BEGIN FAKE PRIVATE KEY-----\nnot a key\n"; // check:allow-secret
        fs::write(&file, fake).unwrap();
        assert_eq!(import_key(&data, "../x", &file), Err("Invalid source"));
        assert_eq!(import(), Ok(()));
        assert!(has_key(&data, &id));
        let stored = key_file_path(&data, &id).unwrap();
        assert_eq!(fs::read_to_string(&stored).unwrap(), fake);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&stored).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let secrets = MemorySecrets::default();
        secrets.set(&id, SecretKind::Password, "secret").unwrap();
        let mut settings = Settings::default();
        settings
            .source_status
            .insert(id.clone(), Default::default());
        settings.remove_source_data(&data, &id, &secrets).unwrap();
        assert!(!has_key(&data, &id) && settings.source_status.is_empty());
        assert_eq!(secrets.get(&id, SecretKind::Password).unwrap(), None);
    }

    #[test]
    fn secrets_are_kept_per_kind_and_an_empty_value_removes() {
        let secrets = MemorySecrets::default();
        let id = new_id();
        secrets.set(&id, SecretKind::Password, "one").unwrap();
        secrets.set(&id, SecretKind::Passphrase, "two").unwrap();
        secrets.set(&id, SecretKind::Password, "").unwrap();
        assert_eq!(secrets.get(&id, SecretKind::Password).unwrap(), None);
        let passphrase = secrets.get(&id, SecretKind::Passphrase).unwrap();
        assert_eq!(passphrase.as_deref(), Some("two"));
        assert!(secrets.set("../x", SecretKind::Password, "x").is_err());
    }

    #[test]
    fn addresses() {
        for (text, host, port) in [
            (" vpn.invalid:2200 ", "vpn.invalid", 2200),
            ("host", "host", 0),
            ("[::1]", "::1", 0),
            ("[::1]:2222", "::1", 2222),
            ("fe80::1", "fe80::1", 0),
        ] {
            assert_eq!(parse_address(text), Some((host.into(), port)), "{text}");
        }
        for bad in [
            "",
            "bad address",
            "host:",
            "host:0",
            "host:65536",
            "host:x",
            ":22",
            "[]",
            "[]:22",
            "[::1",
            "[::1]:",
            "[::1]22",
            "a/b",
            "a\0b",
        ] {
            assert_eq!(parse_address(bad), None, "{bad}");
        }
        assert_eq!(format_address("host", 0), "host");
        assert_eq!(format_address("host", 22), "host:22");
        assert_eq!(format_address("::1", 0), "::1");
        assert_eq!(format_address("::1", 22), "[::1]:22");
    }

    #[test]
    fn a_position_save_is_an_overlay_on_the_saved_queue() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_queue(dir.path()).items.is_empty());
        let mut state = QueueState {
            items: ["a.mp3", "b.mp3", "c.mp3"]
                .map(|path| TrackRef {
                    path: path.into(),
                    ..Default::default()
                })
                .into(),
            index: Some(0),
            ..Default::default()
        };
        let mut position = QueuePosition {
            count: 3,
            index: 2,
            position_ms: 12345,
            shuffle: true,
            repeat: Repeat::All,
        };
        save_queue(dir.path(), &state).unwrap();
        save_queue_position(dir.path(), &position).unwrap();
        let loaded = load_queue(dir.path());
        assert_eq!((loaded.index, loaded.position_ms), (Some(2), 12345));
        assert!(loaded.shuffle && loaded.repeat == Repeat::All && loaded.items == state.items);

        position.index = 99;
        save_queue_position(dir.path(), &position).unwrap();
        assert_eq!(load_queue(dir.path()).index, Some(2));

        position.count = 7; // belongs to a different list
        save_queue_position(dir.path(), &position).unwrap();
        let loaded = load_queue(dir.path());
        assert_eq!((loaded.index, loaded.position_ms), (Some(0), 0));

        position.count = 3;
        save_queue_position(dir.path(), &position).unwrap();
        state.index = Some(1);
        state.position_ms = 500;
        save_queue(dir.path(), &state).unwrap(); // a full save wins again
        let loaded = load_queue(dir.path());
        assert_eq!((loaded.index, loaded.position_ms), (Some(1), 500));
        assert!(!loaded.shuffle);
    }
}
