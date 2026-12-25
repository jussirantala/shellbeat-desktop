//! Servers: the edit form, the connection test, host keys and the Data saver check. Also the rows of the Sources page.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::{Timestamp, tz::TimeZone};

use super::remote::{Access, Cancel};
use super::{Library, LibraryEvent, Message, ScanRequest, cached, scan};
use crate::database::Database;
use crate::i18n::{tr, tr_args};
use crate::index::is_in_folder;
use crate::model::{ScanMode, SftpSource};
use crate::scan_sftp::ffprobe_check_command;
use crate::settings::{self, SecretKind, format_address, parse_address};
use crate::source_connect::{alternative_port, has_alternative};
use crate::ssh::{Auth, DEFAULT_CONNECT_TIMEOUT, SshClient, SshTarget, Status};
use crate::transcode::{
    Codec, ENCODER_MISSING_STATUS, FFMPEG_MISSING_STATUS, ffmpeg_check_command,
};

/// One failed network check must not decide the whole session.
const ENCODER_RETRY: Duration = Duration::from_secs(30);
const ALTERNATIVE_TEST_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub struct FolderRow {
    pub path: String,
    pub available: bool,
    pub enabled: bool,
    pub tracks: usize,
    /// "yyyy-MM-dd HH:mm", empty when never scanned.
    pub last_scan: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerRow {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub root: String,
    pub enabled: bool,
    pub tracks: usize,
    /// How the last scan read the tags; empty when never scanned.
    pub mode_label: String,
    pub last_scan: String,
    pub error: String,
    /// The main address presented a changed key and the alternative is used.
    pub warning: String,
    /// The running scan reads it; with an empty `progress` it waits for its turn.
    pub scanning: bool,
    pub progress: String,
    pub encoder: EncoderState,
}

/// Whether a server can transcode with some codec; known for this session only. The texts say why not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EncoderState {
    #[default]
    Unknown,
    Checking,
    Available,
    Missing(String),
    Failed(String),
}

pub(super) struct Encoder {
    pub state: EncoderState,
    /// When the check started or ended.
    pub checked_at: Instant,
}

impl Encoder {
    pub fn should_retry(&self) -> bool {
        matches!(self.state, EncoderState::Failed(_)) && self.checked_at.elapsed() >= ENCODER_RETRY
    }
}

/// The add and edit form. No `Debug`: it holds secrets.
#[derive(Clone, Default, PartialEq)]
pub struct SourceDraft {
    pub id: String,
    /// Empty: the host is used.
    pub name: String,
    pub host: String,
    pub port: String,
    /// "host", "host:port" or "[ipv6]:port"; empty when there is none.
    pub alternative: String,
    pub user: String,
    pub root: String,
    pub use_key: bool,
    pub scan_mode: ScanMode,
    /// Always empty in a new draft. Left empty, the stored one is kept.
    pub password: String,
    pub passphrase: String,
    /// Forget the stored passphrase when `passphrase` is empty.
    pub clear_passphrase: bool,

    // What was stored when the form was opened.
    pub existing: bool,
    pub has_password: bool,
    pub has_passphrase: bool,
}

/// Result of a connection test, for the server at `host:port`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TestResult {
    pub host: String,
    pub port: u16,
    /// The connection and the folder work.
    pub ok: bool,
    pub message: String,
    /// The key is new: show `fingerprint` and ask.
    pub needs_trust: bool,
    /// The key is not the trusted one: warn, and replace it only when the user insists.
    pub changed_key: bool,
    /// The key that the server presented, for the two cases above.
    pub fingerprint: String,
    pub trusted_key: String,
    pub alternative: Option<AlternativeResult>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AlternativeResult {
    pub ok: bool,
    pub message: String,
    /// It presents `fingerprint` instead of `main_key`, the trusted key of the main address.
    pub mismatch: bool,
    pub fingerprint: String,
    pub main_key: String,
}

