//! Access to the servers from worker threads: credentials, pinned keys and sessions.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::covers::{FileAccess, LocalFiles};
use crate::growing::Failure;
use crate::i18n::tr;
use crate::model::SftpSource;
use crate::settings::{SecretKind, Secrets, Settings, key_file_path};
use crate::source_connect::{
    Address, AddressPreference, ConnectContext, ConnectError, Connected, open_source,
};
use crate::ssh::{AbortHandle, Auth, RemoteFile, RemoteReader, SshClient, SshError, Status};
use crate::stream_cache::{Opener, RemoteFetch};
use crate::tags::ReadSeek;
use crate::transcode::ffmpeg_transcode_command;

/// A session idle for this long is probably dropped by the server or a NAT.
const SESSION_IDLE: Duration = Duration::from_secs(30);
/// Every try can block a cover worker for the connect timeout, and each album would wait its own turn.
const CONNECT_RETRY: Duration = Duration::from_secs(60);

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ends a worker: sets the flag it polls and breaks the session it may be waiting for.
#[derive(Default)]
pub(super) struct Cancel {
    pub flag: AtomicBool,
    sessions: Mutex<Vec<AbortHandle>>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.abort_sessions();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub fn abort_sessions(&self) {
        for session in lock(&self.sessions).drain(..) {
            session.abort();
        }
    }

    pub fn watch(&self, client: &SshClient) {
        lock(&self.sessions).push(client.abort_handle());
        if self.is_cancelled() {
            self.abort_sessions();
        }
    }
}

/// What the workers need to connect to the current sources. The library updates it with every change.
pub(super) struct Access {
    data_dir: PathBuf,
    secrets: Arc<dyn Secrets>,
    pub preference: Arc<AddressPreference>,
    /// Sources that are switched on, with the pinned key of the main address.
    enabled: Mutex<HashMap<String, (SftpSource, Option<String>)>>,
}

impl Access {
    pub fn new(
        data_dir: PathBuf,
        secrets: Arc<dyn Secrets>,
        preference: Arc<AddressPreference>,
    ) -> Self {
        Self {
            data_dir,
            secrets,
            preference,
            enabled: Mutex::default(),
        }
    }

    pub fn update(&self, settings: &Settings) {
        let enabled = settings.sources.iter().filter(|source| source.enabled);
        *lock(&self.enabled) = enabled
            .map(|source| {
                let pin = settings.trusted_fingerprint(&source.host, source.port);
                let entry = (source.clone(), pin.map(str::to_owned));
                (source.id.clone(), entry)
            })
            .collect();
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        lock(&self.enabled).contains_key(id)
    }

    /// The login of a source; `typed` replaces the stored password or passphrase unless it is empty.
    pub fn auth(&self, source: &SftpSource, typed: &str) -> Result<Auth, SshError> {
        let secret = |kind| {
            if !typed.is_empty() {
                return Ok(typed.to_owned());
            }
            let stored = self.secrets.get(&source.id, kind);
            stored.map(Option::unwrap_or_default).map_err(|_| {
                let text = tr("The system keychain could not be used");
                SshError::new(Status::AuthFailed, text)
            })
        };
        Ok(if source.use_key {
            Auth::Key {
                path: key_file_path(&self.data_dir, &source.id).unwrap_or_default(),
                passphrase: secret(SecretKind::Passphrase)?,
            }
        } else {
            let password = secret(SecretKind::Password)?;
            // It would only count as a failed login, and servers ban for those.
            if password.is_empty() {
                let text = tr("No password is saved for this server");
                return Err(SshError::new(Status::AuthFailed, text));
            }
            Auth::Password(password)
        })
    }

    /// The source with everything needed to open it, `None` when it is switched off or gone.
    pub fn context(&self, id: &str) -> Option<Result<(SftpSource, ConnectContext), SshError>> {
        let (source, main_pin) = lock(&self.enabled).get(id).cloned()?;
        let auth = self.auth(&source, "");
        Some(auth.map(|auth| {
            let context = ConnectContext {
                auth,
                main_pin,
                preference: self.preference.clone(),
            };
            (source, context)
        }))
    }

    pub fn connect(&self, id: &str, cancel: &AtomicBool) -> Result<Connected, ConnectError> {
        let context = self.context(id).unwrap_or(Err(SshError::cancelled()));
        match context {
            Ok((source, context)) => open_source(&source, &context, cancel),
            Err(error) => Err(ConnectError {
                error,
                reported: Address::Main,
                alternative_skipped: false,
            }),
        }
    }
}

/// An opened track, or a transcode that has not started yet.
struct RemoteTrack {
    client: SshClient,
    file: Option<RemoteFile>,
    command: String,
}

impl RemoteFetch for RemoteTrack {
    fn size(&self) -> u64 {
        self.file.as_ref().map_or(0, |file| file.size)
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let file = self.file.as_ref().ok_or(io::ErrorKind::Unsupported)?;
        file.read_at(offset, buffer)
    }

