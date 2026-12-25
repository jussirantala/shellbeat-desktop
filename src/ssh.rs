//! SSH and SFTP client with a blocking API over a private async runtime.
//! Secrets are only handed to the SSH library, never logged and never put into error texts.

use std::cell::Cell;
use std::fs::File;
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use pkcs8 as _;
use russh::ChannelMsg;
use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh_sftp::client::{RawSftpSession, error::Error as SftpError};
use russh_sftp::protocol::{FileAttributes, OpenFlags, SftpHandle, StatusCode};
use tokio::net::TcpStream;
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const EXEC_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Every SFTP server has to support reads of this size.
const READ_CHUNK: usize = 32 * 1024;
const PARALLEL_READS: usize = 64;
const BLOCK_SIZE: usize = 64 * 1024;
const MAX_FOLDER_ENTRIES: usize = 1_000_000;
const MAX_KEY_FILE_BYTES: u64 = 1024 * 1024;

/// Reads of this size keep a high-latency link full.
pub const READ_WINDOW: usize = READ_CHUNK * PARALLEL_READS;
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("ssh")
        .enable_all()
        .build()
        .expect("the SSH runtime starts")
});

/// No `Debug`: it holds secrets.
#[derive(Clone)]
pub enum Auth {
    Password(String),
    /// An empty passphrase means none.
    Key {
        path: PathBuf,
        passphrase: String,
    },
}

#[derive(Clone)]
pub struct SshTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: Auth,
    /// Time allowed to open the TCP connection, for each address the host name has.
    pub connect_timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    ConnectFailed,
    HostKeyUnknown,
    HostKeyMismatch,
    AuthFailed,
    ProtocolError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshError {
    pub status: Status,
    pub message: String,
    /// The host key the server presented ("SHA256:<base64>"), when opening got that far.
    pub fingerprint: Option<String>,
}

impl SshError {
    pub(crate) fn new(status: Status, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            fingerprint: None,
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self::new(Status::ConnectFailed, "Cancelled")
    }

    fn protocol(what: &str, cause: impl std::fmt::Display) -> Self {
        Self::new(Status::ProtocolError, format!("{what}: {cause}"))
    }
}

impl std::fmt::Display for SshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SshError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

/// Accepts exactly the pinned host key. Refusing the key ends the handshake, so no credentials can follow.
struct HostKeyCheck {
    pinned: Option<String>,
    presented: Arc<Mutex<Option<String>>>,
}

impl client::Handler for HostKeyCheck {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        let trusted = self.pinned.as_ref() == Some(&fingerprint);
        if let Ok(mut presented) = self.presented.lock() {
            *presented = Some(fingerprint);
        }
        Ok(trusted)
    }
}

/// One SSH session with an optional SFTP subsystem. Clones share the session, which closes with the last clone and
/// the last open file.
#[derive(Clone)]
pub struct SshClient(Arc<Connection>);

struct Connection {
    handle: Handle<HostKeyCheck>,
    sftp: OnceCell<Arc<RawSftpSession>>,
    aborted: watch::Sender<bool>,
    fingerprint: String,
}

/// Aborts a session from elsewhere without keeping it open.
pub struct AbortHandle(watch::Sender<bool>);

impl AbortHandle {
    pub fn abort(&self) {
        self.0.send_replace(true);
    }
}

impl Connection {
    /// Runs a future on the calling thread until it is done or the connection is aborted.
    fn run<T>(&self, work: impl Future<Output = Result<T, SshError>>) -> Result<T, SshError> {
        RUNTIME.block_on(async {
            let mut aborted = self.aborted.subscribe();
            tokio::select! {
                biased;
                _ = aborted.wait_for(|aborted| *aborted) => Err(SshError::cancelled()),
                result = work => result,
            }
        })
    }

    async fn sftp(&self) -> Result<&Arc<RawSftpSession>, SshError> {
        const WHAT: &str = "SFTP unavailable";
        self.sftp
            .get_or_try_init(|| async {
                let start = async {
                    let mut channel = self
                        .handle
                        .channel_open_session()
                        .await
                        .map_err(|e| SshError::protocol(WHAT, e))?;
                    channel
                        .request_subsystem(true, "sftp")
                        .await
                        .map_err(|e| SshError::protocol(WHAT, e))?;
                    loop {
                        match channel.wait().await {
                            Some(ChannelMsg::Success) => break,
                            Some(ChannelMsg::WindowAdjusted { .. }) => {}
                            _ => return Err(SshError::protocol(WHAT, "refused by the server")),
                        }
                    }
                    let sftp = RawSftpSession::new(channel.into_stream());
                    sftp.set_timeout(SESSION_TIMEOUT.as_secs());
                    sftp.init().await.map_err(|e| SshError::protocol(WHAT, e))?;
                    Ok(Arc::new(sftp))
                };
                timeout(SESSION_TIMEOUT, start)
                    .await
                    .unwrap_or_else(|_| Err(SshError::protocol(WHAT, "timeout")))
            })
            .await
    }
}

async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        sleep(Duration::from_millis(50)).await;
    }
}