impl Library {
    pub fn local_folders(&self) -> Arc<Vec<FolderRow>> {
        cached(&mut self.cache.borrow_mut().folders, "", || {
            let row = |path: &String| FolderRow {
                path: path.clone(),
                available: !self.unavailable.contains(path),
                enabled: self.folder_enabled(path),
                tracks: self
                    .view
                    .tracks
                    .iter()
                    .filter(|t| t.source_id.is_empty() && is_in_folder(&t.path, path))
                    .count(),
                last_scan: time_text(self.settings.local_scan_time),
            };
            self.settings.folders.iter().map(row).collect()
        })
    }

    pub fn servers(&self) -> Arc<Vec<ServerRow>> {
        cached(&mut self.cache.borrow_mut().servers, "", || {
            let sources = self.settings.sources.iter();
            sources.map(|source| self.server_row(source)).collect()
        })
    }

    fn server_row(&self, source: &SftpSource) -> ServerRow {
        let status = self.settings.source_status.get(&source.id);
        let status = status.cloned().unwrap_or_default();
        let warning = if self.access.preference.has_main_key_warning(&source.id) {
            tr_args(
                "WARNING: the main address (%1) presented a changed host key. Connected through the trusted alternative address.",
                &[&format_address(&source.host, source.port)],
            )
        } else {
            String::new()
        };
        ServerRow {
            id: source.id.clone(),
            name: source.name.clone(),
            host: source.host.clone(),
            port: source.port,
            user: source.user.clone(),
            root: source.root.clone(),
            enabled: source.enabled,
            tracks: status.tracks,
            mode_label: scan::mode_label(status.mode).to_owned(),
            last_scan: time_text(status.time),
            error: status.error,
            warning,
            scanning: self.scanned_servers.contains(&source.id),
            progress: self.progress.get(&source.id).cloned().unwrap_or_default(),
            encoder: self.encoder_state(&source.id),
        }
    }

    // ---- form

    /// The form for an existing source, or an empty one with a fresh id when `id` is unknown. Looks into the keychain.
    pub fn source_draft(&self, id: &str) -> SourceDraft {
        let Some(source) = self.settings.source(id) else {
            return SourceDraft {
                id: settings::new_id(),
                port: "22".into(),
                ..SourceDraft::default()
            };
        };
        let has = |kind| matches!(self.secrets.get(id, kind), Ok(Some(value)) if !value.is_empty());
        SourceDraft {
            id: source.id.clone(),
            name: source.name.clone(),
            host: source.host.clone(),
            port: source.port.to_string(),
            alternative: format_address(&source.alt_host, source.alt_port),
            user: source.user.clone(),
            root: source.root.clone(),
            use_key: source.use_key,
            scan_mode: source.scan_mode.clone(),
            existing: true,
            has_password: !source.use_key && has(SecretKind::Password),
            has_passphrase: source.use_key && has(SecretKind::Passphrase),
            ..SourceDraft::default()
        }
    }

    /// A private key was imported for the source or draft. Looks at the disk.
    pub fn has_key(&self, id: &str) -> bool {
        settings::has_key(&self.data_dir, id)
    }

    /// Copies a private key file for the source or draft into the private storage.
    pub fn import_key(&self, id: &str, path: &Path) -> Result<(), String> {
        settings::import_key(&self.data_dir, id, path)
            .map_err(|error| tr_args("Key import failed: %1", &[tr(error)]))
    }