    fn run(&mut self, on_chunk: &mut dyn FnMut(&[u8]), cancel: &AtomicBool) -> io::Result<()> {
        match self.client.exec(&self.command, b"", on_chunk, cancel) {
            Ok(0) => Ok(()),
            Ok(status) => Err(io::Error::other(format!("exit status {status}"))),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

/// Opens the original file, or the Data saver stream at a bit rate from a position in seconds. `sessions` can break the
/// connection.
pub(super) fn opener(
    access: Arc<Access>,
    source: &str,
    path: &str,
    transcode: Option<(u32, f64)>,
    sessions: Arc<Cancel>,
) -> Opener {
    let (source, path) = (source.to_owned(), path.to_owned());
    Box::new(move |cancel| {
        let command = match transcode {
            Some((kbps, start)) => ffmpeg_transcode_command(&path, start, kbps),
            None => Some(String::new()),
        };
        let command = command.ok_or(Failure::Unsupported)?;
        let connected = access.connect(&source, cancel);
        let client = connected.map_err(|_| Failure::Connect)?.client;
        sessions.watch(&client);
        let file = if transcode.is_none() {
            client.open_sftp().map_err(|_| Failure::Connect)?;
            Some(client.open_file(&path).map_err(|_| Failure::NotFound)?)
        } else {
            None
        };
        Ok(Box::new(RemoteTrack {
            client,
            file,
            command,
        }))
    })
}

#[derive(Default)]
struct Session {
    client: Option<(SshClient, Instant)>,
    failed_at: Option<Instant>,
}

/// Files of the library for the cover and lyrics lookups, over one session per server.
pub(super) struct Files {
    access: Arc<Access>,
    cancel: Arc<Cancel>,
    /// The inner lock is held while connecting, so that several workers share the attempt.
    sessions: Mutex<HashMap<String, Arc<Mutex<Session>>>>,
}

impl Files {
    pub fn new(access: Arc<Access>, cancel: Arc<Cancel>) -> Self {
        Self {
            access,
            cancel,
            sessions: Mutex::default(),
        }
    }

    /// The source was edited, switched or removed: nothing known about its connection holds any more.
    pub fn forget(&self, source: &str) {
        lock(&self.sessions).remove(source);
    }

    fn session(&self, source: &str) -> Option<SshClient> {
        if !self.access.is_enabled(source) {
            return None;
        }
        let slot = {
            let mut sessions = lock(&self.sessions);
            sessions.entry(source.to_owned()).or_default().clone()
        };
        let mut session = lock(&slot);
        if let Some((client, used)) = &mut session.client
            && used.elapsed() <= SESSION_IDLE
            && client.is_open()
        {
            *used = Instant::now();
            return Some(client.clone());
        }
        session.client = None;
        if session
            .failed_at
            .is_some_and(|at| at.elapsed() < CONNECT_RETRY)
        {
            return None;
        }
        let client = self.access.connect(source, &self.cancel.flag);
        let client = client.ok().map(|c| c.client).filter(|client| {
            self.cancel.watch(client);
            client.open_sftp().is_ok()
        });
        match client {
            Some(client) => {
                session.failed_at = None;
                session.client = Some((client.clone(), Instant::now()));
                Some(client)
            }
            None => {
                session.failed_at = Some(Instant::now());
                None
            }
        }
    }

    fn close(&self, source: &str) {
        let slot = lock(&self.sessions).get(source).cloned();
        if let Some(slot) = slot {
            lock(&slot).client = None;
        }
    }
}

impl FileAccess for Files {
    fn read(&self, source: &str, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
        if source.is_empty() {
            return LocalFiles.read(source, path, max_bytes);
        }
        let file = self.session(source)?.open_file(path).ok()?;
        if file.size > max_bytes {
            return None;
        }
        let mut data = vec![0; file.size as usize];
        let mut got = 0;
        while got < data.len() {
            match file.read_at(got as u64, &mut data[got..]) {
                Ok(count) if count > 0 => got += count,
                _ => return None,
            }
        }
        Some(data)
    }

    fn list(&self, source: &str, dir: &str) -> Option<Vec<String>> {
        if source.is_empty() {
            return LocalFiles.list(source, dir);
        }
        let entries = self.session(source)?.list_dir(dir).or_else(|error| {
            // The session may have gone stale: connect once more before giving up on this folder.
            self.close(source);
            self.session(source).ok_or(error)?.list_dir(dir)
        });
        let Ok(entries) = entries else {
            self.close(source);
            return None;
        };
        let files = entries.into_iter().filter(|entry| !entry.is_dir);
        Some(files.map(|entry| entry.name).collect())
    }

    fn open(&self, source: &str, path: &str) -> Option<Box<dyn ReadSeek>> {
        if source.is_empty() {
            return LocalFiles.open(source, path);
        }
        let file = self.session(source)?.open_file(path).ok()?;
        Some(Box::new(RemoteReader::new(file)))
    }
}
