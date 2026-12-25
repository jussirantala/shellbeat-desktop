//! SSH and SFTP client with a blocking API over a private async runtime.
//! Secrets are only handed to the SSH library, never logged and never put into error texts.

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use data_encoding::{BASE64, HEXUPPER_PERMISSIVE};
use pkcs8::der::{Decode, Encode, Reader, SliceReader, asn1::OctetStringRef};
use russh::client::{self, AuthResult, Handle};
use russh::client::{GexParams, KeyboardInteractiveAuthResponse as Challenge};
use russh::keys::agent::{AgentIdentity, client::AgentClient};
use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg};
use russh::keys::{PublicKey, PublicKeyOrCertificate};
use russh::{AgentAuthError, ChannelMsg, MethodKind, Preferred, kex, mac};
use russh_sftp::client::{RawSftpSession, error::Error as SftpError};
use russh_sftp::protocol::{FileAttributes, OpenFlags, SftpHandle, SftpString, StatusCode};
use ssh_key as _;
use tokio::net::TcpStream;
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

#[derive(Clone, Copy)]
struct Limits {
    /// How long the server may take for one answer, or be silent while it sends a file.
    session: Duration,
    /// How long a command may neither read nor write.
    exec_idle: Duration,
}

const LIMITS: Limits = Limits {
    session: Duration::from_secs(30),
    exec_idle: Duration::from_secs(120),
};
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
    /// An empty passphrase means none. A public key file and a hardware key log in through the SSH agent.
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
    /// Also when an open connection was lost.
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

    fn sftp(what: &str, cause: SftpError) -> Self {
        let status = match &cause {
            SftpError::Status(answer) => answer.status_code,
            _ => StatusCode::ConnectionLost,
        };
        let mut error = Self::protocol(what, cause);
        if matches!(
            status,
            StatusCode::NoConnection | StatusCode::ConnectionLost
        ) {
            error.status = Status::ConnectFailed;
        }
        error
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
    /// Bytes that are not UTF-8 are escaped, see [`shown_path`].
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
pub struct SshClient {
    connection: Arc<Connection>,
    stop: watch::Receiver<bool>,
}

struct Connection {
    handle: Handle<HostKeyCheck>,
    sftp: OnceCell<Arc<RawSftpSession>>,
    aborted: watch::Sender<bool>,
    fingerprint: String,
    limits: Limits,
}

/// Aborts a session from elsewhere without keeping it open.
pub struct AbortHandle(watch::Sender<bool>);

impl AbortHandle {
    pub fn abort(&self) {
        self.0.send_replace(true);
    }
}

impl Connection {
    /// Runs a future on the calling thread until it is done, the connection is aborted or `stop` becomes true.
    fn run<T>(
        &self,
        stop: &watch::Receiver<bool>,
        work: impl Future<Output = Result<T, SshError>>,
    ) -> Result<T, SshError> {
        RUNTIME.block_on(async {
            tokio::select! {
                biased;
                _ = wait_until_set(self.aborted.subscribe()) => Err(SshError::cancelled()),
                _ = wait_until_set(stop.clone()) => Err(SshError::cancelled()),
                result = work => result,
            }
        })
    }

    /// Waits for one answer. A server that does not give it in time is taken for dead, so that the calls after this
    /// one do not wait as well.
    async fn answer<T>(&self, what: &str, answer: impl Future<Output = T>) -> Result<T, SshError> {
        timeout(self.limits.session, answer).await.map_err(|_| {
            self.aborted.send_replace(true);
            SshError::new(Status::ConnectFailed, format!("{what}: timeout"))
        })
    }

    fn close_file(&self, sftp: &Arc<RawSftpSession>, handle: SftpHandle) {
        let (sftp, limit) = (sftp.clone(), self.limits.session);
        RUNTIME.spawn(async move { timeout(limit, sftp.close(handle)).await });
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
                    // `answer` does it: here a request would also wait for the ones before it.
                    sftp.set_timeout(u64::MAX);
                    sftp.init().await.map_err(|e| SshError::protocol(WHAT, e))?;
                    Ok(Arc::new(sftp))
                };
                self.answer(WHAT, start).await?
            })
            .await
    }
}

async fn wait_until_set(mut flag: watch::Receiver<bool>) {
    if flag.wait_for(|set| *set).await.is_err() {
        std::future::pending().await // nobody is left to set it
    }
}

async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        sleep(Duration::from_millis(50)).await;
    }
}