    /// Stores a new or edited source, and scans it when the edit changes what is found there. The error is ready to show.
    pub fn save_source(&mut self, draft: &SourceDraft) -> Result<(), String> {
        if self.scanning() {
            return Err(tr("Wait for the scan to finish").to_owned());
        }
        let mut source = source_of(draft)?;
        self.require_key(&source)?;
        let id = source.id.clone();
        let (used, value, unused) = if source.use_key {
            (
                SecretKind::Passphrase,
                &draft.passphrase,
                SecretKind::Password,
            )
        } else {
            (
                SecretKind::Password,
                &draft.password,
                SecretKind::Passphrase,
            )
        };
        let mut stored = Ok(());
        if !value.is_empty() || (source.use_key && draft.clear_passphrase) {
            stored = self.secrets.set(&id, used, value);
        }
        stored
            .and_then(|()| self.secrets.remove(&id, unused))
            .map_err(|_| tr("The system keychain could not be used").to_owned())?;

        let previous = self.settings.source(&id).cloned();
        if let Some(previous) = &previous {
            source.enabled = previous.enabled; // editing does not switch a source on or off
        }
        if !source.use_key {
            // Switched to a password: the imported key is not kept.
            let _ = settings::remove_key(&self.data_dir, &id);
        }
        let status = self.settings.source_status.get(&id);
        let failed = status.is_some_and(|status| !status.error.is_empty());
        let scan = failed
            || !self.is_indexed(&id)
            || previous.as_ref().is_none_or(|p| needs_rescan(p, &source));
        match self.settings.sources.iter_mut().find(|s| s.id == id) {
            Some(existing) => *existing = source,
            None => self.settings.sources.push(source),
        }
        if let Some(previous) = &previous {
            self.forget_unused_pins(previous);
            if scan && !previous.enabled {
                self.settings.source_status.remove(&id); // scanned when it is switched on
            }
        }
        self.save_settings();
        self.forget_connection(&id);
        // The new login may reach covers that the old one did not.
        self.covers.covers.retry_missing();
        self.emit(LibraryEvent::RetryMissingCovers);
        self.emit(LibraryEvent::SourcesChanged);
        if scan {
            self.scan_server(&id);
        }
        Ok(())
    }

    fn require_key(&self, source: &SftpSource) -> Result<(), String> {
        if source.use_key && !self.has_key(&source.id) {
            return Err(tr("Import a private key file").to_owned());
        }
        Ok(())
    }

    /// Removes the source with its tracks, secrets, key and unused pins. During a scan that happens when it ends.
    pub fn remove_source(&mut self, id: &str) {
        if self.scanning() {
            if !self.pending_sources.iter().any(|pending| pending == id) {
                self.pending_sources.push(id.to_owned());
            }
            return;
        }
        let Some(at) = self.settings.sources.iter().position(|s| s.id == id) else {
            return;
        };
        let removed = self.settings.sources.remove(at);
        self.forget_unused_pins(&removed);
        // A credential that cannot be deleted must not keep the source.
        let _ = self
            .settings
            .remove_source_data(&self.data_dir, id, &*self.secrets);
        self.save_settings();
        self.forget_connection(id);
        let (database, source) = (self.database(), id.to_owned());
        self.spawn(
            true,
            // The tracks of an unknown source are ignored, so a failure only wastes space.
            move |_| Database::open(&database).and_then(|d| d.remove_source(&source)),
            |_| Message::Done,
        );
        Arc::make_mut(&mut self.remote).retain(|t| t.source_id != id);
        self.update_index();
        self.emit(LibraryEvent::SourcesChanged);
    }

    /// Off hides the source's tracks and stops all connecting; the cached index stays, so switching it on is instant.
    pub fn set_source_enabled(&mut self, id: &str, enabled: bool) {
        let known = self.settings.source(id).map(|source| source.enabled);
        if known != Some(!enabled) {
            return;
        }
        self.settings.set_source_enabled(id, enabled);
        self.save_settings();
        self.covers.files.forget(id);
        self.update_index();
        self.emit(LibraryEvent::SourcesChanged);
        if enabled && !self.is_indexed(id) {
            self.scan_server(id);
        }
    }

    /// Something of the source is known, and it was not changed since.
    fn is_indexed(&self, id: &str) -> bool {
        self.settings.source_status.contains_key(id)
            && self.remote.iter().any(|t| t.source_id == id)
    }

    fn scan_server(&mut self, id: &str) {
        self.scan_when_possible(ScanRequest {
            folders: false,
            servers: vec![id.to_owned()],
        });
    }

    /// The pinned host key goes with the last server that uses that host and port, so that a re-installed server can be
    /// added again.
    fn forget_unused_pins(&mut self, previous: &SftpSource) {
        self.settings
            .forget_unused_pin(&previous.host, previous.port);
        if has_alternative(previous) {
            self.settings
                .forget_unused_pin(&previous.alt_host, alternative_port(previous));
        }
    }