async fn connect_socket(target: &SshTarget) -> Result<TcpStream, SshError> {
    let addresses = tokio::net::lookup_host((target.host.as_str(), target.port))
        .await
        .map_err(|_| SshError::new(Status::ConnectFailed, "Cannot resolve host name"))?;
    for address in addresses {
        if let Ok(Ok(socket)) = timeout(target.connect_timeout, TcpStream::connect(address)).await {
            // Small SFTP requests must not wait for each other.
            let _ = socket.set_nodelay(true);
            return Ok(socket);
        }
    }
    Err(SshError::new(
        Status::ConnectFailed,
        "Cannot connect to server",
    ))
}

/// Reads an OpenSSH or PEM private key.
fn load_key(path: &Path, passphrase: &str) -> Option<PrivateKey> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(MAX_KEY_FILE_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let decode = |passphrase| russh::keys::decode_secret_key(&text, passphrase).ok();
    // A passphrase given for an unencrypted key is ignored.
    Some(passphrase)
        .filter(|p| !p.is_empty())
        .and_then(|p| decode(Some(p)))
        .or_else(|| decode(None))
}

async fn authenticate(handle: &mut Handle<HostKeyCheck>, target: &SshTarget) -> bool {
    let result = match &target.auth {
        Auth::Password(password) => {
            handle
                .authenticate_password(&target.user, password.as_str())
                .await
        }
        Auth::Key { path, passphrase } => {
            let Some(key) = load_key(path, passphrase) else {
                return false;
            };
            let hash = if key.algorithm().is_rsa() {
                // Never SHA-1, whatever the server says.
                let best = handle.best_supported_rsa_hash().await.ok().flatten();
                Some(best.flatten().unwrap_or(HashAlg::Sha512))
            } else {
                None
            };
            handle
                .authenticate_publickey(
                    &target.user,
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await
        }
    };
    result.is_ok_and(|r| r.success())
}

impl SshClient {
    /// Connects, checks the host key, then authenticates. Credentials are sent only after the host key matched
    /// `pinned`; without a pin nothing is sent and the error is `HostKeyUnknown` with the fingerprint filled in.
    pub fn open(
        target: &SshTarget,
        pinned: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<Self, SshError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(SshError::cancelled());
        }
        RUNTIME.block_on(async {
            tokio::select! {
                biased;
                _ = wait_for_cancel(cancel) => Err(SshError::cancelled()),
                result = Self::open_async(target, pinned) => result,
            }
        })
    }

    async fn open_async(target: &SshTarget, pinned: Option<&str>) -> Result<Self, SshError> {
        let socket = connect_socket(target).await?;
        let pinned = pinned.filter(|p| !p.is_empty()).map(str::to_owned);
        let presented = Arc::new(Mutex::new(None));
        let check = HostKeyCheck {
            pinned: pinned.clone(),
            presented: presented.clone(),
        };
        let mut config = client::Config::default();
        config.window_size = 2 * READ_WINDOW as u32;
        let handshake = timeout(
            SESSION_TIMEOUT,
            client::connect_stream(Arc::new(config), socket, check),
        )
        .await;
        let fingerprint = presented.lock().ok().and_then(|p| p.clone());
        let fail = |status, message: String| SshError {
            status,
            message,
            fingerprint: fingerprint.clone(),
        };
        let handshake_failed = |cause: String| {
            let message = format!("SSH handshake failed: {cause}");
            match (&fingerprint, &pinned) {
                (Some(_), None) => fail(
                    Status::HostKeyUnknown,
                    "The host key is not trusted yet".into(),
                ),
                (Some(seen), Some(pinned)) if seen != pinned => {
                    fail(Status::HostKeyMismatch, "The host key has changed".into())
                }
                _ => fail(Status::ConnectFailed, message),
            }
        };
        let mut handle = match handshake {
            Ok(Ok(handle)) => handle,
            Ok(Err(error)) => return Err(handshake_failed(error.to_string())),
            Err(_) => return Err(handshake_failed("timeout".into())),
        };
        let accepted = timeout(SESSION_TIMEOUT, authenticate(&mut handle, target)).await;
        if accepted != Ok(true) {
            let message = match target.auth {
                Auth::Password(_) => "Password authentication failed",
                Auth::Key { .. } => "Key authentication failed (wrong key, passphrase or user)",
            };
            return Err(fail(Status::AuthFailed, message.into()));
        }
        Ok(Self(Arc::new(Connection {
            handle,
            sftp: OnceCell::new(),
            aborted: watch::Sender::new(false),
            fingerprint: fingerprint.unwrap_or_default(),
        })))
    }

    /// The host key the server presented.
    pub fn fingerprint(&self) -> &str {
        &self.0.fingerprint
    }

    /// Makes every running and later call on this session, its clones and its files fail at once.
    pub fn abort(&self) {
        self.abort_handle().abort();
    }

    pub fn abort_handle(&self) -> AbortHandle {
        AbortHandle(self.0.aborted.clone())
    }

    /// Starts the SFTP subsystem. The other SFTP calls do this when needed.
    pub fn open_sftp(&self) -> Result<(), SshError> {
        self.0.run(async { self.0.sftp().await.map(|_| ()) })
    }

    /// The folders and regular files of a folder; symlinks and specials are not followed.
    pub fn list_dir(&self, path: &str) -> Result<Vec<SftpEntry>, SshError> {
        self.0.run(async {
            let sftp = self.0.sftp().await?;
            let handle = sftp
                .opendir(sftp_path(path))
                .await
                .map_err(|e| SshError::protocol("Cannot open folder", e))?
                .handle;
            let mut entries = Vec::new();
            let result = loop {
                let names = match sftp.readdir(handle.clone()).await {
                    Ok(names) if !names.files.is_empty() => names.files,
                    Ok(_) => break Ok(entries),
                    Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                        break Ok(entries);
                    }
                    Err(e) => break Err(SshError::protocol("Cannot read folder", e)),
                };
                entries.extend(names.into_iter().filter_map(|file| {
                    let name = file.filename;
                    let wanted = file.attrs.is_dir() || file.attrs.is_regular();
                    (wanted && name != "." && name != "..").then(|| entry(name, &file.attrs))
                }));
                if entries.len() > MAX_FOLDER_ENTRIES {
                    break Err(SshError::protocol("Cannot read folder", "too many entries"));
                }
            };
            let _ = sftp.close(handle).await;
            result
        })
    }

    /// Follows symlinks. `name` is the given path.
    pub fn stat(&self, path: &str) -> Result<SftpEntry, SshError> {
        self.0.run(async {
            let sftp = self.0.sftp().await?;
            let attrs = sftp
                .stat(sftp_path(path))
                .await
                .map_err(|e| SshError::protocol("Cannot stat", e))?
                .attrs;
            Ok(entry(path.to_owned(), &attrs))
        })
    }

    pub fn open_file(&self, path: &str) -> Result<RemoteFile, SshError> {
        self.0.run(async {
            let sftp = self.0.sftp().await?;
            let size = sftp
                .stat(path)
                .await
                .map_err(|e| SshError::protocol("Cannot stat file", e))?
                .attrs
                .size
                .ok_or_else(|| SshError::protocol("Cannot stat file", "no size"))?;
            let handle = sftp
                .open(path, OpenFlags::READ, FileAttributes::default())
                .await
                .map_err(|e| SshError::protocol("Cannot open file", e))?
                .handle;
            Ok(RemoteFile {
                size,
                connection: self.0.clone(),
                sftp: sftp.clone(),
                handle,
            })
        })
    }

    /// Runs a command: `stdin` is sent and closed, stdout chunks go to `on_output`, stderr is discarded.
    /// Returns the exit status, -1 when the server sent none.
    pub fn exec(
        &self,
        command: &str,
        stdin: &[u8],
        on_output: &mut dyn FnMut(&[u8]),
        cancel: &AtomicBool,
    ) -> Result<i32, SshError> {
        self.0.run(async {
            let start = async {
                let channel = self.0.handle.channel_open_session().await?;
                channel.exec(true, command).await?;
                Ok::<_, russh::Error>(channel)
            };
            let channel = tokio::select! {
                biased;
                _ = wait_for_cancel(cancel) => return Err(SshError::cancelled()),
                started = timeout(SESSION_TIMEOUT, start) => match started {
                    Ok(Ok(channel)) => channel,
                    Ok(Err(e)) => return Err(SshError::protocol("Cannot open channel", e)),
                    Err(_) => return Err(SshError::protocol("Cannot open channel", "timeout")),
                },
            };
            let (mut output, input) = channel.split();
            let last_progress = Cell::new(Instant::now());
            let send = async {
                for chunk in stdin.chunks(READ_CHUNK) {
                    input.data_bytes(chunk.to_vec()).await?;
                    last_progress.set(Instant::now());
                }
                input.eof().await
            };
            let transfer = async {
                tokio::pin!(send);
                let mut sending = true;
                let mut finished = false;
                let mut status = -1;
                loop {
                    let message = tokio::select! {
                        // A failed send means that the command or the connection ended, which `output` tells apart.
                        _ = &mut send, if sending => {
                            sending = false;
                            continue;
                        }
                        message = output.wait() => message,
                        _ = sleep(Duration::from_millis(500)) => {
                            if last_progress.get().elapsed() >= EXEC_IDLE_TIMEOUT {
                                return Err(SshError::new(Status::ProtocolError, "Command timed out"));
                            }
                            continue;
                        }
                    };
                    last_progress.set(Instant::now());
                    match message {
                        Some(ChannelMsg::Data { data }) => on_output(&data),
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            status = i32::try_from(exit_status).unwrap_or(-1);
                        }
                        Some(ChannelMsg::Eof) => finished = true,
                        Some(ChannelMsg::Close) => return Ok(status),
                        Some(ChannelMsg::Failure) => {
                            return Err(SshError::new(Status::ProtocolError, "Cannot run command"));
                        }
                        Some(_) => {}
                        None if finished => return Ok(status),
                        None => {
                            return Err(SshError::protocol(
                                "Cannot read command output",
                                "connection lost",
                            ));
                        }
                    }
                }
            };
            let result = tokio::select! {
                biased;
                _ = wait_for_cancel(cancel) => Err(SshError::cancelled()),
                result = transfer => result,
            };
            if result.is_err() {
                // Closing the channel ends the remote command.
                let _ = timeout(Duration::from_secs(1), input.close()).await;
            }
            result
        })
    }
}