async fn connect_socket(target: &SshTarget) -> Result<TcpStream, SshError> {
    let lookup = tokio::net::lookup_host((target.host.as_str(), target.port));
    let Ok(Ok(addresses)) = timeout(target.connect_timeout, lookup).await else {
        return Err(SshError::new(
            Status::ConnectFailed,
            "Cannot resolve host name",
        ));
    };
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

fn read_key_file(path: &Path) -> Option<String> {
    let mut text = String::new();
    let file = File::open(path).ok()?;
    file.take(MAX_KEY_FILE_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// The key of a file that does not hold the secret itself: a public key, or the handle of a hardware key.
fn agent_key(path: &Path) -> Option<PublicKey> {
    let text = read_key_file(path)?;
    if let Ok(key) = PublicKey::from_openssh(text.trim()) {
        return Some(key);
    }
    let key = PrivateKey::from_openssh(&text).ok()?;
    let hardware = matches!(
        key.algorithm(),
        Algorithm::SkEd25519 | Algorithm::SkEcdsaSha2NistP256
    );
    hardware.then(|| key.public_key().clone())
}

/// Where the SSH agent of the system listens.
fn agent_address() -> Option<OsString> {
    #[cfg(unix)]
    let address = std::env::var_os("SSH_AUTH_SOCK");
    #[cfg(windows)]
    let address = Some(r"\\.\pipe\openssh-ssh-agent".into());
    address
}

#[cfg(unix)]
async fn connect_agent(address: &OsStr) -> Option<AgentClient<tokio::net::UnixStream>> {
    AgentClient::connect_uds(address).await.ok()
}

#[cfg(windows)]
async fn connect_agent(
    address: &OsStr,
) -> Option<AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>> {
    AgentClient::connect_named_pipe(address).await.ok()
}

/// Reads an OpenSSH, PEM or PuTTY private key.
fn load_key(path: &Path, passphrase: &str) -> Option<PrivateKey> {
    let text = read_key_file(path)?;
    let decode = |passphrase| {
        let key = russh::keys::decode_secret_key(&text, passphrase).ok();
        key.or_else(|| decode_other_pem(&text, passphrase))
    };
    // A passphrase given for an unencrypted key is ignored.
    Some(passphrase)
        .filter(|p| !p.is_empty())
        .and_then(|p| decode(Some(p)))
        .or_else(|| decode(None))
}

/// The PEM keys that russh does not read: encrypted traditional ones, and PKCS#8 with the curve written out.
fn decode_other_pem(text: &str, passphrase: Option<&str>) -> Option<PrivateKey> {
    let mut lines = text.lines().map(str::trim);
    let begin = lines.find(|line| line.starts_with("-----BEGIN "))?;
    let label = begin.strip_prefix("-----BEGIN ")?.strip_suffix("-----")?;
    let mut encryption = None;
    let mut body = String::new();
    for line in lines.take_while(|line| !line.starts_with("-----END ")) {
        match line.split_once(':') {
            Some(("DEK-Info", value)) => encryption = value.trim().split_once(','),
            Some(_) => {}
            None => body.push_str(line),
        }
    }
    let data = BASE64.decode(body.as_bytes()).ok()?;
    let plain = |label, data: &[u8]| {
        let body = BASE64.encode(data);
        let text = format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n");
        russh::keys::decode_secret_key(&text, None).ok()
    };
    if let Some((cipher, iv)) = encryption {
        let iv = HEXUPPER_PERMISSIVE.decode(iv.as_bytes()).ok()?;
        return plain(label, &decrypt_pem(cipher, &iv, passphrase?, data)?);
    }
    let decrypted;
    let document = match passphrase {
        Some(passphrase) => {
            let encrypted = pkcs8::EncryptedPrivateKeyInfoRef::from_der(&data).ok()?;
            decrypted = encrypted.decrypt(passphrase).ok()?;
            decrypted.as_bytes()
        }
        None => &data,
    };
    plain("EC PRIVATE KEY", &sec1_with_curve(document)?) // check:allow-secret
}

/// OpenSSL's traditional PEM encryption.
fn decrypt_pem(cipher: &str, iv: &[u8], passphrase: &str, mut data: Vec<u8>) -> Option<Vec<u8>> {
    fn decrypt<C: BlockModeDecrypt + KeyIvInit>(
        iv: &[u8],
        passphrase: &str,
        data: &mut [u8],
    ) -> Option<usize> {
        let mut key: Vec<u8> = Vec::new();
        while key.len() < C::key_size() {
            let last = key.len().saturating_sub(16);
            let salted = [&key[last..], passphrase.as_bytes(), iv.get(..8)?].concat();
            key.extend(md5::compute(salted).0);
        }
        let cipher = C::new_from_slices(&key[..C::key_size()], iv).ok()?;
        Some(cipher.decrypt_padded::<Pkcs7>(data).ok()?.len())
    }
    let decrypt = match cipher {
        "AES-128-CBC" => decrypt::<cbc::Decryptor<aes::Aes128>>,
        "AES-192-CBC" => decrypt::<cbc::Decryptor<aes::Aes192>>,
        "AES-256-CBC" => decrypt::<cbc::Decryptor<aes::Aes256>>,
        "DES-EDE3-CBC" => decrypt::<cbc::Decryptor<des::TdesEde3>>,
        _ => return None,
    };
    let length = decrypt(iv, passphrase, &mut data)?;
    data.truncate(length);
    Some(data)
}

/// Moves the curve of a PKCS#8 EC key into the key itself: russh knows written out curves only there.
fn sec1_with_curve(pkcs8: &[u8]) -> Option<Vec<u8>> {
    fn element(tag: u8, content: &[u8]) -> Vec<u8> {
        let length = content.len();
        let header = match length {
            0..=0x7f => vec![tag, length as u8],
            0x80..=0xff => vec![tag, 0x81, length as u8],
            _ => vec![tag, 0x82, (length >> 8) as u8, length as u8],
        };
        [header, content.to_vec()].concat()
    }
    let info = pkcs8::PrivateKeyInfoRef::from_der(pkcs8).ok()?;
    let curve = info.algorithm.parameters?.to_der().ok()?;
    let key = SliceReader::new(info.private_key.as_bytes())
        .ok()?
        .sequence(|key| {
            key.decode::<u8>()?;
            let number = <&OctetStringRef>::decode(key)?.as_bytes().to_vec();
            key.drain(key.remaining_len())?;
            pkcs8::der::Result::Ok(number)
        })
        .ok()?;
    let parts = [element(2, &[1]), element(4, &key), element(0xa0, &curve)];
    Some(element(0x30, &parts.concat()))
}

/// russh's own choice, then what only old servers need. The order decides: SHA-1 is used when nothing else is common.
fn algorithms() -> Preferred {
    let mut preferred = Preferred::DEFAULT;
    preferred.kex.to_mut().extend([
        kex::ECDH_SHA2_NISTP256,
        kex::ECDH_SHA2_NISTP384,
        kex::ECDH_SHA2_NISTP521,
        kex::DH_G16_SHA512,
        kex::DH_G18_SHA512,
        kex::DH_GEX_SHA1,
        kex::DH_G14_SHA1,
        kex::DH_G1_SHA1,
    ]);
    let macs = [mac::HMAC_SHA1_ETM, mac::HMAC_SHA1];
    preferred.mac.to_mut().extend(macs);
    preferred
}

async fn authenticate(
    handle: &mut Handle<HostKeyCheck>,
    target: &SshTarget,
) -> Result<bool, russh::Error> {
    let user = &target.user;
    match &target.auth {
        Auth::Password(password) => {
            // Asked first, because a password sent to a server that does not take it counts as a failed login there.
            let offered = match handle.authenticate_none(user).await? {
                AuthResult::Success => return Ok(true),
                AuthResult::Failure {
                    remaining_methods, ..
                } => remaining_methods,
            };
            if offered.contains(&MethodKind::KeyboardInteractive)
                && !offered.contains(&MethodKind::Password)
            {
                return answer_prompt(handle, user, password).await;
            }
            let result = handle.authenticate_password(user, password).await?;
            Ok(result.success())
        }
        Auth::Key { path, passphrase } => {
            let Some(key) = load_key(path, passphrase).map(Arc::new) else {
                return Ok(false);
            };
            for hash in signature_hashes(handle, key.algorithm()).await? {
                let key = PrivateKeyWithHashAlg::new(key.clone(), hash);
                if handle.authenticate_publickey(user, key).await?.success() {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

/// The hashes to try with a key, in this order.
async fn signature_hashes(
    handle: &Handle<HostKeyCheck>,
    algorithm: Algorithm,
) -> Result<Vec<Option<HashAlg>>, russh::Error> {
    if !algorithm.is_rsa() {
        return Ok(vec![None]);
    }
    // SHA-1 only when the server names nothing better, or takes nothing better.
    Ok(match handle.best_supported_rsa_hash().await? {
        Some(best) => vec![best],
        None => vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256), None],
    })
}

/// Logs in with a key that the SSH agent holds. The error is the text to show.
async fn authenticate_with_agent(
    handle: &mut Handle<HostKeyCheck>,
    user: &str,
    key: &PublicKey,
    address: Option<&OsStr>,
) -> Result<bool, &'static str> {
    let agent = match address {
        Some(address) => connect_agent(address).await,
        None => None,
    };
    let mut agent = agent.ok_or("This key needs an SSH agent, but none is running")?;
    let is_key = |identity: &AgentIdentity| match identity {
        AgentIdentity::PublicKey { key: held, .. } => held.key_data() == key.key_data(),
        AgentIdentity::Certificate { .. } => false,
    };
    // An unreadable list may only mean that the agent also holds a key of an unknown kind. Signing then decides.
    if let Ok(held) = agent.request_identities().await
        && !held.iter().any(is_key)
    {
        return Err("The SSH agent does not hold this key");
    }
    let hashes = signature_hashes(handle, key.algorithm()).await;
    for hash in hashes.unwrap_or_default() {
        let login = handle.authenticate_publickey_with(user, key.clone(), hash, &mut agent);
        match login.await {
            Ok(result) if result.success() => return Ok(true),
            Ok(_) => {}
            Err(AgentAuthError::Key(_)) => return Err("The SSH agent refused to use this key"),
            Err(AgentAuthError::Send(_)) => return Ok(false),
        }
    }
    Ok(false)
}

/// Keyboard-interactive login. The password answers one hidden prompt; any other question ends the login.
async fn answer_prompt(
    handle: &mut Handle<HostKeyCheck>,
    user: &str,
    password: &str,
) -> Result<bool, russh::Error> {
    let mut password = Some(password.to_owned());
    let mut reply = handle
        .authenticate_keyboard_interactive_start(user, None)
        .await?;
    loop {
        let prompts = match reply {
            Challenge::Success => return Ok(true),
            Challenge::Failure { .. } => return Ok(false),
            Challenge::InfoRequest { prompts, .. } => prompts,
        };
        let answers = match &prompts[..] {
            [] => Vec::new(),
            [prompt] if !prompt.echo && password.is_some() => password.take().into_iter().collect(),
            _ => return Ok(false),
        };
        reply = handle
            .authenticate_keyboard_interactive_respond(answers)
            .await?;
    }
}

impl SshClient {
    /// Connects, checks the host key, then authenticates. Credentials are sent only after the host key matched
    /// `pinned`; without a pin nothing is sent and the error is `HostKeyUnknown` with the fingerprint filled in.
    pub fn open(
        target: &SshTarget,
        pinned: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<Self, SshError> {
        Self::open_with(target, pinned, cancel, LIMITS, agent_address())
    }

    fn open_with(
        target: &SshTarget,
        pinned: Option<&str>,
        cancel: &AtomicBool,
        limits: Limits,
        agent: Option<OsString>,
    ) -> Result<Self, SshError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(SshError::cancelled());
        }
        RUNTIME.block_on(async {
            tokio::select! {
                biased;
                _ = wait_for_cancel(cancel) => Err(SshError::cancelled()),
                result = Self::open_async(target, pinned, limits, agent) => result,
            }
        })
    }

    async fn open_async(
        target: &SshTarget,
        pinned: Option<&str>,
        limits: Limits,
        agent: Option<OsString>,
    ) -> Result<Self, SshError> {
        let socket = connect_socket(target).await?;
        let pinned = pinned.filter(|p| !p.is_empty()).map(str::to_owned);
        let presented = Arc::new(Mutex::new(None));
        let check = HostKeyCheck {
            pinned: pinned.clone(),
            presented: presented.clone(),
        };
        let mut config = client::Config::default();
        config.window_size = 2 * READ_WINDOW as u32;
        config.preferred = algorithms();
        if let Ok(groups) = GexParams::new(2048, 8192, 8192) {
            config.gex = groups;
        }
        let handshake = timeout(
            limits.session,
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
        let agent_key = match &target.auth {
            Auth::Key { path, .. } => agent_key(path),
            Auth::Password(_) => None,
        };
        let login = async {
            match &agent_key {
                Some(key) => {
                    authenticate_with_agent(&mut handle, &target.user, key, agent.as_deref()).await
                }
                None => Ok(authenticate(&mut handle, target).await.unwrap_or(false)),
            }
        };
        match timeout(limits.session, login).await {
            Ok(Ok(true)) => {}
            Ok(refused) => {
                let message = match (refused, &target.auth) {
                    (Err(message), _) => message,
                    (_, Auth::Password(_)) => "Password authentication failed",
                    (_, Auth::Key { .. }) => {
                        "Key authentication failed (wrong key, passphrase or user)"
                    }
                };
                return Err(fail(Status::AuthFailed, message.into()));
            }
            Err(_) => {
                let message = if agent_key.is_some() {
                    "The server or the SSH agent stopped answering"
                } else {
                    "The server stopped answering"
                };
                return Err(fail(Status::ConnectFailed, message.into()));
            }
        }
        let aborted = watch::Sender::new(false);
        Ok(Self {
            stop: aborted.subscribe(),
            connection: Arc::new(Connection {
                handle,
                sftp: OnceCell::new(),
                aborted,
                fingerprint: fingerprint.unwrap_or_default(),
                limits,
            }),
        })
    }

    /// Runs `work` with a client for the same session whose calls, also those of its files, fail at once when
    /// `cancel` becomes true. The session itself stays usable.
    pub fn with_cancel<T>(&self, cancel: &AtomicBool, work: impl FnOnce(&Self) -> T) -> T {
        let stop = watch::Sender::new(false);
        let client = Self {
            connection: self.connection.clone(),
            stop: stop.subscribe(),
        };
        let (running, finished) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let tick = Duration::from_millis(50);
                while finished.recv_timeout(tick) == Err(RecvTimeoutError::Timeout) {
                    if cancel.load(Ordering::Relaxed) {
                        stop.send_replace(true);
                        break;
                    }
                }
            });
            let running = running; // dropped at the end, also when `work` panics
            let result = work(&client);
            drop(running);
            result
        })
    }

    fn run<T>(&self, work: impl Future<Output = Result<T, SshError>>) -> Result<T, SshError> {
        self.connection.run(&self.stop, work)
    }

    /// The host key the server presented.
    pub fn fingerprint(&self) -> &str {
        &self.connection.fingerprint
    }

    /// Makes every running and later call on this session, its clones and its files fail at once.
    pub fn abort(&self) {
        self.abort_handle().abort();
    }

    /// False once the session was aborted, timed out or was closed by the server.
    pub fn is_open(&self) -> bool {
        !*self.connection.aborted.borrow() && !self.connection.handle.is_closed()
    }

    pub fn abort_handle(&self) -> AbortHandle {
        AbortHandle(self.connection.aborted.clone())
    }

    /// Starts the SFTP subsystem. The other SFTP calls do this when needed.
    pub fn open_sftp(&self) -> Result<(), SshError> {
        self.run(async { self.connection.sftp().await.map(|_| ()) })
    }

    /// The folders and regular files of a folder; symlinks and specials are not followed.
    pub fn list_dir(&self, path: &str) -> Result<Vec<SftpEntry>, SshError> {
        self.run(async {
            let connection = &self.connection;
            let sftp = connection.sftp().await?;
            let handle = connection
                .answer("Cannot open folder", sftp.opendir(sftp_path(path)))
                .await?
                .map_err(|e| SshError::sftp("Cannot open folder", e))?
                .handle;
            let mut entries = Vec::new();
            let result = loop {
                let answer = sftp.readdir(handle.clone());
                let names = match connection.answer("Cannot read folder", answer).await? {
                    Ok(names) if !names.files.is_empty() => names.files,
                    Ok(_) => break Ok(entries),
                    Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                        break Ok(entries);
                    }
                    Err(e) => break Err(SshError::sftp("Cannot read folder", e)),
                };
                entries.extend(names.into_iter().filter_map(|file| {
                    let name = encode_name(file.filename.as_bytes());
                    let wanted = file.attrs.is_dir() || file.attrs.is_regular();
                    (wanted && name != "." && name != "..").then(|| entry(name, &file.attrs))
                }));
                if entries.len() > MAX_FOLDER_ENTRIES {
                    break Err(SshError::protocol("Cannot read folder", "too many entries"));
                }
            };
            connection.close_file(sftp, handle);
            result
        })
    }

    /// Follows symlinks. `name` is the given path.
    pub fn stat(&self, path: &str) -> Result<SftpEntry, SshError> {
        self.run(async {
            let sftp = self.connection.sftp().await?;
            let attrs = self
                .connection
                .answer("Cannot stat", sftp.stat(sftp_path(path)))
                .await?
                .map_err(|e| SshError::sftp("Cannot stat", e))?
                .attrs;
            Ok(entry(path.to_owned(), &attrs))
        })
    }

    pub fn open_file(&self, path: &str) -> Result<RemoteFile, SshError> {
        self.run(async {
            let connection = &self.connection;
            let sftp = connection.sftp().await?;
            let size = connection
                .answer("Cannot stat file", sftp.stat(sftp_path(path)))
                .await?
                .map_err(|e| SshError::sftp("Cannot stat file", e))?
                .attrs
                .size
                .ok_or_else(|| SshError::protocol("Cannot stat file", "no size"))?;
            let open = sftp.open(sftp_path(path), OpenFlags::READ, FileAttributes::default());
            let handle = connection
                .answer("Cannot open file", open)
                .await?
                .map_err(|e| SshError::sftp("Cannot open file", e))?
                .handle;
            Ok(RemoteFile {
                size,
                connection: connection.clone(),
                stop: self.stop.clone(),
                sftp: sftp.clone(),
                handle,
            })
        })
    }

    /// Runs a command: `stdin` is sent and closed, stdout chunks go to `on_output`, stderr is discarded.
    /// Returns the exit status, -1 when the server sent none. Escaped file names in the command are sent as they are on
    /// the server.
    pub fn exec(
        &self,
        command: &str,
        stdin: &[u8],
        on_output: &mut dyn FnMut(&[u8]),
        cancel: &AtomicBool,
    ) -> Result<i32, SshError> {
        self.run(async {
            let connection = &self.connection;
            let start = async {
                let channel = connection.handle.channel_open_session().await?;
                channel.exec(true, path_bytes(command)).await?;
                Ok::<_, russh::Error>(channel)
            };
            let channel = tokio::select! {
                biased;
                _ = wait_for_cancel(cancel) => return Err(SshError::cancelled()),
                started = connection.answer("Cannot open channel", start) => {
                    started?.map_err(|e| SshError::protocol("Cannot open channel", e))?
                }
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
                            if last_progress.get().elapsed() >= connection.limits.exec_idle {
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
                let limit = connection.limits.session;
                RUNTIME.spawn(async move { timeout(limit, input.close()).await });
            }
            result
        })
    }
}

fn sftp_path(path: &str) -> SftpString {
    path_bytes(if path.is_empty() { "." } else { path }).into()
}

/// Stands before the two hexadecimal digits of a byte that is not UTF-8, like in the paths of local files. A name that
/// really contains this noncharacter has it escaped as well.
const ESCAPE: char = '\u{ffff}';

fn encode_name(name: &[u8]) -> String {
    let mut text = String::new();
    for chunk in name.utf8_chunks() {
        text += &chunk
            .valid()
            .replace(ESCAPE, "\u{ffff}EF\u{ffff}BF\u{ffff}BF");
        for byte in chunk.invalid() {
            text += &format!("{ESCAPE}{byte:02X}");
        }
    }
    text
}

/// The bytes that a path stands for on the server. Only bytes above ASCII are ever escaped: anything else stays as it
/// is, so that no quote can appear in a command that was quoted before.
pub(crate) fn path_bytes(text: &str) -> Vec<u8> {
    let mut parts = text.split(ESCAPE);
    let mut bytes = parts.next().unwrap_or_default().as_bytes().to_vec();
    for part in parts {
        let escaped = part.split_at_checked(2).and_then(|(code, rest)| {
            let byte = u8::from_str_radix(code, 16).ok()?;
            (byte >= 0x80).then_some((byte, rest))
        });
        match escaped {
            Some((byte, rest)) => {
                bytes.push(byte);
                bytes.extend(rest.bytes());
            }
            None => bytes.extend(format!("{ESCAPE}{part}").bytes()),
        }
    }
    bytes
}

/// A remote path as text for people. Bytes that are not UTF-8 are escaped in the paths themselves and become
/// replacement characters here.
pub fn shown_path(path: &str) -> String {
    String::from_utf8_lossy(&path_bytes(path)).into_owned()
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
    stop: watch::Receiver<bool>,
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
                let read = self
                    .connection
                    .answer("Cannot read file", reads.join_next());
                let Some(read) = read.await? else {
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
        self.connection
            .run(&self.stop, work)
            .map_err(io::Error::other)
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
        let handle = std::mem::take(&mut self.handle);
        self.connection.close_file(&self.sftp, handle);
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
    failed: bool,
}

impl RemoteReader {
    pub fn new(file: RemoteFile) -> Self {
        Self {
            file,
            position: 0,
            block_start: 0,
            block: Vec::new(),
            transferred: 0,
            failed: false,
        }
    }

    pub fn bytes_transferred(&self) -> u64 {
        self.transferred
    }

    /// A read failed, so what a tag parser made of the file is not the truth about it.
    pub fn failed(&self) -> bool {
        self.failed
    }

    fn fetch(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let got = match self.file.read_at(self.position, buffer) {
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()), // the file shrank
            result => result,
        };
        self.failed |= got.is_err();
        self.transferred += *got.as_ref().unwrap_or(&0) as u64;
        got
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
    use russh::keys::key::safe_rng;
    use russh::server::{self, Auth as Reply, ChannelOpenHandle, Msg, Session, VerifiedPublicKey};
    use russh::{Channel, ChannelId};
    use russh_sftp::protocol::{Attrs, Data, File, Handle as SftpReply, Name};
    use russh_sftp::protocol::{SftpString, Status as SftpStatus, Version};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::AtomicUsize;

    pub const USER: &str = "listener";
    pub const PASS: &str = "correct horse";
    pub const REGULAR: u32 = 0o100644;
    pub const SYMLINK: u32 = 0o120777;
    pub const MTIME: u32 = 1000;

    /// Output and exit status of a command, or `None` to drop the connection.
    pub type Exec = dyn Fn(&str, &[u8]) -> Option<(Vec<u8>, u32)> + Send + Sync;

    /// The text and whether the answer is shown.
    pub type Prompt = (std::borrow::Cow<'static, str>, bool);

    pub struct Shared {
        /// Path to mode and content. The folder "/locked" cannot be listed, "/dying" ends the connection.
        pub files: Mutex<BTreeMap<String, (u32, Vec<u8>)>>,
        pub client_key: Mutex<Option<PublicKey>>,
        /// Every credential that arrived.
        pub logins: Mutex<Vec<String>>,
        /// The prompts of each keyboard-interactive round.
        pub questions: Mutex<Vec<Vec<Prompt>>>,
        pub sessions: AtomicUsize,
        /// Longest answer to a read request.
        pub max_read: AtomicUsize,
        /// Every read fails.
        pub unreadable: AtomicBool,
        /// SFTP requests and logins get no answer; the connection stays open.
        pub stalled: AtomicBool,
        /// Requests that wait because of `stalled`.
        pub waiting: AtomicUsize,
        exec: Box<Exec>,
    }

    pub struct TestServer {
        pub port: u16,
        pub fingerprint: String,
        pub shared: Arc<Shared>,
    }

    impl Shared {
        async fn answer(&self) {
            if self.stalled.load(Ordering::SeqCst) {
                self.waiting.fetch_add(1, Ordering::SeqCst);
                while self.stalled.load(Ordering::SeqCst) {
                    sleep(Duration::from_millis(5)).await;
                }
            }
        }
    }

    impl TestServer {
        pub fn start(
            exec: impl Fn(&str, &[u8]) -> Option<(Vec<u8>, u32)> + Send + Sync + 'static,
        ) -> Self {
            Self::with_config(|_| {}, exec)
        }

        pub fn with_config(
            configure: impl FnOnce(&mut server::Config),
            exec: impl Fn(&str, &[u8]) -> Option<(Vec<u8>, u32)> + Send + Sync + 'static,
        ) -> Self {
            let key = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
            let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
            let mut config = server::Config::default();
            config.keys = vec![key];
            config.auth_rejection_time = Duration::ZERO;
            configure(&mut config);
            let config = Arc::new(config);
            let shared = Arc::new(Shared {
                files: Mutex::default(),
                client_key: Mutex::default(),
                logins: Mutex::default(),
                questions: Mutex::default(),
                sessions: AtomicUsize::new(0),
                max_read: AtomicUsize::new(usize::MAX),
                unreadable: AtomicBool::new(false),
                stalled: AtomicBool::new(false),
                waiting: AtomicUsize::new(0),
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
                            round: 0,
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
        round: usize,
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
            self.shared.answer().await;
            Ok(if user == USER && pass == PASS {
                Reply::Accept
            } else {
                Reply::reject()
            })
        }

        /// Asks what `questions` holds: the prompt and whether the answer is shown, one round for each.
        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            user: &str,
            _: &str,
            response: Option<server::Response<'a>>,
        ) -> Result<Reply, Self::Error> {
            let questions = self.shared.questions.lock().unwrap().clone();
            if let Some(answers) = response {
                let answers: Vec<_> = answers.map(|a| a.to_vec()).collect();
                let asked = questions.get(self.round).cloned().unwrap_or_default();
                self.round += 1;
                self.log(format!("{} answers {user}", answers.len()));
                if answers.len() != asked.len() || answers.iter().any(|a| a != PASS.as_bytes()) {
                    return Ok(Reply::reject());
                }
            }
            Ok(match questions.get(self.round) {
                Some(prompts) => Reply::Partial {
                    name: "".into(),
                    instructions: "".into(),
                    prompts: prompts.clone().into(),
                },
                None => Reply::Accept,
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
                session: session.handle(),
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
            let command = encode_name(command);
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
        session: server::Handle,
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

        async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, StatusCode> {
            self.shared.answer().await;
            let attrs = self.attributes(&encode_name(&path))?;
            Ok(Attrs { id, attrs })
        }

        async fn open(
            &mut self,
            id: u32,
            path: SftpString,
            _: OpenFlags,
            _: FileAttributes,
        ) -> Result<SftpReply, StatusCode> {
            let path = encode_name(&path);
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
            self.shared.answer().await;
            if self.shared.unreadable.load(Ordering::SeqCst) {
                return Err(StatusCode::Failure);
            }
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

        async fn opendir(&mut self, id: u32, path: SftpString) -> Result<SftpReply, StatusCode> {
            self.shared.answer().await;
            let path = encode_name(&path);
            if path == "/dying" {
                let reason = russh::Disconnect::ByApplication;
                let _ = self
                    .session
                    .disconnect(reason, String::new(), String::new())
                    .await;
                std::future::pending::<()>().await;
            }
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
                listing.push(File::new(path_bytes(&name), attrs));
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

    const PHRASE: &str = "open sesame";

    /// The key logs in with its passphrase and not with another one.
    fn check_key(server: &TestServer, path: &Path, public: PublicKey, phrase: &str) {
        *server.shared.client_key.lock().unwrap() = Some(public);
        let open = |phrase: &str| {
            let target = server.target(Auth::Key {
                path: path.to_owned(),
                passphrase: phrase.into(),
            });
            SshClient::open(&target, Some(&server.fingerprint), &GO).map(|_| ())
        };
        assert_eq!(open(phrase), Ok(()), "{path:?}");
        if phrase.is_empty() {
            assert_eq!(open("needless"), Ok(()), "{path:?}");
        } else {
            for wrong in ["", "wrong"] {
                let error = open(wrong).unwrap_err();
                assert_eq!(error.status, Status::AuthFailed, "{path:?}");
            }
        }
    }

    /// `None` when this ssh-keygen cannot write such a key.
    fn try_key(path: &Path, phrase: &str, arguments: &[&str]) -> Option<PublicKey> {
        let made = std::process::Command::new("ssh-keygen")
            .args(["-q", "-N", phrase, "-f"])
            .arg(path)
            .args(arguments)
            .output()
            .expect("ssh-keygen is installed");
        let public = || russh::keys::load_public_key(path.with_extension("pub")).unwrap();
        made.status.success().then(public)
    }

    fn make_key(path: &Path, phrase: &str, arguments: &[&str]) -> PublicKey {
        try_key(path, phrase, arguments).unwrap_or_else(|| panic!("{arguments:?}"))
    }

    const KEY_TYPES: [(&str, &[&str]); 5] = [
        ("ed25519", &["-t", "ed25519"]),
        ("ecdsa256", &["-t", "ecdsa", "-b", "256"]),
        ("ecdsa384", &["-t", "ecdsa", "-b", "384"]),
        ("ecdsa521", &["-t", "ecdsa", "-b", "521"]),
        ("rsa", &["-t", "rsa", "-b", "2048"]),
    ];

    #[test]
    fn keys_of_every_format() {
        let folder = tempfile::tempdir().unwrap();
        let server = quiet_server();
        for (name, kind) in KEY_TYPES {
            for format in ["RFC4716", "PEM", "PKCS8"] {
                for phrase in ["", PHRASE] {
                    let path = folder
                        .path()
                        .join(format!("{name}{format}{}", phrase.len()));
                    let arguments = [kind, &["-m", format]].concat();
                    let Some(public) = try_key(&path, phrase, &arguments) else {
                        // Apple's writes Ed25519 only in the OpenSSH format.
                        assert!(name == "ed25519" && format != "RFC4716", "{arguments:?}");
                        continue;
                    };
                    check_key(&server, &path, public, phrase);
                }
            }
        }
        let logins = server.logins();
        assert!(logins.iter().any(|l| l.starts_with("rsa-sha2-512 ")));
        assert!(!logins.iter().any(|l| l.starts_with("ssh-rsa ")));
    }

    #[test]
    fn keys_with_every_cipher() {
        let folder = tempfile::tempdir().unwrap();
        let server = quiet_server();
        for cipher in [
            "3des-cbc",
            "aes128-cbc",
            "aes192-cbc",
            "aes256-cbc",
            "aes128-ctr",
            "aes192-ctr",
            "aes256-ctr",
            "aes128-gcm@openssh.com",
            "aes256-gcm@openssh.com",
            "chacha20-poly1305@openssh.com",
        ] {
            let path = folder.path().join(cipher.split('@').next().unwrap());
            let public = make_key(&path, PHRASE, &["-t", "ed25519", "-Z", cipher]);
            check_key(&server, &path, public, PHRASE);
        }
    }

    /// The traditional PEM ciphers that only OpenSSL writes; skipped when it is missing.
    #[test]
    fn openssl_keys() {
        let folder = tempfile::tempdir().unwrap();
        let server = quiet_server();
        for (name, kind) in [("rsa", KEY_TYPES[4].1), ("ec", KEY_TYPES[2].1)] {
            let plain = folder.path().join(name);
            let public = make_key(&plain, "", &[kind, &["-m", "PEM"]].concat());
            for (option, cipher) in [
                ("-aes128", "AES-128-CBC"),
                ("-aes192", "AES-192-CBC"),
                ("-aes256", "AES-256-CBC"),
                ("-des3", "DES-EDE3-CBC"),
            ] {
                let path = folder.path().join(format!("{name}{option}"));
                // OpenSSL 3 needs "-traditional" for RSA, others do not know it.
                let encrypted = [&["-traditional"][..], &[]].iter().any(|extra| {
                    std::process::Command::new("openssl")
                        .args([name, option])
                        .args(*extra)
                        .args(["-passout", &format!("pass:{PHRASE}"), "-in"])
                        .arg(&plain)
                        .arg("-out")
                        .arg(&path)
                        .output()
                        .is_ok_and(|run| run.status.success())
                });
                if !encrypted {
                    eprintln!("skipped: openssl cannot write {name} {cipher}");
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(text.contains(cipher), "{name} {cipher}");
                check_key(&server, &path, public.clone(), PHRASE);
            }
        }
    }

    /// Writes a key the way PuTTYgen does.
    fn putty_key(key: &PrivateKey, version: u8, phrase: &str) -> String {
        use cbc::cipher::{BlockModeEncrypt, block_padding::NoPadding};
        use hmac::{Hmac, KeyInit, Mac};
        use russh::keys::ssh_key::private::{EcdsaKeypair, KeypairData};
        use sha1::{Digest, Sha1};

        let string = |bytes: &[u8]| [&(bytes.len() as u32).to_be_bytes(), bytes].concat();
        let number = |bytes: &[u8]| {
            let start = bytes.iter().take_while(|&&b| b == 0).count();
            let sign = if bytes[start] & 0x80 != 0 {
                &[0][..]
            } else {
                &[]
            };
            string(&[sign, &bytes[start..]].concat())
        };
        let mut private = match key.key_data() {
            KeypairData::Ed25519(pair) => string(&pair.private.to_bytes()),
            KeypairData::Ecdsa(EcdsaKeypair::NistP256 { private, .. }) => {
                number(private.as_slice())
            }
            KeypairData::Rsa(pair) => {
                let private = pair.private();
                let parts = [private.d(), private.p(), private.q(), private.iqmp()];
                parts.map(|part| number(part.as_bytes())).concat()
            }
            _ => unreachable!(),
        };
        let public = key.public_key().to_bytes().unwrap();
        let algorithm = key.algorithm().to_string();
        let encryption = if phrase.is_empty() {
            "none"
        } else {
            "aes256-cbc"
        };
        let phrase = phrase.as_bytes();
        let sha1 = |parts: &[&[u8]]| Sha1::digest(parts.concat()).to_vec();
        let mut derivation = String::new();
        let mut secrets = vec![0; 80]; // cipher key, IV and MAC key
        if version == 2 {
            let cipher_key = [sha1(&[&[0; 4], phrase]), sha1(&[&[0, 0, 0, 1], phrase])].concat();
            secrets[..32].copy_from_slice(&cipher_key[..32]);
            secrets.truncate(48);
            secrets.extend(sha1(&[b"putty-private-key-file-mac-key", phrase]));
        } else if phrase.is_empty() {
            secrets.truncate(48);
        } else {
            let salt = [7; 16];
            let cost = argon2::Params::new(64, 2, 1, None).unwrap();
            argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, cost)
                .hash_password_into(phrase, &salt, &mut secrets)
                .unwrap();
            derivation = format!(
                "Key-Derivation: Argon2id\nArgon2-Memory: 64\nArgon2-Passes: 2\n\
                 Argon2-Parallelism: 1\nArgon2-Salt: {}\n",
                data_encoding::HEXLOWER.encode(&salt)
            );
        }
        if !phrase.is_empty() {
            let padding = sha1(&[&private]);
            let missing = private.len().next_multiple_of(16) - private.len();
            private.extend_from_slice(&padding[..missing]);
        }
        let signed = [
            algorithm.as_bytes(),
            encryption.as_bytes(),
            b"a comment",
            &public,
            &private,
        ];
        let signed = signed.map(string).concat();
        let mac = if version == 2 {
            let mac = Hmac::<Sha1>::new_from_slice(&secrets[48..]).unwrap();
            mac.chain_update(&signed).finalize().into_bytes().to_vec()
        } else {
            let mac = Hmac::<sha2::Sha256>::new_from_slice(&secrets[48..]).unwrap();
            mac.chain_update(&signed).finalize().into_bytes().to_vec()
        };
        if !phrase.is_empty() {
            let length = private.len();
            cbc::Encryptor::<aes::Aes256>::new_from_slices(&secrets[..32], &secrets[32..48])
                .unwrap()
                .encrypt_padded::<NoPadding>(&mut private, length)
                .unwrap();
        }
        let lines = |data: &[u8]| {
            let text = BASE64.encode(data);
            let lines: Vec<_> = text
                .as_bytes()
                .chunks(64)
                .map(String::from_utf8_lossy)
                .collect();
            format!("{}\n{}", lines.len(), lines.join("\n"))
        };
        format!(
            "PuTTY-User-Key-File-{version}: {algorithm}\nEncryption: {encryption}\n\
             Comment: a comment\nPublic-Lines: {}\n{derivation}Private-Lines: {}\nPrivate-MAC: {}\n",
            lines(&public),
            lines(&private),
            data_encoding::HEXLOWER.encode(&mac)
        )
    }

    #[test]
    fn putty_keys() {
        let folder = tempfile::tempdir().unwrap();
        let server = quiet_server();
        for (name, kind) in [KEY_TYPES[0], KEY_TYPES[1], KEY_TYPES[4]] {
            let source = folder.path().join(name);
            let public = make_key(&source, "", kind);
            let key = load_key(&source, "").unwrap();
            for version in [2, 3] {
                for phrase in ["", PHRASE] {
                    let path = folder
                        .path()
                        .join(format!("{name}{version}{}.ppk", phrase.len()));
                    // PuTTY writes the line ends of Windows there.
                    let text = putty_key(&key, version, phrase).replace('\n', "\r\n");
                    std::fs::write(&path, text).unwrap();
                    check_key(&server, &path, public.clone(), phrase);
                }
            }
        }
    }

    /// An SSH agent that starts empty, and its address.
    fn start_agent(folder: &Path) -> OsString {
        use futures_util::stream::unfold;
        use russh::keys::agent::server::serve;
        let _runtime = RUNTIME.enter();
        #[cfg(unix)]
        let (address, clients) = {
            let address = folder.join("agent");
            let listener = tokio::net::UnixListener::bind(&address).unwrap();
            let clients = unfold(listener, |listener| async {
                let client = listener.accept().await.map(|(client, _)| client);
                Some((client, listener))
            });
            (address.into_os_string(), clients)
        };
        #[cfg(windows)]
        let (address, clients) = {
            use tokio::net::windows::named_pipe::ServerOptions;
            let name = folder.file_name().unwrap().to_str().unwrap();
            let address = OsString::from(format!(r"\\.\pipe\shellbeat-test-{name}"));
            let first = ServerOptions::new().create(&address).unwrap();
            let clients = unfold((first, address.clone()), |(pipe, address)| async {
                let connected = pipe.connect().await;
                let next = ServerOptions::new().create(&address).unwrap();
                Some((connected.map(|()| pipe), (next, address)))
            });
            (address, clients)
        };
        RUNTIME.spawn(serve(Box::pin(clients), ()));
        address
    }

    #[test]
    fn keys_in_an_agent() {
        let folder = tempfile::tempdir().unwrap();
        let server = quiet_server();
        let agent = start_agent(folder.path());
        let login = |path: &Path, agent: &OsStr| {
            let target = server.target(Auth::Key {
                path: path.to_owned(),
                passphrase: String::new(),
            });
            let pin = Some(&*server.fingerprint);
            let agent = Some(agent.to_owned());
            let opened = SshClient::open_with(&target, pin, &GO, LIMITS, agent);
            opened.map(|_| ()).map_err(|e| (e.status, e.message))
        };
        let refused = |text: &str| Err((Status::AuthFailed, text.to_owned()));
        let missing = "The SSH agent does not hold this key";
        for (name, kind) in KEY_TYPES {
            let path = folder.path().join(name);
            let public = make_key(&path, "", kind);
            let key = load_key(&path, "").unwrap();
            // Settings keep a copy under another name, so the suffix must not matter.
            let copy = folder.path().join("copy");
            std::fs::rename(path.with_extension("pub"), &copy).unwrap();
            assert_eq!(login(&copy, &agent), refused(missing));
            RUNTIME.block_on(async {
                let mut agent = connect_agent(&agent).await.unwrap();
                agent.add_identity(&key, &[]).await.unwrap();
            });
            let failed = "Key authentication failed (wrong key, passphrase or user)";
            assert_eq!(login(&copy, &agent), refused(failed));
            *server.shared.client_key.lock().unwrap() = Some(public);
            assert_eq!(login(&copy, &agent), Ok(()), "{name}");
            let nowhere = folder.path().join("nowhere");
            let none = "This key needs an SSH agent, but none is running";
            assert_eq!(login(&copy, nowhere.as_os_str()), refused(none));
        }
        let logins = server.logins();
        assert!(logins.iter().any(|l| l.starts_with("rsa-sha2-512 ")));

        // The file of a hardware key: recognised with and without a passphrase.
        use russh::keys::ssh_key::{LineEnding, private, public};
        let public = public::Ed25519PublicKey([7; 32]);
        let handle = private::SkEd25519::new(public.into(), 1, [1, 2, 3]).unwrap();
        let key = PrivateKey::from(handle);
        let locked = key
            .encrypt(&mut russh::keys::key::safe_rng(), PHRASE)
            .unwrap();
        let path = folder.path().join("hardware");
        for file in [&key, &locked] {
            std::fs::write(&path, file.to_openssh(LineEnding::LF).unwrap()).unwrap();
            assert_eq!(agent_key(&path).as_ref(), Some(key.public_key()));
            assert_eq!(login(&path, &agent), refused(missing));
        }
    }

    #[test]
    fn keyboard_interactive_answers_one_hidden_prompt() {
        let ask = |shown: bool| ("Password: ".into(), shown);
        let hidden = || vec![ask(false)];
        for (questions, accepted, answers) in [
            (vec![hidden()], true, 1),
            (vec![hidden(), vec![]], true, 2),
            (vec![vec![ask(true)]], false, 0),
            (vec![vec![ask(false), ask(false)]], false, 0),
            (vec![hidden(), hidden()], false, 1),
        ] {
            let server = TestServer::with_config(
                |config| config.methods = [MethodKind::KeyboardInteractive][..].into(),
                |_, _| None,
            );
            *server.shared.questions.lock().unwrap() = questions;
            let target = server.target(password(PASS));
            let result = SshClient::open(&target, Some(&server.fingerprint), &GO);
            let status = result.err().map_or(Status::Ok, |error| error.status);
            let expected = if accepted {
                Status::Ok
            } else {
                Status::AuthFailed
            };
            assert_eq!(status, expected);
            let logins = server.logins();
            assert_eq!(logins.len(), answers, "{logins:?}");
            assert!(!logins.iter().any(|login| login.starts_with("password")));
        }
    }

    #[test]
    fn old_servers() {
        let old_kex = [
            kex::ECDH_SHA2_NISTP256,
            kex::ECDH_SHA2_NISTP384,
            kex::ECDH_SHA2_NISTP521,
            kex::DH_G16_SHA512,
            kex::DH_G18_SHA512,
            kex::DH_GEX_SHA1,
            kex::DH_G14_SHA1,
            kex::DH_G1_SHA1,
        ];
        for name in old_kex {
            let server = TestServer::with_config(
                |config| {
                    config.preferred.kex = vec![name].into();
                    config.preferred.mac = vec![mac::HMAC_SHA1].into();
                    config.preferred.cipher = vec![russh::cipher::AES_128_CTR].into();
                },
                |_, _| None,
            );
            server.add("/a", "abc");
            assert_eq!(server.connect().stat("/a").unwrap().size, 3, "{name:?}");
        }
        // Never preferred: every newer algorithm comes first.
        let ours = algorithms();
        let place = |name| ours.kex.iter().position(|k| *k == name).unwrap();
        assert!(place(kex::DH_G14_SHA256) < place(old_kex[0]));
        assert!(old_kex.is_sorted_by_key(|name| place(*name)));
        assert_eq!(
            ours.mac[ours.mac.len() - 2..],
            [mac::HMAC_SHA1_ETM, mac::HMAC_SHA1]
        );
    }

    #[test]
    fn sha1_signatures_are_the_last_resort() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("rsa");
        let public = make_key(&path, "", KEY_TYPES[4].1);
        let rsa = |hash| russh::keys::Algorithm::Rsa { hash };
        let old = |config: &mut russh::server::Config| {
            // An old server has no extension that names its signature algorithms.
            let kex = &mut config.preferred.kex;
            kex.to_mut()
                .retain(|k| *k != kex::EXTENSION_SUPPORT_AS_SERVER);
            let host_key = config.keys[0].algorithm();
            config.preferred.key = vec![host_key, rsa(None)].into();
        };
        let server = TestServer::with_config(old, |_, _| None);
        check_key(&server, &path, public.clone(), "");
        assert_eq!(server.logins().last().unwrap(), &format!("ssh-rsa {USER}"));
        let named = |config: &mut russh::server::Config| {
            let host_key = config.keys[0].algorithm();
            config.preferred.key = vec![host_key, rsa(None)].into();
        };
        let server = TestServer::with_config(named, |_, _| None);
        check_key(&server, &path, public, "");
    }

    /// Waits for the server to hold back an answer, then cancels.
    fn cancel_when_stalled(server: &TestServer, cancel: &AtomicBool) {
        while server.shared.waiting.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        cancel.store(true, Ordering::Relaxed);
    }

    #[test]
    fn cancelling_ends_calls_to_a_stalled_server() {
        let server = quiet_server();
        server.add("/a", pattern(100_000));
        let client = server.connect();
        type Call = fn(&SshClient, &RemoteFile) -> bool;
        let calls: [Call; 4] = [
            |client, _| client.list_dir("/").is_err(),
            |client, _| client.stat("/a").is_err(),
            |client, _| client.open_file("/a").is_err(),
            |_, file| file.read_at(0, &mut [0; 70_000]).is_err(),
        ];
        for call in calls {
            let cancel = AtomicBool::new(false);
            let start = Instant::now();
            client.with_cancel(&cancel, |client| {
                let file = client.open_file("/a").unwrap();
                server.shared.stalled.store(true, Ordering::SeqCst);
                std::thread::scope(|scope| {
                    scope.spawn(|| cancel_when_stalled(&server, &cancel));
                    assert!(call(client, &file));
                });
            });
            assert!(start.elapsed() < Duration::from_secs(5));
            server.shared.stalled.store(false, Ordering::SeqCst);
            server.shared.waiting.store(0, Ordering::SeqCst);
            assert!(client.stat("/a").is_ok()); // the session survived
        }
    }

    #[test]
    fn a_stalled_server_times_out() {
        let limits = Limits {
            session: Duration::from_millis(200),
            exec_idle: Duration::from_millis(200),
        };
        let server = quiet_server();
        server.add("/a", "a");
        let target = server.target(password(PASS));
        let open = || SshClient::open_with(&target, Some(&server.fingerprint), &GO, limits, None);

        let client = open().unwrap();
        let idle = client.exec("hang", b"", &mut |_| {}, &GO).unwrap_err();
        assert_eq!(idle.message, "Command timed out");
        let file = client.open_file("/a").unwrap();
        server.shared.stalled.store(true, Ordering::SeqCst);
        let error = file.read_at(0, &mut [0]).unwrap_err();
        assert!(error.to_string().contains("timeout"), "{error}");
        // The session is given up, so the next calls do not wait.
        assert_eq!(client.list_dir("/"), Err(SshError::cancelled()));

        let error = open().err().unwrap();
        assert_eq!(error.message, "The server stopped answering");
        assert_eq!(error.status, Status::ConnectFailed);
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut target = target.clone();
        target.port = silent.local_addr().unwrap().port();
        let error = SshClient::open_with(&target, None, &GO, limits, None)
            .err()
            .unwrap();
        assert!(error.message.contains("timeout"), "{error}");
        assert_eq!(LIMITS.session, Duration::from_secs(30));
        assert_eq!(LIMITS.exec_idle, Duration::from_secs(120));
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

    #[test]
    fn names_that_are_not_utf8() {
        for (bytes, text) in [
            (&b"/m/Bj\xf6rk.mp3"[..], "/m/Bj\u{ffff}F6rk.mp3"),
            (b"\xe4", "\u{ffff}E4"),
            ("ä\u{fffd}".as_bytes(), "ä\u{fffd}"),
            ("\u{ffff}27".as_bytes(), "\u{ffff}EF\u{ffff}BF\u{ffff}BF27"),
        ] {
            assert_eq!(encode_name(bytes), text);
            assert_eq!(path_bytes(text), bytes);
        }
        // No quote or other ASCII comes out of text that was not made by `encode_name`.
        for text in ["\u{ffff}27", "\u{ffff}", "\u{ffff}ä", "\u{ffff}zz"] {
            assert_eq!(path_bytes(text), text.as_bytes());
        }
        assert_eq!(shown_path("/m/Bj\u{ffff}F6rk"), "/m/Bj\u{fffd}rk");

        let server = TestServer::start(|command, _| Some((command.into(), 0)));
        let (folder, song) = ("/m\u{ffff}FC", "/m\u{ffff}FC/\u{ffff}F6.mp3");
        server.add(song, "abc");
        let client = server.connect();
        assert_eq!(client.list_dir("/").unwrap()[0].name, folder[1..]);
        assert_eq!(client.list_dir(folder).unwrap()[0].name, "\u{ffff}F6.mp3");
        assert_eq!(client.stat(song).unwrap().size, 3);
        let mut content = [0; 3];
        let file = client.open_file(song).unwrap();
        assert_eq!(file.read_at(0, &mut content).unwrap(), 3);
        assert_eq!(&content, b"abc");
        let mut ran = Vec::new();
        let mut collect = |chunk: &[u8]| ran.extend_from_slice(chunk);
        client.exec(song, b"", &mut collect, &GO).unwrap();
        assert_eq!(ran, song.as_bytes());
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
        assert!(!client.is_open() && server.connect().is_open());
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
