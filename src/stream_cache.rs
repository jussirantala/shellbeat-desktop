//! Read-ahead for the playing track: it is fetched over one SSH/SFTP session as fast as the link allows into a private
//! file in the cache directory, and the decoder reads that file. Only one job is active: requesting another one cancels
//! the previous one and deletes its file. Nothing is written on the server.

use crate::growing::{self, Failure, GrowingFile, State};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const CAP_BYTES: u64 = 500 * 1024 * 1024;
/// Seconds of audio that must be buffered before a stalled player resumes.
pub const RESERVE_SECONDS: u64 = 10;
const FIRST_CHUNK_BYTES: u64 = 64 * 1024; // small first read after a start or jump: playback starts sooner
const CHUNK_BYTES: usize = 256 * 1024;
const DIRECT_CHUNK_BYTES: usize = 128 * 1024;
const MINIMUM_FREE_BYTES: u64 = 200 * 1024 * 1024; // free space that must remain after caching a file

/// An opened remote track.
pub trait RemoteFetch: Send {
    fn size(&self) -> u64;
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize>;
    /// Runs the Data saver transcode and hands out its output until it ends or `cancel` is set. An exit status other
    /// than 0 is an error.
    fn run(&mut self, on_chunk: &mut dyn FnMut(&[u8]), cancel: &AtomicBool) -> io::Result<()>;
}

/// Connects and opens the track; gives up when the flag is set. Called again when the connection drops.
pub type Opener =
    Box<dyn FnMut(&AtomicBool) -> Result<Box<dyn RemoteFetch>, Failure> + Send + 'static>;

/// Waits before each attempt to connect again; every chunk that arrives starts a new round.
const RETRY_MS: &[u64] = if cfg!(test) {
    &[0, 1, 5, 20]
} else {
    &[0, 500, 1000, 2000, 4000, 8000, 15_000]
};

/// The remote file and the way to open it again.
struct Remote {
    open: Opener,
    fetch: Option<Box<dyn RemoteFetch>>,
    size: u64,
}

impl Remote {
    /// Reads at least one byte, over a new connection when the old one is gone.
    fn read_at(
        &mut self,
        offset: u64,
        buffer: &mut [u8],
        stop: &AtomicBool,
    ) -> Result<usize, Failure> {
        let mut waits = RETRY_MS.iter();
        loop {
            if let Some(fetch) = &mut self.fetch {
                match fetch.read_at(offset, buffer) {
                    Ok(got) if got > 0 && got <= buffer.len() => return Ok(got),
                    _ => self.fetch = None,
                }
            }
            let wait = Duration::from_millis(*waits.next().ok_or(Failure::Transfer)?);
            let until = Instant::now() + wait;
            while !stop.load(Ordering::SeqCst) && Instant::now() < until {
                thread::sleep(wait.min(Duration::from_millis(50)));
            }
            if stop.load(Ordering::SeqCst) {
                return Err(Failure::Transfer);
            }
            match (self.open)(stop) {
                Ok(fetch) if fetch.size() == self.size => self.fetch = Some(fetch),
                Ok(_) => return Err(Failure::Transfer), // another file by now: what is here does not fit it
                Err(Failure::Connect | Failure::Transfer) => {}
                Err(failure) => return Err(failure),
            }
        }
    }
}

pub struct StreamRequest {
    pub source_id: String,
    pub path: String,
    /// Ogg Opus transcode at this bitrate starting at `start_secs`; the original file when `None`.
    pub kbps: Option<u32>,
    pub start_secs: f64,
    /// Estimated audio data rate, 0 if unknown.
    pub bytes_per_second: u64,
    /// Only called when no running job can be shared, and to reconnect.
    pub open: Opener,
}

impl StreamRequest {
    fn key(&self) -> String {
        let kbps = self.kbps.unwrap_or(0);
        format!(
            "{}\n{}\n{kbps}\n{:.3}",
            self.source_id, self.path, self.start_secs
        )
    }
}

/// One download into the stream cache.
pub struct StreamJob {
    key: String,
    pub file: GrowingFile,
    bytes_per_second: AtomicU64,
    /// The remote file when it cannot be cached (too large, disk full): readers then read the server directly.
    direct: Mutex<Option<Remote>>,
}