    /// The source was edited or removed: what was learned about its connection does not hold any more.
    fn forget_connection(&mut self, id: &str) {
        self.covers.files.forget(id);
        self.access.preference.forget(id);
        self.originals_allowed.remove(id);
        self.encoders.remove(&(id.to_owned(), Codec::Mp3));
        if let Some(encoder) = self.encoders.remove(&(id.to_owned(), Codec::Opus))
            && encoder.state == EncoderState::Checking
        {
            self.emit(LibraryEvent::EncoderChanged(id.to_owned())); // a waiting player asks again
        }
    }

    // ---- connection test

    /// A test is running.
    pub fn testing(&self) -> bool {
        self.testing
    }

    /// Tests the form's server without saving it; the answer is [`LibraryEvent::TestFinished`]. An `Err` text is a problem
    /// with the form.
    pub fn test_connection(&mut self, draft: &SourceDraft) -> Result<(), String> {
        if self.testing {
            return Ok(());
        }
        let source = source_of(draft)?;
        self.require_key(&source)?;
        let typed = if source.use_key {
            draft.passphrase.clone()
        } else {
            draft.password.clone()
        };
        let pin = self.settings.trusted_fingerprint(&source.host, source.port);
        let pin = pin.map(str::to_owned);
        let access = self.access.clone();
        self.testing = true;
        self.spawn(
            false,
            move |cancel| Box::new(test(&source, &access, &typed, pin, cancel)),
            Message::Tested,
        );
        Ok(())
    }

    /// The pinned key of host:port, to show next to a new one.
    pub fn trusted_host_key(&self, host: &str, port: u16) -> Option<&str> {
        self.settings.trusted_fingerprint(host, port)
    }

    /// Pins the key of host:port, also in place of another one. Let the user confirm that separately.
    pub fn trust_host(&mut self, host: &str, port: u16, fingerprint: &str) {
        self.change_setting(|settings| settings.trust(host, port, fingerprint));
    }

    // ---- encoders

    /// For Data saver.
    pub fn encoder_state(&self, source: &str) -> EncoderState {
        self.codec_state(source, Codec::Opus)
    }

    pub(super) fn codec_state(&self, source: &str, codec: Codec) -> EncoderState {
        let encoder = self.encoders.get(&(source.to_owned(), codec));
        encoder.map(|e| e.state.clone()).unwrap_or_default()
    }

    /// What is known now: a failed check does not count any more after a while.
    pub(super) fn known_encoder(&self, source: &str, codec: Codec) -> EncoderState {
        let encoder = self.encoders.get(&(source.to_owned(), codec));
        if encoder.is_some_and(Encoder::should_retry) {
            return EncoderState::Unknown;
        }
        self.codec_state(source, codec)
    }

    /// Asks the server for ffmpeg with the Opus encoder; the answer is [`LibraryEvent::EncoderChanged`].
    pub fn check_encoder(&mut self, source: &str) {
        self.start_encoder_check(source, Codec::Opus);
    }

    pub(super) fn start_encoder_check(&mut self, source: &str, codec: Codec) {
        if self.codec_state(source, codec) == EncoderState::Checking
            || !self.settings.is_source_enabled(source)
        {
            return;
        }
        let (access, id) = (self.access.clone(), source.to_owned());
        let (for_message, started) = (id.clone(), Instant::now());
        self.spawn(
            false,
            move |cancel| check_encoder(&access, &id, codec, cancel),
            move |state| Message::EncoderChecked(for_message, codec, started, state),
        );
        let encoder = Encoder {
            state: EncoderState::Checking,
            checked_at: started,
        };
        self.encoders.insert((source.to_owned(), codec), encoder);
        self.emit(LibraryEvent::SourcesChanged);
    }

    pub(super) fn encoder_checked(
        &mut self,
        id: String,
        codec: Codec,
        started: Instant,
        state: Option<EncoderState>,
    ) {
        let Some(encoder) = self.encoders.get_mut(&(id.clone(), codec)) else {
            return;
        };
        if encoder.checked_at != started {
            return; // of the settings before an edit
        }
        encoder.state = state.unwrap_or(EncoderState::Failed(String::new()));
        encoder.checked_at = Instant::now();
        match codec {
            Codec::Opus => {
                self.emit(LibraryEvent::EncoderChanged(id));
                self.emit(LibraryEvent::SourcesChanged);
            }
            Codec::Mp3 => self.emit(LibraryEvent::DownloadChanged),
        }
    }
}

