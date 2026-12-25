//! A cache file that one download thread writes while readers wait for the bytes they need.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// How often a waiting reader checks whether it was interrupted.
const POLL: Duration = Duration::from_millis(100);

/// Set of received byte ranges [start, end). Adjacent and overlapping ranges are merged.
#[derive(Debug, Default)]
pub struct RangeSet {
    ranges: BTreeMap<u64, u64>,
}

impl RangeSet {
    pub fn add(&mut self, mut start: u64, mut end: u64) {
        if end <= start {
            return;
        }
        while let Some((&s, &e)) = self.ranges.range(..=end).next_back() {
            if e < start {
                break;
            }
            start = start.min(s);
            end = end.max(e);
            self.ranges.remove(&s);
        }
        self.ranges.insert(start, end);
    }

    pub fn contains(&self, start: u64, end: u64) -> bool {
        end <= start || self.contiguous_from(start) >= end - start
    }

    /// Number of consecutive bytes present from offset on; 0 when the byte at offset is missing.
    pub fn contiguous_from(&self, offset: u64) -> u64 {
        let before = self.ranges.range(..=offset).next_back();
        before.map_or(0, |(_, &end)| end.saturating_sub(offset))
    }

    /// First missing run at or after offset and below limit.
    pub fn first_gap(&self, offset: u64, limit: u64) -> Option<(u64, u64)> {
        let start = offset + self.contiguous_from(offset);
        if offset >= limit || start >= limit {
            return None;
        }
        let next = self.ranges.range(start + 1..).next();
        Some((start, next.map_or(limit, |(&s, _)| s.min(limit))))
    }

    pub fn total(&self) -> u64 {
        self.ranges.iter().map(|(start, end)| end - start).sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Opening,
    Ready,
    Failed,
    Cancelled,
}

/// Why a download failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Connect,
    NotFound,
    Unsupported,
    TooLarge,
    Write,
    Transfer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub state: State,
    pub complete: bool,
    pub size: Option<u64>,
    /// End of the last read, or where a reader is waiting.
    pub read_position: u64,
    /// Consecutive bytes available from `read_position`.
    pub ahead: u64,
    /// How long a reader has been blocked, 0 if none is.
    pub waiting_ms: u64,
}

struct Inner {
    have: RangeSet,
    state: State,
    failure: Option<Failure>,
    size: Option<u64>,
    complete: bool,
    focus: Option<u64>,
    read_position: u64,
    waiters: usize,
    wait_start: Instant,
}

impl Inner {
    fn available(&self, offset: u64) -> u64 {
        let available = self.have.contiguous_from(offset);
        self.size
            .map_or(available, |size| available.min(size.saturating_sub(offset)))
    }

    fn start_waiting(&mut self) {
        self.waiters += 1;
        if self.waiters == 1 {
            self.wait_start = Instant::now();
        }
    }
}

/// The mutex only guards the bookkeeping; disk I/O runs outside it. The file is removed on drop.
pub struct GrowingFile {
    file: Option<(File, PathBuf)>,
    inner: Mutex<Inner>,
    changed: Condvar,
    stop: AtomicBool,
}

impl Drop for GrowingFile {
    fn drop(&mut self) {
        if let Some((file, path)) = self.file.take() {
            drop(file); // Windows cannot remove an open file
            let _ = fs::remove_file(path);
        }
    }
}