impl StreamJob {
    fn direct(&self) -> MutexGuard<'_, Option<Remote>> {
        self.direct.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Never waits for a reader that is busy with the network.
    fn has_direct(&self) -> bool {
        match self.direct.try_lock() {
            Ok(direct) => direct.is_some(),
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Poisoned(_)) => false,
        }
    }

    fn can_reuse(&self) -> bool {
        let state = self.file.snapshot().state;
        can_reuse(state, self.file.failure()) && (state != State::Failed || self.has_direct())
    }

    /// The network ended the job, not the file: a new request may continue where this one stopped.
    pub fn transfer_failed(&self) -> bool {
        match self.file.failure() {
            Some(Failure::Connect | Failure::Transfer) => true,
            _ => self.reads_directly() && !self.has_direct(),
        }
    }

    fn reads_directly(&self) -> bool {
        let failure = self.file.failure();
        !self.file.is_cancelled() && matches!(failure, Some(Failure::TooLarge | Failure::Write))
    }
}

/// Whether a job in this state is handed out again for the same request. A too-large file stays marked so that it goes
/// straight to direct streaming without another SSH session.
fn can_reuse(state: State, failure: Option<Failure>) -> bool {
    match state {
        State::Opening | State::Ready => true,
        State::Failed => failure == Some(Failure::TooLarge),
        State::Cancelled => false,
    }
}

/// Keeps the last block read from a remote file, so that small reads do not cost a round trip each.
#[derive(Default)]
struct Block {
    start: u64,
    data: Vec<u8>,
}

impl Block {
    fn read(
        &mut self,
        remote: &mut Remote,
        offset: u64,
        buffer: &mut [u8],
        block_bytes: usize,
        stop: &AtomicBool,
    ) -> Result<usize, Failure> {
        if offset < self.start || offset >= self.start + self.data.len() as u64 {
            self.data.resize(block_bytes, 0);
            let got = remote.read_at(offset, &mut self.data, stop);
            self.data.truncate(got.unwrap_or(0));
            self.start = offset;
            got?;
        }
        let from = &self.data[(offset - self.start) as usize..];
        let length = from.len().min(buffer.len());
        buffer[..length].copy_from_slice(&from[..length]);
        Ok(length)
    }
}

/// Reads a job's audio while it is downloaded, waiting for bytes that have not arrived yet.
pub struct StreamReader {
    job: Arc<StreamJob>,
    interrupt: Arc<AtomicBool>,
    size: Option<u64>,
    position: u64,
    block: Block,
}

impl StreamReader {
    /// Waits until the track is open. Setting `interrupt` ends this and every later wait with an error.
    pub fn open(job: Arc<StreamJob>, interrupt: Arc<AtomicBool>) -> io::Result<Self> {
        let state = job.file.wait_ready(&|| interrupt.load(Ordering::SeqCst));
        let size = match state {
            State::Ready => job.file.size(),
            State::Failed if job.reads_directly() => {
                job.direct().as_ref().map(|remote| remote.size)
            }
            _ => None,
        };
        if state != State::Ready && size.is_none() {
            return Err(io::Error::other("the stream could not be opened"));
        }
        Ok(Self {
            job,
            interrupt,
            size,
            position: 0,
            block: Block::default(),
        })
    }

    /// `None` while the size is unknown (a transcode).
    pub fn size(&self) -> Option<u64> {
        self.size
    }
}

impl Read for StreamReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let interrupted = || self.interrupt.load(Ordering::SeqCst);
        let got = match self.job.file.read(self.position, buffer, &interrupted) {
            Some(got) => got,
            None if !interrupted() && self.job.reads_directly() => {
                if self.size.is_some_and(|size| self.position >= size) {
                    return Ok(0);
                }
                let mut direct = self.job.direct();
                let remote = direct.as_mut().ok_or(io::ErrorKind::NotConnected)?;
                let (at, chunk) = (self.position, DIRECT_CHUNK_BYTES);
                let got = self.block.read(remote, at, buffer, chunk, &self.interrupt);
                match got {
                    Ok(got) => got,
                    Err(_) => {
                        if !interrupted() {
                            *direct = None; // a new request connects again
                        }
                        return Err(io::Error::other("the transfer failed"));
                    }
                }
            }
            None => return Err(io::Error::other("the stream ended early")),
        };
        self.position += got as u64;
        Ok(got)
    }
}