/// Whether the edit changes which files are found or how they are read. The name and the login do not.
pub(super) fn needs_rescan(previous: &SftpSource, next: &SftpSource) -> bool {
    let read = |s: &SftpSource| {
        let alternative =
            has_alternative(s).then(|| (s.alt_host.to_lowercase(), alternative_port(s)));
        let main = (s.host.to_lowercase(), s.port);
        (main, alternative, s.user.clone(), s.root.clone())
    };
    read(previous) != read(next) || previous.scan_mode != next.scan_mode
}

fn time_text(unix_seconds: i64) -> String {
    if unix_seconds == 0 {
        return String::new();
    }
    Timestamp::from_second(unix_seconds).map_or(String::new(), |time| {
        let local = time.to_zoned_datetime(TimeZone::system());
        local.strftime("%Y-%m-%d %H:%M").to_string()
    })
}

/// Checks the form. The error is ready to show.
fn source_of(draft: &SourceDraft) -> Result<SftpSource, String> {
    let error = |text: &str| Err(tr(text).to_owned());
    let host = draft.host.trim().to_owned();
    let bad = |c: char| c.is_whitespace() || "/@#?[]\0".contains(c);
    if !settings::is_valid_id(&draft.id) {
        return error("Invalid source");
    }
    if host.is_empty() || host.contains(bad) {
        return error("Enter a host name");
    }
    let Some(port) = draft.port.trim().parse::<u16>().ok().filter(|p| *p > 0) else {
        return error("The port must be between 1 and 65535");
    };
    let user = draft.user.trim().to_owned();
    if user.is_empty() {
        return error("Enter a user name");
    }
    let root = draft.root.trim().to_owned();
    if root.is_empty() {
        return error("Enter the remote music folder");
    }
    let (mut alt_host, mut alt_port) = (String::new(), 0);
    if !draft.alternative.trim().is_empty() {
        let Some(address) = parse_address(&draft.alternative) else {
            return error(
                "Enter the alternative address as a host name or address, optionally followed by :port",
            );
        };
        (alt_host, alt_port) = address;
        if alt_port == port {
            alt_port = 0; // stored as "the main port"
        }
        if alt_port == 0 && alt_host.to_lowercase() == host.to_lowercase() {
            alt_host.clear(); // the main address is no alternative
        }
    }
    let name = match draft.name.trim() {
        "" => host.clone(),
        name => name.to_owned(),
    };
    Ok(SftpSource {
        id: draft.id.clone(),
        name,
        host,
        port,
        user,
        root,
        use_key: draft.use_key,
        scan_mode: draft.scan_mode.clone(),
        enabled: true,
        alt_host,
        alt_port,
    })
}

// ---- workers

fn test(
    source: &SftpSource,
    access: &Access,
    typed: &str,
    pin: Option<String>,
    cancel: &Cancel,
) -> TestResult {
    let mut result = TestResult {
        host: source.host.clone(),
        port: source.port,
        trusted_key: pin.clone().unwrap_or_default(),
        ..TestResult::default()
    };
    match access.auth(source, typed) {
        Ok(auth) => {
            test_main(source, auth.clone(), pin.as_deref(), cancel, &mut result);
            if has_alternative(source) && !cancel.is_cancelled() {
                let tested = test_alternative(source, auth, pin.as_deref(), cancel);
                result.alternative = Some(tested);
            }
        }
        Err(error) => result.message = error.message,
    }
    result
}

fn target(source: &SftpSource, auth: Auth) -> SshTarget {
    SshTarget {
        host: source.host.clone(),
        port: source.port,
        user: source.user.clone(),
        auth,
        connect_timeout: DEFAULT_CONNECT_TIMEOUT,
    }
}

/// `Err` holds the text to show.
fn check_folder(client: &SshClient, root: &str) -> Result<(), String> {
    client
        .open_sftp()
        .map_err(|error| tr(&error.message).to_owned())?;
    match client.stat(root) {
        Ok(folder) if folder.is_dir => Ok(()),
        _ => Err(tr("Connected, but the music folder was not found.").to_owned()),
    }
}