impl GrowingFile {
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path)?;
        Ok(Self::with_file(Some((file, path.to_owned()))))
    }

    /// Without a file every write fails; used when the cache directory is unusable.
    pub fn without_file() -> Self {
        Self::with_file(None)
    }

    fn with_file(file: Option<(File, PathBuf)>) -> Self {
        Self {
            file,
            inner: Mutex::new(Inner {
                have: RangeSet::default(),
                state: State::Opening,
                failure: None,
                size: None,
                complete: false,
                focus: None,
                read_position: 0,
                waiters: 0,
                wait_start: Instant::now(),
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, Inner>) -> MutexGuard<'a, Inner> {
        let result = self.changed.wait_timeout(guard, POLL);
        result.unwrap_or_else(PoisonError::into_inner).0
    }

    // ---- producer side

    /// Size `None`: unknown until `finish()`.
    pub fn set_ready(&self, size: Option<u64>) {
        let mut inner = self.lock();
        if inner.state != State::Opening {
            return;
        }
        inner.state = State::Ready;
        inner.size = size;
        inner.complete = size == Some(0);
        self.changed.notify_all();
    }

    pub fn fail(&self, failure: Failure) {
        let mut inner = self.lock();
        if matches!(inner.state, State::Failed | State::Cancelled) {
            return;
        }
        inner.state = State::Failed;
        inner.failure = Some(failure);
        self.changed.notify_all();
    }

    pub fn cancel(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.lock().state = State::Cancelled;
        self.changed.notify_all();
    }

    pub fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let (file, _) = self.file.as_ref().ok_or(io::ErrorKind::NotFound)?;
        write_all_at(file, data, offset)?;
        let mut inner = self.lock();
        inner.have.add(offset, offset + data.len() as u64);
        if inner
            .size
            .is_some_and(|size| inner.have.contiguous_from(0) >= size)
        {
            inner.complete = true;
        }
        self.changed.notify_all();
        Ok(())
    }

    /// Unknown size: the data written so far is the whole file.
    pub fn finish(&self) {
        let mut inner = self.lock();
        if inner.state != State::Ready {
            return;
        }
        inner.size = inner.size.or(Some(inner.have.contiguous_from(0)));
        inner.complete = true;
        self.changed.notify_all();
    }

    /// Where a waiting reader asked the download to continue.
    pub fn take_focus(&self) -> Option<u64> {
        self.lock().focus.take()
    }

    pub fn first_gap(&self, from: u64) -> Option<(u64, u64)> {
        let inner = self.lock();
        inner.have.first_gap(from, inner.size?)
    }

    /// Set when the producer should give up.
    pub fn stop_flag(&self) -> &AtomicBool {
        &self.stop
    }

    pub fn is_cancelled(&self) -> bool {
        self.lock().state == State::Cancelled
    }

    // ---- consumer side

    /// Waits until the producer is ready or has failed; `interrupted` is polled while waiting.
    pub fn wait_ready(&self, interrupted: &dyn Fn() -> bool) -> State {
        let mut inner = self.lock();
        if inner.state != State::Opening {
            return inner.state;
        }
        inner.start_waiting();
        while inner.state == State::Opening && !interrupted() {
            inner = self.wait(inner);
        }
        inner.waiters -= 1;
        inner.state
    }

    pub fn failure(&self) -> Option<Failure> {
        self.lock().failure
    }

    pub fn size(&self) -> Option<u64> {
        self.lock().size
    }

    pub fn is_complete(&self) -> bool {
        self.lock().complete
    }

    /// Whether everything before `offset` has arrived.
    pub fn has_start(&self, offset: u64) -> bool {
        let inner = self.lock();
        inner.complete || inner.have.contiguous_from(0) >= offset
    }

    /// Waits until at least one byte is there. Returns the bytes read, 0 at the end of the file, `None` on failure,
    /// cancel or interruption. Bytes that arrived before a failure can still be read.
    pub fn read(
        &self,
        offset: u64,
        buffer: &mut [u8],
        interrupted: &dyn Fn() -> bool,
    ) -> Option<usize> {
        if buffer.is_empty() {
            return Some(0);
        }
        let mut inner = self.lock();
        let mut waiting = false;
        let length = loop {
            if inner.state == State::Cancelled {
                break None;
            }
            let available = inner.available(offset);
            if available > 0 {
                break Some(available.min(buffer.len() as u64) as usize);
            }
            if inner.size.is_some_and(|size| offset >= size) {
                break Some(0);
            }
            if inner.state == State::Failed {
                break None;
            }
            if inner.complete {
                break Some(0);
            }
            if interrupted() {
                break None;
            }
            if !waiting {
                waiting = true;
                inner.start_waiting();
                inner.read_position = offset; // buffered-ahead is measured from where the player is waiting
                if inner.size.is_some() {
                    inner.focus = Some(offset);
                }
            }
            inner = self.wait(inner);
        };
        if waiting {
            inner.waiters -= 1;
        }
        drop(inner);
        let length = length?;
        if length == 0 {
            return Some(0);
        }
        let got = match read_at(&self.file.as_ref()?.0, &mut buffer[..length], offset) {
            Ok(got) if got > 0 => got,
            _ => return None,
        };
        self.lock().read_position = offset + got as u64;
        Some(got)
    }

    pub fn snapshot(&self) -> Snapshot {
        let inner = self.lock();
        Snapshot {
            state: inner.state,
            complete: inner.complete,
            size: inner.size,
            read_position: inner.read_position,
            ahead: inner.available(inner.read_position),
            waiting_ms: match inner.waiters {
                0 => 0,
                _ => inner.wait_start.elapsed().as_millis() as u64,
            },
        }
    }
}

#[cfg(unix)]
fn write_all_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    while !data.is_empty() {
        let written = std::os::windows::fs::FileExt::seek_write(file, data, offset)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
}

fn regular_files(directory: &Path) -> Vec<(SystemTime, PathBuf, u64)> {
    let entries = fs::read_dir(directory).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, entry.path(), meta.len()))
        })
        .collect()
}