impl Seek for StreamReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.position.checked_add_signed(by),
            SeekFrom::End(by) => {
                let size = self.size.ok_or(io::ErrorKind::Unsupported)?;
                size.checked_add_signed(by)
            }
        };
        self.position = target.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BufferState {
    pub active: bool,
    pub complete: bool,
    /// How long a reader has been blocked.
    pub waiting_ms: u64,
    /// Bytes buffered after the read position.
    pub ahead: u64,
    /// Bytes of the reserve that resumes playback.
    pub reserve: u64,
}

struct Jobs {
    active: Option<Arc<StreamJob>>,
    threads: Vec<JoinHandle<()>>,
    counter: u64,
}

pub struct StreamCache {
    /// `None` when unusable; files are then streamed directly.
    directory: Option<PathBuf>,
    jobs: Mutex<Jobs>,
}

impl StreamCache {
    /// Creates the directory and removes files left over from an earlier run.
    pub fn new(directory: &Path) -> Self {
        let usable = std::fs::create_dir_all(directory).is_ok();
        if usable {
            growing::clear_cache_directory(directory);
        }
        Self {
            directory: usable.then(|| directory.to_owned()),
            jobs: Mutex::new(Jobs {
                active: None,
                threads: Vec::new(),
                counter: 0,
            }),
        }
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the job for the request, starting it if needed.
    pub fn acquire(&self, request: StreamRequest) -> Arc<StreamJob> {
        let mut jobs = self.jobs();
        jobs.threads.retain(|thread| !thread.is_finished());
        let key = request.key();
        if let Some(active) = jobs.active.take() {
            if active.key == key && active.can_reuse() {
                if request.bytes_per_second > 0 {
                    active
                        .bytes_per_second
                        .store(request.bytes_per_second, Ordering::Relaxed);
                }
                jobs.active = Some(active.clone());
                return active;
            }
            active.file.cancel();
        }
        jobs.counter += 1;
        let name = format!("track-{}.part", jobs.counter);
        let directory = self.directory.clone();
        let file = directory
            .as_ref()
            .and_then(|directory| GrowingFile::create(&directory.join(&name)).ok());
        if let Some(directory) = &directory {
            growing::enforce_cache_cap(directory, CAP_BYTES, &name);
        }
        let job = Arc::new(StreamJob {
            key,
            file: file.unwrap_or_else(GrowingFile::without_file),
            bytes_per_second: AtomicU64::new(request.bytes_per_second),
            direct: Mutex::new(None),
        });
        jobs.active = Some(job.clone());
        let for_thread = FailOnExit(job.clone());
        let thread = thread::Builder::new()
            .name("stream-cache".into())
            .spawn(move || {
                let job = &for_thread.0;
                if let Err(failure) = download(job, request, directory.as_deref()) {
                    job.file.fail(failure);
                }
            });
        jobs.threads.extend(thread); // when it cannot start, the dropped closure fails the job
        job
    }

    /// Cancels the active job and removes its file, which a decoder may still hold open when the process ends.
    pub fn shutdown(&self) {
        if let Some(active) = self.jobs().active.take() {
            active.file.cancel();
        }
        if let Some(directory) = &self.directory {
            growing::clear_cache_directory(directory);
        }
    }

    /// Waits for the download threads to end. One that is stuck in the network is left to die with the process;
    /// returns false then.
    pub fn wait_for_jobs(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.jobs().threads.retain(|thread| !thread.is_finished());
            if self.jobs().threads.is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn buffer_state(&self) -> BufferState {
        let Some(job) = self.jobs().active.clone() else {
            return BufferState::default();
        };
        let s = job.file.snapshot();
        if !matches!(s.state, State::Opening | State::Ready) {
            return BufferState::default();
        }
        let reserve = job.bytes_per_second.load(Ordering::Relaxed) * RESERVE_SECONDS;
        BufferState {
            active: true,
            complete: s.complete,
            waiting_ms: s.waiting_ms,
            ahead: s.ahead,
            reserve: s.size.map_or(reserve, |size| {
                reserve.min(size.saturating_sub(s.read_position))
            }),
        }
    }
}

impl Drop for StreamCache {
    fn drop(&mut self) {
        self.shutdown();
        self.wait_for_jobs(Duration::from_secs(5));
    }
}

/// Fails an unfinished job when its thread ends for any reason, so that no reader waits forever.
struct FailOnExit(Arc<StreamJob>);

impl Drop for FailOnExit {
    fn drop(&mut self) {
        if !self.0.file.is_complete() {
            self.0.file.fail(Failure::Transfer);
        }
    }
}

fn download(
    job: &StreamJob,
    request: StreamRequest,
    directory: Option<&Path>,
) -> Result<(), Failure> {
    let out = &job.file;
    if out.is_cancelled() {
        return Ok(());
    }
    let mut open = request.open;
    let mut fetch = open(out.stop_flag())?;
    if out.is_cancelled() {
        return Ok(());
    }
    if request.kbps.is_some() {
        return fill_from_command(out, &mut *fetch);
    }
    let size = fetch.size();
    let mut remote = Remote {
        open,
        fetch: Some(fetch),
        size,
    };
    if is_mp4_audio_file(&request.path) && !has_mp4_initialization(&mut remote, out.stop_flag())? {
        return Err(Failure::Unsupported);
    }
    let mut failure = None;
    let mut result = if size > CAP_BYTES || !has_room_for(out, size, directory) {
        Err(Failure::TooLarge)
    } else {
        fill_from_reader(out, size, &mut |at, buffer| {
            remote.read_at(at, buffer, out.stop_flag()).map_err(|why| {
                failure = Some(why);
                io::Error::other("the transfer failed")
            })
        })
    };
    if result == Err(Failure::Transfer) {
        result = Err(failure.unwrap_or(Failure::Transfer)); // the file may be gone from the server
    }
    if matches!(result, Err(Failure::TooLarge | Failure::Write)) {
        *job.direct() = Some(remote);
    }
    result
}

/// Fills `out` from `read_at` until the whole file is there or `out` is cancelled. Starts at 0, follows the reader's
/// focus when it waits beyond the downloaded part, then fills the gaps.
pub fn fill_from_reader(
    out: &GrowingFile,
    size: u64,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<usize>,
) -> Result<(), Failure> {
    out.set_ready(Some(size));
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut cursor = 0;
    let mut after_jump = true;
    while !out.is_cancelled() {
        if let Some(focus) = out.take_focus().filter(|&focus| focus != cursor) {
            cursor = focus;
            after_jump = true;
        }
        let Some((start, end)) = out.first_gap(cursor).or_else(|| out.first_gap(0)) else {
            break; // everything is here
        };
        after_jump |= start != cursor;
        cursor = start;
        let limit = if after_jump {
            FIRST_CHUNK_BYTES
        } else {
            CHUNK_BYTES as u64
        };
        let wanted = &mut buffer[..(end - start).min(limit) as usize];
        let got = match read_at(cursor, wanted) {
            Ok(got) if got > 0 && got <= wanted.len() => got,
            _ => return Err(Failure::Transfer),
        };
        out.write(cursor, &buffer[..got])
            .map_err(|_| Failure::Write)?;
        cursor += got as u64;
        after_jump = false;
    }
    Ok(())
}

fn fill_from_command(out: &GrowingFile, fetch: &mut dyn RemoteFetch) -> Result<(), Failure> {
    let mut written = 0;
    let mut failed_write = false;
    let result = fetch.run(
        &mut |data| {
            if failed_write || out.is_cancelled() {
                return;
            }
            out.set_ready(None); // the first output proves the command works; a no-op afterwards
            if out.write(written, data).is_err() {
                failed_write = true;
                out.stop_flag().store(true, Ordering::SeqCst); // ends the command
            }
            written += data.len() as u64;
        },
        out.stop_flag(),
    );
    if failed_write {
        return Err(Failure::Write);
    }
    if result.is_err() || written == 0 {
        return Err(Failure::Transfer);
    }
    out.finish();
    Ok(())
}

/// True when there is room for size bytes plus the reserve. The previous track's file may still be on its way out, so a
/// short shortage is given a moment to clear.
fn has_room_for(out: &GrowingFile, size: u64, directory: Option<&Path>) -> bool {
    let Some(directory) = directory else {
        return false;
    };
    for _ in 0..20 {
        if fs4::available_space(directory).is_ok_and(|free| free >= size + MINIMUM_FREE_BYTES) {
            return true;
        }
        if out.is_cancelled() {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

fn is_mp4_audio_file(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, suffix)| {
        suffix.eq_ignore_ascii_case("m4a") || suffix.eq_ignore_ascii_case("alac")
    })
}

/// Fragmented MP4 still needs an initialization box; standalone media segments cannot be played. The box budget bounds
/// the work on junk files made of small boxes, as each one may cost a round trip.
fn has_mp4_initialization(remote: &mut Remote, stop: &AtomicBool) -> Result<bool, Failure> {
    let end = remote.size;
    let mut block = Block::default();
    let mut read = |at: u64, buffer: &mut [u8]| -> Result<(), Failure> {
        let mut done = 0;
        while done < buffer.len() {
            let at = at + done as u64;
            done += block.read(remote, at, &mut buffer[done..], 64 * 1024, stop)?;
        }
        Ok(())
    };
    let mut position = 0;
    for _ in 0..4096 {
        let left = end - position;
        let mut header = [0; 8];
        if left < 8 {
            return Ok(false);
        }
        read(position, &mut header)?;
        let [a, b, c, d, kind @ ..] = header;
        let (size, header_size) = match u32::from_be_bytes([a, b, c, d]) {
            0 => (left, 8),
            1 => {
                let mut large = [0; 8];
                if left < 16 {
                    return Ok(false);
                }
                read(position + 8, &mut large)?;
                (u64::from_be_bytes(large), 16)
            }
            size => (size.into(), 8),
        };
        if size < header_size || size > left {
            return Ok(false);
        }
        if &kind == b"moov" && size > header_size {
            return Ok(true);
        }
        position += size;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::thread::sleep;
    use tempfile::tempdir;

    const NEVER: &dyn Fn() -> bool = &|| false;

    fn pattern(size: usize) -> Vec<u8> {
        (0..size).map(|i| (i * 13 + i / 97) as u8).collect()
    }

    fn read_exact(file: &GrowingFile, at: u64, buffer: &mut [u8]) {
        let mut done = 0;
        while done < buffer.len() {
            let got = file.read(at + done as u64, &mut buffer[done..], NEVER);
            done += got.filter(|&got| got > 0).expect("bytes");
        }
    }

    /// A remote file in memory. `claimed` overrides the size it reports.
    #[derive(Clone)]
    struct Memory {
        data: Vec<u8>,
        claimed: Option<u64>,
        fail_from: u64,
    }

    impl RemoteFetch for Memory {
        fn size(&self) -> u64 {
            self.claimed.unwrap_or(self.data.len() as u64)
        }
        fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
            if offset >= self.fail_from {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            let from = self.data.get(offset as usize..).unwrap_or_default();
            let length = from.len().min(buffer.len());
            buffer[..length].copy_from_slice(&from[..length]);
            Ok(length)
        }
        fn run(&mut self, on_chunk: &mut dyn FnMut(&[u8]), cancel: &AtomicBool) -> io::Result<()> {
            for chunk in self.data.chunks(1000) {
                if cancel.load(Ordering::SeqCst) {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                on_chunk(chunk);
            }
            match self.fail_from {
                u64::MAX => Ok(()),
                _ => Err(io::Error::other("exit status 1")),
            }
        }
    }

    fn memory(data: Vec<u8>) -> Memory {
        Memory {
            data,
            claimed: None,
            fail_from: u64::MAX,
        }
    }

    fn request(path: &str, open: Opener) -> StreamRequest {
        StreamRequest {
            source_id: "s".into(),
            path: path.into(),
            kbps: None,
            start_secs: 0.0,
            bytes_per_second: 1000,
            open,
        }
    }

    fn serve(path: &str, fetch: Memory) -> StreamRequest {
        request(path, Box::new(move |_| Ok(Box::new(fetch.clone()))))
    }

    /// Connects until it is told to stop, like a server that never answers.
    fn hanging(path: &str) -> StreamRequest {
        request(
            path,
            Box::new(|stop| {
                while !stop.load(Ordering::SeqCst) {
                    sleep(Duration::from_millis(5));
                }
                Err(Failure::Connect)
            }),
        )
    }

    fn read_all(job: &Arc<StreamJob>) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        StreamReader::open(job.clone(), Arc::default())?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn download_loop_jumps_and_fills_gaps() {
        let dir = tempdir().unwrap();
        let file = GrowingFile::create(&dir.path().join("a.part")).unwrap();
        let data = pattern(1_000_000);
        let mut source = memory(data.clone());
        let mut offsets = Vec::new();
        thread::scope(|scope| {
            let downloader = scope.spawn(|| {
                fill_from_reader(&file, 1_000_000, &mut |at, buffer| {
                    offsets.push(at);
                    sleep(Duration::from_millis(30));
                    source.read_at(at, buffer)
                })
            });
            assert_eq!(file.wait_ready(NEVER), State::Ready);
            let mut bytes = [0; 16];
            read_exact(&file, 0, &mut bytes);
            read_exact(&file, 700_000, &mut bytes); // beyond the download
            assert_eq!(bytes, data[700_000..700_016]);
            assert_eq!(downloader.join().unwrap(), Ok(()));
        });
        assert!(file.is_complete());
        let mut all = vec![0; data.len()];
        read_exact(&file, 0, &mut all);
        assert!(all == data); // the gap before the jump target was filled afterwards
        assert!(offsets[0] == 0 && offsets.contains(&700_000));
    }

    #[test]
    fn download_loop_failure_and_cancel() {
        let dir = tempdir().unwrap();
        let file = GrowingFile::create(&dir.path().join("b.part")).unwrap();
        let result = fill_from_reader(&file, 1000, &mut |_, _| Ok(0));
        assert_eq!(result, Err(Failure::Transfer));

        let file = GrowingFile::create(&dir.path().join("c.part")).unwrap();
        let reads = AtomicUsize::new(0);
        thread::scope(|scope| {
            scope.spawn(|| {
                fill_from_reader(&file, 100 * 1024 * 1024, &mut |_, buffer| {
                    reads.fetch_add(1, Ordering::SeqCst);
                    sleep(Duration::from_millis(5));
                    Ok(buffer.len())
                })
            });
            sleep(Duration::from_millis(100));
            file.cancel(); // returns at once instead of fetching 100 MB
        });
        assert!((1..100).contains(&reads.load(Ordering::SeqCst)));
    }

    #[test]
    fn reuse_rules() {
        assert!(can_reuse(State::Opening, None) && can_reuse(State::Ready, None));
        assert!(can_reuse(State::Failed, Some(Failure::TooLarge)));
        assert!(!can_reuse(State::Failed, Some(Failure::Connect)));
        assert!(!can_reuse(State::Failed, Some(Failure::Write)));
        assert!(!can_reuse(State::Cancelled, None));
    }

    #[test]
    fn acquire_reuses_cancels_and_shuts_down() {
        let dir = tempdir().unwrap();
        let cache = StreamCache::new(&dir.path().join("stream"));
        assert!(!cache.buffer_state().active);
        let a = cache.acquire(hanging("one.mp3"));
        assert!(cache.buffer_state().active);
        assert!(Arc::ptr_eq(&a, &cache.acquire(hanging("one.mp3")))); // the same request shares the job
        let b = cache.acquire(hanging("two.mp3"));
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(a.file.wait_ready(NEVER), State::Cancelled); // the old job is cancelled
        cache.shutdown();
        assert!(b.file.is_cancelled() && !cache.buffer_state().active);
        assert!(cache.wait_for_jobs(Duration::from_secs(20)));
    }

    #[test]
    fn failed_job_is_replaced() {
        let dir = tempdir().unwrap();
        let cache = StreamCache::new(&dir.path().join("stream"));
        let refused = || request("one.mp3", Box::new(|_| Err(Failure::Connect)));
        let first = cache.acquire(refused());
        assert_eq!(first.file.wait_ready(NEVER), State::Failed);
        assert_eq!(first.file.failure(), Some(Failure::Connect));
        assert!(!cache.buffer_state().active);
        let second = cache.acquire(refused());
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.file.wait_ready(NEVER), State::Failed);

        let panicking = cache.acquire(request("two.mp3", Box::new(|_| panic!("expected"))));
        assert_eq!(panicking.file.wait_ready(NEVER), State::Failed);
    }

    #[test]
    fn cached_file_is_read_and_removed() {
        let dir = tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let data = pattern(600_000);
        let job = cache.acquire(serve("one.mp3", memory(data.clone())));
        assert!(read_all(&job).unwrap() == data);
        assert!(cache.buffer_state().complete);
        let mut reader = StreamReader::open(job.clone(), Arc::default()).unwrap();
        assert_eq!(reader.seek(SeekFrom::End(-4)).unwrap(), 599_996);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, data[599_996..]);
        assert!(reader.seek(SeekFrom::Current(-600_001)).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        cache.shutdown();
        assert!(cache.wait_for_jobs(Duration::from_secs(20)));
        #[cfg(unix)] // Windows lists it until it is closed
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        drop((job, reader));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn uncachable_file_is_read_directly() {
        let dir = tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let data = pattern(400_000);
        let huge = || {
            let mut fetch = memory(data.clone());
            fetch.claimed = Some(CAP_BYTES + 1);
            fetch.fail_from = 300_000;
            serve("huge.flac", fetch)
        };
        let job = cache.acquire(huge());
        let mut reader = StreamReader::open(job.clone(), Arc::default()).unwrap();
        assert_eq!(reader.size(), Some(CAP_BYTES + 1));
        reader.seek(SeekFrom::Start(200_000)).unwrap();
        let mut some = [0; 1000];
        reader.read_exact(&mut some).unwrap();
        assert_eq!(some, data[200_000..201_000]);
        assert!(Arc::ptr_eq(&job, &cache.acquire(huge()))); // no second connection
        reader.seek(SeekFrom::Start(350_000)).unwrap();
        assert!(reader.read(&mut some).is_err());
        assert!(!Arc::ptr_eq(&job, &cache.acquire(huge()))); // the connection broke: connect again

        // A cache directory that cannot be created.
        std::fs::write(dir.path().join("file"), "x").unwrap();
        let cache = StreamCache::new(&dir.path().join("file/stream"));
        let job = cache.acquire(serve("one.mp3", memory(data.clone())));
        assert!(read_all(&job).unwrap() == data);
    }

    #[test]
    fn transcode_has_unknown_size_and_reports_failure() {
        let dir = tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let transcode = |start_secs, fetch| {
            let mut request = serve("one.flac", fetch);
            (request.kbps, request.start_secs) = (Some(96), start_secs);
            cache.acquire(request)
        };
        let data = pattern(5500);
        let good = transcode(0.0, memory(data.clone()));
        assert!(read_all(&good).unwrap() == data);
        let mut broken = memory(data);
        broken.fail_from = 0;
        let broken = transcode(1.5, broken); // another start is another job
        assert!(!Arc::ptr_eq(&good, &broken));
        assert!(read_all(&broken).is_err());
        let empty = transcode(2.0, memory(Vec::new()));
        assert_eq!(empty.file.wait_ready(NEVER), State::Failed);
    }

    #[test]
    fn mp4_needs_a_moov_box() {
        let mp4 = |boxes: &[(&[u8; 4], usize)]| {
            let mut data = Vec::new();
            for &(kind, body) in boxes {
                data.extend((body as u32 + 8).to_be_bytes());
                data.extend(kind);
                data.extend(vec![0; body]);
            }
            memory(data)
        };
        let good = [(b"ftyp", 8), (b"mdat", 200_000), (b"moov", 4)];
        let playable = |fetch: Memory| {
            let mut remote = Remote {
                size: fetch.size(),
                fetch: Some(Box::new(fetch)),
                open: Box::new(|_| Err(Failure::Connect)),
            };
            has_mp4_initialization(&mut remote, &AtomicBool::new(false))
        };
        assert_eq!(playable(mp4(&good)), Ok(true));
        assert_eq!(playable(mp4(&good[..2])), Ok(false));
        assert_eq!(playable(mp4(&[(b"moov", 0)])), Ok(false));
        assert_eq!(playable(memory(vec![0xff; 40])), Ok(false));
        assert_eq!(playable(memory(Vec::new())), Ok(false));
        let mut broken = mp4(&good);
        broken.fail_from = 0;
        assert_eq!(playable(broken), Err(Failure::Transfer)); // not a verdict on the file
        assert!(is_mp4_audio_file("/a/B.M4A") && !is_mp4_audio_file("/a/b.mp3"));

        let dir = tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let job = cache.acquire(serve("segment.m4a", mp4(&good[..2])));
        assert_eq!(job.file.wait_ready(NEVER), State::Failed);
        assert_eq!(job.file.failure(), Some(Failure::Unsupported));
    }

    type Reads = Arc<Mutex<Vec<(u64, u64)>>>;

    /// A connection that breaks when `left` bytes were read; `reads` logs the ranges that arrived.
    struct Flaky {
        memory: Memory,
        left: usize,
        reads: Reads,
    }

    impl RemoteFetch for Flaky {
        fn size(&self) -> u64 {
            self.memory.size()
        }
        fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
            let room = buffer.len().min(self.left);
            if room == 0 {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            let got = self.memory.read_at(offset, &mut buffer[..room])?;
            self.left -= got;
            self.reads
                .lock()
                .unwrap()
                .push((offset, offset + got as u64));
            Ok(got)
        }
        fn run(&mut self, _: &mut dyn FnMut(&[u8]), _: &AtomicBool) -> io::Result<()> {
            unreachable!()
        }
    }

    fn flaky(memory: Memory, per_connection: usize) -> (StreamRequest, Reads, Arc<AtomicUsize>) {
        let (reads, opened) = (Reads::default(), Arc::new(AtomicUsize::new(0)));
        let (log, count) = (reads.clone(), opened.clone());
        let open = move |_: &AtomicBool| -> Result<Box<dyn RemoteFetch>, Failure> {
            if count.fetch_add(1, Ordering::SeqCst) % 3 == 1 {
                return Err(Failure::Connect); // not every attempt gets through
            }
            Ok(Box::new(Flaky {
                memory: memory.clone(),
                left: per_connection,
                reads: log.clone(),
            }))
        };
        (request("one.mp3", Box::new(open)), reads, opened)
    }

    #[test]
    fn a_dropped_connection_continues_with_what_is_missing() {
        let dir = tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        let data = pattern(1_000_000);
        let (request, reads, opened) = flaky(memory(data.clone()), 150_000);
        let job = cache.acquire(request);
        assert!(read_all(&job).unwrap() == data);
        assert!(opened.load(Ordering::SeqCst) >= 7);
        let mut reads = reads.lock().unwrap().clone();
        reads.sort_unstable();
        assert_eq!((reads[0].0, reads.last().unwrap().1), (0, 1_000_000));
        assert!(reads.windows(2).all(|pair| pair[0].1 == pair[1].0)); // nothing was fetched twice

        // A file that is read directly from the server survives it too.
        let mut huge = memory(data.clone());
        huge.claimed = Some(CAP_BYTES + 1);
        let (mut request, _, opened) = flaky(huge, 150_000);
        request.path = "huge.mp3".into();
        let job = cache.acquire(request);
        let mut reader = StreamReader::open(job.clone(), Arc::default()).unwrap();
        let mut all = vec![0; data.len()];
        reader.read_exact(&mut all).unwrap();
        assert!(all == data && opened.load(Ordering::SeqCst) >= 7);
        assert!(!job.transfer_failed());
    }

    #[test]
    fn reconnecting_ends() {
        let dir = tempdir().unwrap();
        let cache = StreamCache::new(dir.path());
        // The first connection breaks after one chunk; `then` answers the later ones.
        let job = |then: fn(&AtomicBool) -> Result<Memory, Failure>| {
            let opened = Arc::new(AtomicUsize::new(0));
            let count = opened.clone();
            let open = move |stop: &AtomicBool| -> Result<Box<dyn RemoteFetch>, Failure> {
                let mut first = memory(pattern(1_000_000));
                first.fail_from = FIRST_CHUNK_BYTES;
                match count.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(Box::new(first)),
                    _ => Ok(Box::new(then(stop)?)),
                }
            };
            (cache.acquire(request("one.mp3", Box::new(open))), opened)
        };
        let failure = |job: &Arc<StreamJob>| {
            assert!(read_all(job).is_err());
            job.file.failure()
        };

        let (gone, opened) = job(|_| Err(Failure::Connect));
        assert_eq!(failure(&gone), Some(Failure::Transfer));
        assert!(gone.transfer_failed());
        assert_eq!(opened.load(Ordering::SeqCst), 1 + RETRY_MS.len());

        let (changed, opened) = job(|_| Ok(memory(pattern(1_000_001))));
        assert_eq!(failure(&changed), Some(Failure::Transfer));
        assert_eq!(opened.load(Ordering::SeqCst), 2);

        let (deleted, _) = job(|_| Err(Failure::NotFound));
        assert_eq!(failure(&deleted), Some(Failure::NotFound));
        assert!(!deleted.transfer_failed());

        let (waiting, opened) = job(|stop| {
            while !stop.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(1));
            }
            Err(Failure::Connect)
        });
        while opened.load(Ordering::SeqCst) < 2 {
            sleep(Duration::from_millis(1));
        }
        cache.shutdown();
        assert!(cache.wait_for_jobs(Duration::from_secs(5)));
        assert_eq!(opened.load(Ordering::SeqCst), 2);
        assert!(waiting.file.is_cancelled());
    }
}