fn test_main(
    source: &SftpSource,
    auth: Auth,
    pin: Option<&str>,
    cancel: &Cancel,
    result: &mut TestResult,
) {
    let client = match SshClient::open(&target(source, auth), pin, &cancel.flag) {
        Ok(client) => client,
        Err(error) => {
            result.needs_trust = error.status == Status::HostKeyUnknown;
            result.changed_key = error.status == Status::HostKeyMismatch;
            if result.needs_trust || result.changed_key {
                result.fingerprint = error.fingerprint.unwrap_or_default();
            }
            result.message = tr(match error.status {
                Status::HostKeyUnknown => "The server's host key is not known yet.",
                Status::HostKeyMismatch => {
                    "WARNING: the host key of this server has CHANGED. Someone may be intercepting the connection. Nothing was sent."
                }
                _ => &error.message,
            })
            .to_owned();
            return;
        }
    };
    cancel.watch(&client);
    if let Err(message) = check_folder(&client, &source.root) {
        result.message = message;
        return;
    }
    // "SFTP only" promises that no command runs on the server.
    let probe = source.scan_mode == ScanMode::Auto
        && client.exec(&ffprobe_check_command(), b"", &mut |_| {}, &cancel.flag) == Ok(0);
    let scan = if probe {
        "ffprobe available"
    } else {
        "not available, SFTP fallback will be used"
    };
    result.ok = true;
    result.message = tr_args(
        "Connected. Music folder found. Server scan: %1.",
        &[tr(scan)],
    );
}

fn test_alternative(
    source: &SftpSource,
    auth: Auth,
    pin: Option<&str>,
    cancel: &Cancel,
) -> AlternativeResult {
    let mut result = AlternativeResult {
        main_key: pin.unwrap_or_default().to_owned(),
        ..AlternativeResult::default()
    };
    if pin.is_none() {
        result.message = tr("Trust the host key of the main address first. The alternative address is only used when it presents the same key.").to_owned();
        return result;
    }
    let target = SshTarget {
        host: source.alt_host.clone(),
        port: alternative_port(source),
        connect_timeout: ALTERNATIVE_TEST_TIMEOUT,
        ..target(source, auth)
    };
    match SshClient::open(&target, pin, &cancel.flag) {
        Ok(client) => {
            cancel.watch(&client);
            let checked = check_folder(&client, &source.root);
            result.ok = checked.is_ok();
            let good = || tr("Connected. Music folder found.").to_owned();
            result.message = checked.err().unwrap_or_else(good);
        }
        Err(error) if error.status == Status::HostKeyMismatch => {
            result.mismatch = true;
            result.fingerprint = error.fingerprint.unwrap_or_default();
            result.message = tr_args(
                "WARNING: the alternative address (%1) presents a different host key than the main address. It will not be used.",
                &[&format_address(&target.host, target.port)],
            );
        }
        Err(error) => result.message = tr(&error.message).to_owned(),
    }
    result
}

fn check_encoder(access: &Access, id: &str, codec: Codec, cancel: &Cancel) -> EncoderState {
    let client = match access.connect(id, &cancel.flag) {
        Ok(connected) => connected.client,
        Err(error) => {
            let text = match error.error.message.as_str() {
                "" => "cannot connect to the server",
                text => text,
            };
            return EncoderState::Failed(tr(text).to_owned());
        }
    };
    cancel.watch(&client);
    match client.exec(&ffmpeg_check_command(codec), b"", &mut |_| {}, &cancel.flag) {
        Ok(0) => EncoderState::Available,
        Ok(FFMPEG_MISSING_STATUS) => EncoderState::Missing(tr("ffmpeg not found").to_owned()),
        Ok(ENCODER_MISSING_STATUS) => {
            let text = match codec {
                Codec::Opus => "ffmpeg has no Opus encoder",
                Codec::Mp3 => "ffmpeg has no MP3 encoder",
            };
            EncoderState::Missing(tr(text).to_owned())
        }
        Ok(status) => {
            let status = status.to_string();
            EncoderState::Missing(tr_args("ffmpeg failed, status %1", &[&status]))
        }
        Err(error) => EncoderState::Failed(tr_args(
            "the server does not allow running commands: %1",
            &[&error.message],
        )),
    }
}