fn sftp_path(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

fn entry(name: String, attrs: &FileAttributes) -> SftpEntry {
    SftpEntry {
        name,
        is_dir: attrs.is_dir(),
        size: attrs.size.unwrap_or(0),
        mtime: attrs.mtime.map_or(0, i64::from),
    }
}

/// An open remote file. Keeps the session open.
pub struct RemoteFile {
    pub size: u64,
    connection: Arc<Connection>,
    sftp: Arc<RawSftpSession>,
    handle: SftpHandle,
}

impl RemoteFile {
    /// Fills `buffer` from `offset` with parallel requests and returns the bytes read: less than asked only at the
    /// end of the file or when a later part failed. Buffers of [`READ_WINDOW`] or more keep a slow link full.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.size.saturating_sub(offset);
        let mut end = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let work = async {
            let mut reads = JoinSet::new();
            let mut next = 0;
            let mut failure = None;
            loop {
                while next < end && reads.len() < PARALLEL_READS {
                    let length = READ_CHUNK.min(end - next);
                    let (sftp, handle) = (self.sftp.clone(), self.handle.clone());
                    let start = next;
                    reads.spawn(async move {
                        let (data, error) =
                            read_chunk(&sftp, handle, offset + start as u64, length).await;
                        (start, length, data, error)
                    });
                    next += length;
                }
                let Some(read) = reads.join_next().await else {
                    break;
                };
                let (start, length, data, error) =
                    read.map_err(|e| SshError::protocol("Cannot read file", e))?;
                buffer[start..start + data.len()].copy_from_slice(&data);
                if data.len() < length && start + data.len() < end {
                    end = start + data.len();
                    failure = error;
                }
            }
            match failure {
                Some(error) if end == 0 => Err(SshError::protocol("Cannot read file", error)),
                _ => Ok(end),
            }
        };
        self.connection.run(work).map_err(io::Error::other)
    }
}