/// Deletes the oldest regular files until the total size is at most `cap` bytes; `keep_name` is never deleted.
/// Returns the number of files removed.
pub fn enforce_cache_cap(directory: &Path, cap: u64, keep_name: &str) -> usize {
    let mut files = regular_files(directory);
    files.sort();
    let mut total: u64 = files.iter().map(|(_, _, size)| size).sum();
    let mut removed = 0;
    for (_, path, size) in files {
        if total <= cap {
            break;
        }
        if path.file_name().is_some_and(|name| name != keep_name) && fs::remove_file(&path).is_ok()
        {
            total -= size;
            removed += 1;
        }
    }
    removed
}

/// Removes every regular file in the directory.
pub fn clear_cache_directory(directory: &Path) {
    for (_, path, _) in regular_files(directory) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::{self, sleep};
    use tempfile::tempdir;

    const NEVER: &dyn Fn() -> bool = &|| false;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn pattern(size: usize) -> Vec<u8> {
        (0..size).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    fn new_file(dir: &tempfile::TempDir) -> GrowingFile {
        GrowingFile::create(&dir.path().join("a.part")).unwrap()
    }

    #[test]
    fn range_set() {
        let mut set = RangeSet::default();
        assert!(set.total() == 0 && set.contiguous_from(0) == 0);
        set.add(10, 20);
        set.add(30, 40);
        assert_eq!(
            [10, 15, 20, 5].map(|at| set.contiguous_from(at)),
            [10, 5, 0, 0]
        );
        set.add(20, 30); // bridges both
        assert!(set.contiguous_from(10) == 30 && set.total() == 30);
        set.add(12, 18); // inside
        assert_eq!(set.total(), 30);
        set.add(5, 12); // overlaps the start
        assert_eq!(set.contiguous_from(5), 35);
        assert!(set.contains(5, 40) && !set.contains(4, 40) && set.contains(7, 7));
        assert_eq!(set.first_gap(0, 100), Some((0, 5)));
        assert_eq!(set.first_gap(5, 100), Some((40, 100)));
        assert_eq!(set.first_gap(5, 40), None);
        set.add(60, 70);
        assert_eq!(set.first_gap(40, 100), Some((40, 60)));
        assert_eq!(set.first_gap(65, 100), Some((70, 100)));
        set.add(0, 100);
        assert!(set.first_gap(0, 100).is_none() && set.total() == 100);
    }

    #[test]
    fn read_waits_for_producer() {
        let dir = tempdir().unwrap();
        let file = new_file(&dir);
        let data = pattern(300_000);
        file.set_ready(Some(300_000));
        assert_eq!(file.wait_ready(NEVER), State::Ready);
        let mut out = vec![0; data.len()];
        thread::scope(|scope| {
            scope.spawn(|| {
                sleep(ms(150));
                file.write(0, &data[..100_000]).unwrap();
                sleep(ms(150));
                file.write(100_000, &data[100_000..]).unwrap();
            });
            let mut at = 0;
            while at < data.len() {
                match file.read(at as u64, &mut out[at..], NEVER) {
                    Some(got) if got > 0 => at += got,
                    _ => break,
                }
            }
        });
        assert!(out == data && file.is_complete());
        assert_eq!(file.read(300_000, &mut [0], NEVER), Some(0));
        let end = file.snapshot();
        assert!(end.ahead == 0 && end.read_position == 300_000);
    }

    #[test]
    fn seek_beyond_downloaded() {
        let dir = tempdir().unwrap();
        let file = new_file(&dir);
        let data = pattern(1000);
        file.set_ready(Some(1000));
        file.write(0, &data[..100]).unwrap();
        thread::scope(|scope| {
            // A downloader that follows the reader's focus and fills the gap afterwards.
            let producer = scope.spawn(|| {
                let focus = (0..200).find_map(|_| {
                    sleep(ms(10));
                    file.take_focus()
                });
                file.write(700, &data[700..]).unwrap();
                while let Some((start, end)) = file.first_gap(0) {
                    file.write(start, &data[start as usize..end as usize])
                        .unwrap();
                }
                focus
            });
            let mut buffer = [0; 300];
            assert_eq!(file.read(700, &mut buffer, NEVER), Some(300));
            assert_eq!(buffer, data[700..]);
            assert_eq!(file.read(0, &mut buffer[..100], NEVER), Some(100));
            assert_eq!(producer.join().unwrap(), Some(700));
        });
        assert!(file.is_complete());
        let mut all = [0; 1000];
        assert_eq!(file.read(0, &mut all, NEVER), Some(1000));
        assert_eq!(all, data[..]);
    }

    /// A reader waiting beyond the downloaded part counts as the read position, so "ahead" is 0.
    #[test]
    fn waiting_reader_sets_read_position() {
        let dir = tempdir().unwrap();
        let file = new_file(&dir);
        file.set_ready(Some(2000));
        file.write(0, &pattern(1000)).unwrap();
        assert_eq!(file.read(0, &mut [0; 100], NEVER), Some(100));
        assert_eq!(file.snapshot().ahead, 900);
        thread::scope(|scope| {
            scope.spawn(|| file.read(1500, &mut [0; 10], NEVER));
            sleep(ms(250));
            let waiting = file.snapshot();
            file.cancel();
            assert!(waiting.waiting_ms > 0);
            assert_eq!((waiting.read_position, waiting.ahead), (1500, 0));
        });
    }

    #[test]
    fn cancel_and_interrupt() {
        let dir = tempdir().unwrap();
        let file = new_file(&dir);
        file.set_ready(Some(1000));
        thread::scope(|scope| {
            let reader = scope.spawn(|| file.read(500, &mut [0; 10], NEVER));
            sleep(ms(250));
            let waited = file.snapshot().waiting_ms;
            file.cancel();
            assert!(waited >= 100);
            assert_eq!(reader.join().unwrap(), None);
        });
        assert!(file.is_cancelled() && file.stop_flag().load(Ordering::SeqCst));

        let other = GrowingFile::create(&dir.path().join("d.part")).unwrap();
        other.set_ready(Some(1000));
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let reader =
                scope.spawn(|| other.read(0, &mut [0; 10], &|| stop.load(Ordering::SeqCst)));
            sleep(ms(150));
            stop.store(true, Ordering::SeqCst);
            assert_eq!(reader.join().unwrap(), None);
        });
        assert_eq!(other.snapshot().waiting_ms, 0);
    }

    #[test]
    fn failure_keeps_received_data() {
        let dir = tempdir().unwrap();
        let file = new_file(&dir);
        file.set_ready(None);
        let data = pattern(500);
        file.write(0, &data).unwrap();
        file.fail(Failure::Transfer);
        let mut buffer = [0; 500];
        assert_eq!(file.read(0, &mut buffer, NEVER), Some(500));
        assert_eq!(buffer, data[..]);
        assert_eq!(file.read(500, &mut buffer, NEVER), None);
        assert_eq!(file.failure(), Some(Failure::Transfer));

        let failing = GrowingFile::create(&dir.path().join("f.part")).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                sleep(ms(100));
                failing.fail(Failure::NotFound);
            });
            assert_eq!(failing.wait_ready(NEVER), State::Failed);
        });
        assert_eq!(failing.failure(), Some(Failure::NotFound));
    }

    #[test]
    fn unknown_size_finish() {
        let dir = tempdir().unwrap();
        let file = new_file(&dir);
        file.set_ready(None);
        assert_eq!(file.size(), None);
        let data = pattern(1000);
        let mut out = Vec::new();
        thread::scope(|scope| {
            scope.spawn(|| {
                for (i, part) in data.chunks(100).enumerate() {
                    file.write(i as u64 * 100, part).unwrap();
                    sleep(ms(20));
                }
                file.finish();
            });
            let mut buffer = [0; 64];
            loop {
                match file.read(out.len() as u64, &mut buffer, NEVER) {
                    Some(0) => break,
                    got => out.extend_from_slice(&buffer[..got.unwrap()]),
                }
            }
        });
        assert!(out == data && file.size() == Some(1000) && file.is_complete());
    }

    #[test]
    fn file_removed_on_drop() {
        let dir = tempdir().unwrap();
        let file = new_file(&dir);
        assert!(dir.path().join("a.part").exists());
        drop(file);
        assert!(!dir.path().join("a.part").exists());
    }

    #[test]
    fn cache_cap() {
        let dir = tempdir().unwrap();
        for i in 0..4 {
            let file = File::create(dir.path().join(format!("f{i}"))).unwrap();
            file.set_len(1000).unwrap();
            // f0 is the oldest
            file.set_modified(SystemTime::now() - Duration::from_secs(1000 - i * 100))
                .unwrap();
        }
        let exists = |name| dir.path().join(name).exists();
        assert_eq!(enforce_cache_cap(dir.path(), 4000, "f0"), 0);
        assert_eq!(enforce_cache_cap(dir.path(), 2500, "f0"), 2); // f0 is kept although it is the oldest
        assert_eq!(
            ["f0", "f1", "f2", "f3"].map(exists),
            [true, false, false, true]
        );
        clear_cache_directory(dir.path());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