/// Reads until `length` bytes, the end of the file or an error. Servers may answer with less than asked.
async fn read_chunk(
    sftp: &RawSftpSession,
    handle: SftpHandle,
    offset: u64,
    length: usize,
) -> (Vec<u8>, Option<SftpError>) {
    let mut data = Vec::with_capacity(length);
    while data.len() < length {
        let want = length - data.len();
        match sftp
            .read(handle.clone(), offset + data.len() as u64, want as u32)
            .await
        {
            Ok(part) if part.data.is_empty() => break,
            Ok(part) => data.extend_from_slice(&part.data[..part.data.len().min(want)]),
            Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break,
            Err(error) => return (data, Some(error)),
        }
    }
    (data, None)
}

impl Drop for RemoteFile {
    fn drop(&mut self) {
        let (sftp, handle) = (self.sftp.clone(), std::mem::take(&mut self.handle));
        RUNTIME.spawn(async move { sftp.close(handle).await });
    }
}

/// Random access over a remote file with a one-block cache, so that tag parsers read header and footer ranges without
/// transferring the whole file.
pub struct RemoteReader {
    file: RemoteFile,
    position: u64,
    block_start: u64,
    block: Vec<u8>,
    transferred: u64,
}

impl RemoteReader {
    pub fn new(file: RemoteFile) -> Self {
        Self {
            file,
            position: 0,
            block_start: 0,
            block: Vec::new(),
            transferred: 0,
        }
    }

    pub fn bytes_transferred(&self) -> u64 {
        self.transferred
    }

    fn fetch(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let got = self.file.read_at(self.position, buffer)?;
        self.transferred += got as u64;
        if got == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into()); // the file shrank
        }
        Ok(got)
    }
}

impl Read for RemoteReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.file.size.saturating_sub(self.position);
        if left == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let got = if buffer.len() >= BLOCK_SIZE && left >= BLOCK_SIZE as u64 {
            self.fetch(buffer)? // large reads bypass the cache
        } else {
            let cached = self.block_start..self.block_start + self.block.len() as u64;
            if !cached.contains(&self.position) {
                let mut block = vec![0; left.min(BLOCK_SIZE as u64) as usize];
                let got = self.fetch(&mut block)?;
                block.truncate(got);
                self.block = block;
                self.block_start = self.position;
            }
            let mut cached = &self.block[(self.position - self.block_start) as usize..];
            cached.read(buffer)?
        };
        self.position += got as u64;
        Ok(got)
    }
}

impl Seek for RemoteReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let position = match to {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.file.size.checked_add_signed(delta),
        };
        self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

/// An SSH server on 127.0.0.1 with an in-memory SFTP tree.
#[cfg(test)]
pub(crate) mod test_server {
    use super::*;
    use russh::keys::{Algorithm, PublicKey, key::safe_rng};
    use russh::server::{self, Auth as Reply, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
    use russh::{Channel, ChannelId};
    use russh_sftp::protocol::{Attrs, Data, File, Handle as SftpReply, Name};
    use russh_sftp::protocol::{Status as SftpStatus, Version};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::AtomicUsize;

    pub const USER: &str = "listener";
    pub const PASS: &str = "correct horse";
    pub const REGULAR: u32 = 0o100644;
    pub const SYMLINK: u32 = 0o120777;
    pub const MTIME: u32 = 1000;

    /// Output and exit status of a command, or `None` to drop the connection.
    pub type Exec = dyn Fn(&str, &[u8]) -> Option<(Vec<u8>, u32)> + Send + Sync;

    pub struct Shared {
        /// Path to mode and content. The folder "/locked" cannot be listed.
        pub files: Mutex<BTreeMap<String, (u32, Vec<u8>)>>,
        pub client_key: Mutex<Option<PublicKey>>,
        /// Every credential that arrived.
        pub logins: Mutex<Vec<String>>,
        pub sessions: AtomicUsize,
        /// Longest answer to a read request.
        pub max_read: AtomicUsize,
        exec: Box<Exec>,
    }

    pub struct TestServer {
        pub port: u16,
        pub fingerprint: String,
        pub shared: Arc<Shared>,
    }

    impl TestServer {
        pub fn start(
            exec: impl Fn(&str, &[u8]) -> Option<(Vec<u8>, u32)> + Send + Sync + 'static,
        ) -> Self {
            let key = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
            let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
            let mut config = server::Config::default();
            config.keys = vec![key];
            config.auth_rejection_time = Duration::ZERO;
            let config = Arc::new(config);
            let shared = Arc::new(Shared {
                files: Mutex::default(),
                client_key: Mutex::default(),
                logins: Mutex::default(),
                sessions: AtomicUsize::new(0),
                max_read: AtomicUsize::new(usize::MAX),
                exec: Box::new(exec),
            });
            let listener = RUNTIME
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let state = shared.clone();
            RUNTIME.spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let (config, state) = (config.clone(), state.clone());
                    tokio::spawn(async move {
                        state.sessions.fetch_add(1, Ordering::SeqCst);
                        let connection = Connection {
                            shared: state.clone(),
                            channels: HashMap::new(),
                        };
                        if let Ok(session) = server::run_stream(config, socket, connection).await {
                            let _ = session.await;
                        }
                        state.sessions.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
            Self {
                port,
                fingerprint,
                shared,
            }
        }

        pub fn add(&self, path: &str, content: impl Into<Vec<u8>>) {
            self.add_mode(path, REGULAR, content);
        }

        pub fn add_mode(&self, path: &str, mode: u32, content: impl Into<Vec<u8>>) {
            let mut files = self.shared.files.lock().unwrap();
            files.insert(path.into(), (mode, content.into()));
        }

        pub fn logins(&self) -> Vec<String> {
            self.shared.logins.lock().unwrap().clone()
        }

        pub fn target(&self, auth: Auth) -> SshTarget {
            SshTarget {
                host: "127.0.0.1".into(),
                port: self.port,
                user: USER.into(),
                auth,
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            }
        }

        pub fn connect(&self) -> SshClient {
            let target = self.target(Auth::Password(PASS.into()));
            SshClient::open(&target, Some(&self.fingerprint), &AtomicBool::new(false)).unwrap()
        }
    }

    struct Connection {
        shared: Arc<Shared>,
        channels: HashMap<ChannelId, Channel<Msg>>,
    }

    impl Connection {
        fn log(&self, login: String) {
            self.shared.logins.lock().unwrap().push(login);
        }
    }

    impl server::Handler for Connection {
        type Error = russh::Error;

        async fn auth_password(&mut self, user: &str, pass: &str) -> Result<Reply, Self::Error> {
            self.log(format!("password {user}"));
            Ok(if user == USER && pass == PASS {
                Reply::Accept
            } else {
                Reply::reject()
            })
        }

        async fn auth_publickey(
            &mut self,
            user: &str,
            key: VerifiedPublicKey<'_>,
        ) -> Result<Reply, Self::Error> {
            self.log(format!("{} {user}", key.algorithm));
            let known = self.shared.client_key.lock().unwrap();
            let known = known.as_ref().map(PublicKey::key_data) == Some(key.public_key.key_data());
            Ok(if known {
                Reply::Accept
            } else {
                Reply::reject()
            })
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<Msg>,
            reply: ChannelOpenHandle,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.channels.insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            id: ChannelId,
            _: &str,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(id)?;
            let channel = self.channels.remove(&id).unwrap();
            let files = Files {
                shared: self.shared.clone(),
                listings: HashMap::new(),
            };
            russh_sftp::server::run(channel.into_stream(), files).await;
            Ok(())
        }

        /// The command "hang" never ends.
        async fn exec_request(
            &mut self,
            id: ChannelId,
            command: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(id)?;
            let mut channel = self.channels.remove(&id).unwrap();
            let command = String::from_utf8(command.to_vec()).unwrap();
            let (shared, handle) = (self.shared.clone(), session.handle());
            tokio::spawn(async move {
                let mut stdin = Vec::new();
                loop {
                    match channel.wait().await {
                        Some(ChannelMsg::Data { data }) => stdin.extend_from_slice(&data),
                        Some(ChannelMsg::Eof) if command != "hang" => break,
                        Some(_) => {}
                        None => return,
                    }
                }
                let Some((output, status)) = (shared.exec)(&command, &stdin) else {
                    let _ = handle
                        .disconnect(
                            russh::Disconnect::ByApplication,
                            String::new(),
                            String::new(),
                        )
                        .await;
                    return;
                };
                let _ = channel.extended_data(1, &b"noise on stderr"[..]).await;
                let _ = channel.data(&output[..]).await;
                let _ = channel.exit_status(status).await;
                let _ = channel.eof().await;
                let _ = channel.close().await;
            });
            Ok(())
        }
    }

    struct Files {
        shared: Arc<Shared>,
        listings: HashMap<SftpHandle, Vec<File>>,
    }

    impl Files {
        fn attributes(&self, path: &str) -> Result<FileAttributes, StatusCode> {
            let files = self.shared.files.lock().unwrap();
            let folder = format!("{}/", path.trim_end_matches('/'));
            let (mode, size) = match files.get(path) {
                Some((mode, content)) => (*mode, content.len()),
                None if files.keys().any(|p| p.starts_with(&folder)) => (0o040755, 0),
                None => return Err(StatusCode::NoSuchFile),
            };
            Ok(FileAttributes {
                size: Some(size as u64),
                permissions: Some(mode),
                mtime: Some(MTIME),
                ..Default::default()
            })
        }
    }

    impl russh_sftp::server::Handler for Files {
        type Error = StatusCode;

        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _: u32,
            _: HashMap<String, String>,
        ) -> Result<Version, StatusCode> {
            Ok(Version::new())
        }

        async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
            let attrs = self.attributes(&path)?;
            Ok(Attrs { id, attrs })
        }

        async fn open(
            &mut self,
            id: u32,
            path: String,
            _: OpenFlags,
            _: FileAttributes,
        ) -> Result<SftpReply, StatusCode> {
            self.attributes(&path)?;
            let handle = path.into();
            Ok(SftpReply { id, handle })
        }

        async fn read(
            &mut self,
            id: u32,
            handle: SftpHandle,
            offset: u64,
            len: u32,
        ) -> Result<Data, StatusCode> {
            let files = self.shared.files.lock().unwrap();
            let path = String::from_utf8_lossy(handle.as_bytes());
            let (_, content) = files.get(&*path).ok_or(StatusCode::NoSuchFile)?;
            let rest = content.get(offset as usize..).unwrap_or_default();
            let len = rest
                .len()
                .min(len as usize)
                .min(self.shared.max_read.load(Ordering::SeqCst));
            if len == 0 {
                return Err(StatusCode::Eof);
            }
            let data = rest[..len].to_vec();
            Ok(Data { id, data })
        }

        async fn opendir(&mut self, id: u32, path: String) -> Result<SftpReply, StatusCode> {
            if path == "/locked" {
                return Err(StatusCode::PermissionDenied);
            }
            if !self.attributes(&path)?.is_dir() {
                return Err(StatusCode::Failure);
            }
            let folder = format!("{}/", path.trim_end_matches('/'));
            let mut names: Vec<String> = {
                let files = self.shared.files.lock().unwrap();
                let inside = files.keys().filter_map(|p| p.strip_prefix(&folder));
                inside
                    .filter_map(|p| p.split('/').next())
                    .map(str::to_owned)
                    .collect()
            };
            names.dedup();
            let mut listing = vec![File::dummy("."), File::dummy("..")];
            for name in names {
                let attrs = self.attributes(&format!("{folder}{name}"))?;
                listing.push(File::new(name, attrs));
            }
            let handle = SftpHandle::from(path);
            self.listings.insert(handle.clone(), listing);
            Ok(SftpReply { id, handle })
        }

        async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, StatusCode> {
            let files = self.listings.remove(&handle).ok_or(StatusCode::Eof)?;
            Ok(Name { id, files })
        }

        async fn close(&mut self, id: u32, _: SftpHandle) -> Result<SftpStatus, StatusCode> {
            Ok(SftpStatus {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::*;
    use super::*;

    static GO: AtomicBool = AtomicBool::new(false);

    fn password(text: &str) -> Auth {
        Auth::Password(text.into())
    }

    fn quiet_server() -> TestServer {
        TestServer::start(|_, _| Some((Vec::new(), 0)))
    }

    fn open_error(server: &TestServer, auth: Auth, pin: Option<&str>) -> SshError {
        SshClient::open(&server.target(auth), pin, &GO)
            .err()
            .unwrap()
    }

    #[test]
    fn credentials_wait_for_the_pinned_host_key() {
        let server = quiet_server();
        let seen = Some(server.fingerprint.clone());
        for (pin, status) in [
            (None, Status::HostKeyUnknown),
            (Some(""), Status::HostKeyUnknown),
            (Some("SHA256:AAAA"), Status::HostKeyMismatch),
        ] {
            let error = open_error(&server, password(PASS), pin);
            assert_eq!((error.status, error.fingerprint), (status, seen.clone()));
        }
        assert_eq!(server.logins(), [""; 0]);
        assert_eq!(server.connect().fingerprint(), server.fingerprint);
        assert_eq!(server.logins(), [format!("password {USER}")]);
    }

    #[test]
    fn a_wrong_password_is_not_repeated_in_the_error() {
        let server = quiet_server();
        let error = open_error(&server, password("hunter2"), Some(&server.fingerprint));
        assert_eq!(error.status, Status::AuthFailed);
        assert!(!format!("{error:?}").contains("hunter2"));
    }

    #[test]
    fn unreachable_and_cancelled() {
        let mut target = quiet_server().target(password(PASS));
        // A listener that never answers the handshake.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        target.port = silent.local_addr().unwrap().port();
        let cancel = AtomicBool::new(false);
        let error = std::thread::scope(|scope| {
            let open = scope.spawn(|| SshClient::open(&target, None, &cancel).err().unwrap());
            let accepted = silent.accept().unwrap();
            cancel.store(true, Ordering::Relaxed);
            let error = open.join().unwrap();
            drop(accepted);
            error
        });
        assert_eq!(error, SshError::cancelled());
        drop(silent);
        let error = SshClient::open(&target, None, &GO).err().unwrap();
        assert_eq!(error.status, Status::ConnectFailed);
        assert_eq!(error.message, "Cannot connect to server");
    }

    #[test]
    fn keys_of_every_format() {
        let folder = tempfile::tempdir().unwrap();
        let server = quiet_server();
        let formats: [(&str, &[&str]); 6] = [
            ("ed25519", &["-t", "ed25519"]),
            ("ecdsa", &["-t", "ecdsa"]),
            ("ecdsa-pem", &["-t", "ecdsa", "-m", "PEM"]),
            ("rsa", &["-t", "rsa", "-b", "2048"]),
            ("rsa-pem", &["-t", "rsa", "-b", "2048", "-m", "PEM"]),
            ("rsa-pkcs8", &["-t", "rsa", "-b", "2048", "-m", "PKCS8"]),
        ];
        for (name, arguments) in formats {
            for phrase in ["", "open sesame"] {
                if name == "ecdsa-pem" && !phrase.is_empty() {
                    continue; // russh cannot decrypt the traditional EC format
                }
                let path = folder.path().join(format!("{name}{}", phrase.len()));
                let made = std::process::Command::new("ssh-keygen")
                    .args(["-q", "-N", phrase, "-f"])
                    .arg(&path)
                    .args(arguments)
                    .status()
                    .expect("ssh-keygen is installed");
                assert!(made.success());
                let public = russh::keys::load_public_key(path.with_extension("pub")).unwrap();
                *server.shared.client_key.lock().unwrap() = Some(public);
                let key = |phrase: &str| Auth::Key {
                    path: path.clone(),
                    passphrase: phrase.into(),
                };
                let open = |auth| {
                    let target = server.target(auth);
                    SshClient::open(&target, Some(&server.fingerprint), &GO).map(|_| ())
                };
                assert_eq!(open(key(phrase)), Ok(()), "{name} {phrase:?}");
                if phrase.is_empty() {
                    assert_eq!(open(key("needless")), Ok(()), "{name}");
                } else {
                    let error = open(key("wrong")).unwrap_err();
                    assert_eq!(error.status, Status::AuthFailed, "{name}");
                }
            }
        }
        let logins = server.logins();
        assert!(logins.iter().any(|l| l.starts_with("rsa-sha2-512 ")));
        assert!(!logins.iter().any(|l| l.starts_with("ssh-rsa ")));
    }

    #[test]
    fn folders_and_files() {
        let server = quiet_server();
        server.add("/music/a.mp3", "abc");
        server.add("/music/sub/b.mp3", "b");
        server.add_mode("/music/link.mp3", SYMLINK, "");
        let client = server.connect();
        let mut entries = client.list_dir("/music").unwrap();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let expected = |name: &str, is_dir, size| SftpEntry {
            name: name.into(),
            is_dir,
            size,
            mtime: MTIME.into(),
        };
        assert_eq!(
            entries,
            [expected("a.mp3", false, 3), expected("sub", true, 0)]
        );
        assert!(client.stat("/music/sub").unwrap().is_dir);
        let missing = client.stat("/nowhere").unwrap_err();
        assert_eq!(missing.status, Status::ProtocolError);
        assert!(client.list_dir("/nowhere").is_err() && client.open_file("/nowhere").is_err());
    }

    fn pattern(length: usize) -> Vec<u8> {
        (0..length).map(|i| (i / 7 + i / 251) as u8).collect()
    }

    #[test]
    fn reads_are_complete_and_ordered() {
        let server = quiet_server();
        let content = pattern(READ_WINDOW + 100_001);
        server.add("/big", content.clone());
        let client = server.connect();
        let file = client.open_file("/big").unwrap();
        assert_eq!(file.size, content.len() as u64);
        let mut buffer = vec![0; content.len() + 10];
        assert_eq!(file.read_at(0, &mut buffer).unwrap(), content.len());
        assert!(buffer[..content.len()] == content);
        assert_eq!(file.read_at(file.size, &mut buffer).unwrap(), 0);
        // A server may answer with less than asked.
        server.shared.max_read.store(10_000, Ordering::SeqCst);
        let mut part = vec![0; 200_000];
        assert_eq!(file.read_at(5, &mut part).unwrap(), part.len());
        assert!(part == content[5..200_005]);
        // A file that shrank gives what is left, a file that is gone an error.
        server.add("/big", &content[..40_000]);
        assert_eq!(file.read_at(0, &mut part).unwrap(), 40_000);
        assert_eq!(file.read_at(50_000, &mut part).unwrap(), 0);
        server.shared.files.lock().unwrap().clear();
        assert!(file.read_at(0, &mut part).is_err());
    }

    #[test]
    fn reads_fill_a_slow_link() {
        let server = quiet_server();
        let content = pattern(2 * READ_WINDOW);
        server.add("/big", content.clone());
        // Every byte arrives 50 ms late in both directions; one request at a time would take 12.8 s.
        let mut target = server.target(password(PASS));
        target.port = slow_proxy(server.port, Duration::from_millis(50));
        let client = SshClient::open(&target, Some(&server.fingerprint), &GO).unwrap();
        let file = client.open_file("/big").unwrap();
        let mut buffer = vec![0; content.len()];
        let start = Instant::now();
        assert_eq!(file.read_at(0, &mut buffer).unwrap(), content.len());
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        assert!(buffer == content);
    }

    fn slow_proxy(to: u16, delay: Duration) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = RUNTIME
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        RUNTIME.spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect(("127.0.0.1", to)).await.unwrap();
            let (client_read, client_write) = client.into_split();
            let (server_read, server_write) = server.into_split();
            for (mut from, mut to) in [(client_read, server_write), (server_read, client_write)] {
                let (queue, mut late) = tokio::sync::mpsc::unbounded_channel();
                tokio::spawn(async move {
                    let mut buffer = vec![0; 65536];
                    while let Ok(n @ 1..) = from.read(&mut buffer).await {
                        let due = tokio::time::Instant::now() + delay;
                        let _ = queue.send((due, buffer[..n].to_vec()));
                    }
                });
                tokio::spawn(async move {
                    while let Some((due, data)) = late.recv().await {
                        tokio::time::sleep_until(due).await;
                        if to.write_all(&data).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    #[test]
    fn reader_caches_one_block() {
        let server = quiet_server();
        let content = pattern(300_000);
        server.add("/song", content.clone());
        let client = server.connect();
        let mut reader = RemoteReader::new(client.open_file("/song").unwrap());
        let mut small = [0; 100];
        reader.read_exact(&mut small).unwrap();
        reader.seek(SeekFrom::Current(1000)).unwrap();
        reader.read_exact(&mut small).unwrap();
        assert_eq!(small, content[1100..1200]);
        assert_eq!(reader.bytes_transferred(), BLOCK_SIZE as u64);
        reader.seek(SeekFrom::End(-128)).unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, content[content.len() - 128..]);
        assert_eq!(reader.bytes_transferred(), BLOCK_SIZE as u64 + 128);
        reader.rewind().unwrap();
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        assert!(all == content);
        assert!(reader.seek(SeekFrom::Current(-400_000)).is_err());
        reader.seek(SeekFrom::End(5)).unwrap();
        assert_eq!(reader.read(&mut small).unwrap(), 0);
    }

    #[test]
    fn commands() {
        let server = TestServer::start(|command, stdin| match command {
            "echo" => Some((stdin.to_vec(), 7)),
            _ => None,
        });
        let client = server.connect();
        let input = pattern(3_000_000);
        let mut output = Vec::new();
        let mut collect = |chunk: &[u8]| output.extend_from_slice(chunk);
        assert_eq!(client.exec("echo", &input, &mut collect, &GO), Ok(7));
        assert!(output == input);

        let cancel = AtomicBool::new(false);
        let cancelled = std::thread::scope(|scope| {
            let run = scope.spawn(|| client.exec("hang", b"", &mut |_| {}, &cancel));
            cancel.store(true, Ordering::Relaxed);
            run.join().unwrap()
        });
        assert_eq!(cancelled, Err(SshError::cancelled()));
        assert_eq!(client.exec("echo", b"", &mut |_| {}, &GO), Ok(7)); // the session survived

        let lost = client.exec("die", b"", &mut |_| {}, &GO).unwrap_err();
        assert_eq!(lost.status, Status::ProtocolError);
    }

    #[test]
    fn abort_ends_running_and_later_calls() {
        let server = quiet_server();
        server.add("/a", "a");
        let client = server.connect();
        let file = client.open_file("/a").unwrap();
        std::thread::scope(|scope| {
            let run = scope.spawn(|| client.exec("hang", b"", &mut |_| {}, &GO));
            client.clone().abort();
            assert_eq!(run.join().unwrap(), Err(SshError::cancelled()));
        });
        assert!(file.read_at(0, &mut [0]).is_err() && client.stat("/a").is_err());
    }

    #[test]
    fn dropping_the_last_user_closes_the_session() {
        let server = quiet_server();
        server.add("/a", "a");
        let client = server.connect();
        let file = client.open_file("/a").unwrap();
        drop(client);
        assert_eq!(file.read_at(0, &mut [0]).unwrap(), 1);
        drop(file);
        RUNTIME.block_on(async {
            timeout(Duration::from_secs(5), async {
                while server.shared.sessions.load(Ordering::SeqCst) > 0 {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the server saw the session end");
        });
    }
}
