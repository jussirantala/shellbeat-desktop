//! Saves a copy of a track. The file appears under its name only when it is complete, and nothing is ever replaced.

use crate::stream_cache::Opener;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Saved,
    Cancelled,
    Collision,
    ReadFailed,
    WriteFailed,
}

pub enum Input {
    Local(PathBuf),
    Remote(Opener),
}

/// Blocking; run it on its own thread. `progress` gets the finished fraction at most about seven times a second.
pub fn run(
    input: Input,
    destination: &Path,
    progress: &mut dyn FnMut(f64),
    cancel: &AtomicBool,
) -> Outcome {
    if cancel.load(Ordering::SeqCst) {
        return Outcome::Cancelled;
    }
    if destination.symlink_metadata().is_ok() {
        return Outcome::Collision;
    }
    let mut last: Option<Instant> = None;
    let mut report = |bytes: u64, size: u64| {
        let recent = last.is_some_and(|at| at.elapsed() < Duration::from_millis(150));
        if recent && bytes != size {
            return;
        }
        last = Some(Instant::now());
        progress(if size == 0 {
            1.0
        } else {
            bytes as f64 / size as f64
        });
    };
    match input {
        Input::Local(path) => {
            // Checked first: opening a FIFO would block.
            let Some(size) = fs::metadata(&path).ok().filter(fs::Metadata::is_file) else {
                return Outcome::ReadFailed;
            };
            let Ok(mut file) = File::open(&path) else {
                return Outcome::ReadFailed;
            };
            let mut read = |_, buffer: &mut [u8]| file.read(buffer);
            save(destination, size.len(), &mut read, &mut report, cancel)
        }
        Input::Remote(mut open) => match open(cancel) {
            Ok(mut fetch) => {
                let size = fetch.size();
                let mut read = |at, buffer: &mut [u8]| fetch.read_at(at, buffer);
                save(destination, size, &mut read, &mut report, cancel)
            }
            Err(_) if cancel.load(Ordering::SeqCst) => Outcome::Cancelled,
            Err(_) => Outcome::ReadFailed,
        },
    }
}

pub fn save(
    destination: &Path,
    size: u64,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<usize>,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Outcome {
    let cancelled = || cancel.load(Ordering::SeqCst);
    if cancelled() {
        return Outcome::Cancelled;
    }
    if destination.symlink_metadata().is_ok() {
        return Outcome::Collision;
    }
    let Some(directory) = destination.parent() else {
        return Outcome::WriteFailed;
    };
    let temp = tempfile::Builder::new()
        .prefix(".shellbeat-download-")
        .tempfile_in(directory);
    let Ok(mut temp) = temp else {
        return Outcome::WriteFailed;
    };
    let mut buffer = vec![0; 128 * 1024];
    progress(0, size);
    let mut offset = 0;
    while offset < size {
        if cancelled() {
            return Outcome::Cancelled;
        }
        let wanted = (size - offset).min(buffer.len() as u64) as usize;
        let got = read_at(offset, &mut buffer[..wanted]);
        if cancelled() {
            return Outcome::Cancelled;
        }
        let got = match got {
            Ok(got) if got > 0 && got <= wanted => got,
            _ => return Outcome::ReadFailed,
        };
        if temp.write_all(&buffer[..got]).is_err() {
            return Outcome::WriteFailed;
        }
        offset += got as u64;
        progress(offset, size);
    }
    if temp.as_file().sync_all().is_err() {
        return Outcome::WriteFailed;
    }
    if cancelled() {
        return Outcome::Cancelled;
    }
    // An atomic rename that fails when the name exists, even as a symlink created mid-transfer.
    let Err(failed) = temp.persist_noclobber(destination) else {
        return Outcome::Saved;
    };
    let mut error = failed.error;
    if error.kind() != io::ErrorKind::AlreadyExists {
        // The file system may lack such a rename; the temporary name is removed on drop.
        match fs::hard_link(failed.file.path(), destination) {
            Ok(()) => return Outcome::Saved,
            Err(link) => error = link,
        }
    }
    match error.kind() {
        io::ErrorKind::AlreadyExists => Outcome::Collision,
        _ => Outcome::WriteFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::growing::Failure;
    use crate::stream_cache::RemoteFetch;

    fn names(directory: &Path) -> Vec<String> {
        let entries = fs::read_dir(directory).unwrap();
        entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        original: PathBuf,
        output: PathBuf,
        destination: PathBuf,
        bytes: Vec<u8>,
    }

    const NAME: &str = "Sävel – original.FLAC";

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out");
        fs::create_dir(&output).unwrap();
        let bytes: Vec<u8> = (0..300_003).map(|i| (i * 13 + i / 37) as u8).collect();
        let original = dir.path().join(NAME);
        fs::write(&original, &bytes).unwrap();
        Fixture {
            original,
            destination: output.join(NAME),
            output,
            bytes,
            _dir: dir,
        }
    }

    impl Fixture {
        fn short_read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
            let from = &self.bytes[offset as usize..];
            let length = from.len().min(buffer.len()).min(7919);
            buffer[..length].copy_from_slice(&from[..length]);
            Ok(length)
        }

        fn save(&self, progress: &mut dyn FnMut(u64, u64), cancel: &AtomicBool) -> Outcome {
            let mut read = |at, buffer: &mut [u8]| self.short_read(at, buffer);
            save(&self.destination, 300_003, &mut read, progress, cancel)
        }
    }

    #[test]
    fn copies_a_local_file() {
        let f = fixture();
        let mut fractions = Vec::new();
        let mut run_to = |path: &Path| {
            let input = Input::Local(path.to_owned());
            run(
                input,
                &f.destination,
                &mut |fraction| fractions.push(fraction),
                &AtomicBool::new(false),
            )
        };
        assert_eq!(run_to(&f.output), Outcome::ReadFailed); // a directory
        assert_eq!(run_to(&f.original), Outcome::Saved);
        assert_eq!(run_to(&f.original), Outcome::Collision);
        assert_eq!((fractions[0], *fractions.last().unwrap()), (0.0, 1.0));
        assert!(fs::read(&f.destination).unwrap() == f.bytes);
        assert!(fs::read(&f.original).unwrap() == f.bytes);
    }

    #[test]
    fn copies_a_remote_file() {
        struct Remote(Vec<u8>);
        impl RemoteFetch for Remote {
            fn size(&self) -> u64 {
                self.0.len() as u64
            }
            fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
                (&self.0[offset as usize..]).read(buffer)
            }
            fn run(&mut self, _: &mut dyn FnMut(&[u8]), _: &AtomicBool) -> io::Result<()> {
                Err(io::ErrorKind::Unsupported.into())
            }
        }
        let f = fixture();
        let bytes = f.bytes.clone();
        let cancel = AtomicBool::new(false);
        let refuse = Input::Remote(Box::new(|_| Err(Failure::Connect)));
        let refused = run(refuse, &f.destination, &mut |_| {}, &cancel);
        assert_eq!(refused, Outcome::ReadFailed);
        let abort = Input::Remote(Box::new(|cancel| {
            cancel.store(true, Ordering::SeqCst);
            Err(Failure::Connect)
        }));
        let aborted = run(abort, &f.destination, &mut |_| {}, &cancel);
        assert_eq!(aborted, Outcome::Cancelled);
        let open = Input::Remote(Box::new(move |_| Ok(Box::new(Remote(bytes.clone())))));
        let saved = run(open, &f.destination, &mut |_| {}, &AtomicBool::new(false));
        assert_eq!(saved, Outcome::Saved);
        assert!(fs::read(&f.destination).unwrap() == f.bytes);
    }

    #[test]
    fn publishes_only_complete_files_and_never_replaces() {
        let f = fixture();
        let cancel = AtomicBool::new(false);
        let mut reported = 0;
        let mut early = false;
        let saved = f.save(
            &mut |copied, _| {
                reported = copied;
                early |= f.destination.exists();
            },
            &cancel,
        );
        assert_eq!(saved, Outcome::Saved);
        assert!(reported == 300_003 && !early);
        assert!(fs::read(&f.destination).unwrap() == f.bytes);
        assert_eq!(f.save(&mut |_, _| {}, &cancel), Outcome::Collision);
        assert!(fs::read(&f.destination).unwrap() == f.bytes);
        assert_eq!(names(&f.output), [NAME]);
    }

    #[test]
    fn failures_leave_nothing_behind() {
        let f = fixture();
        let cancel = AtomicBool::new(false);
        for eof in [true, false] {
            let mut read = |at, buffer: &mut [u8]| match at {
                0 => f.short_read(at, buffer),
                _ if eof => Ok(0),
                _ => Err(io::ErrorKind::ConnectionReset.into()),
            };
            let result = save(&f.destination, 300_003, &mut read, &mut |_, _| {}, &cancel);
            assert_eq!(result, Outcome::ReadFailed);
            assert!(names(&f.output).is_empty());
        }
        let mut cancel_midway = |copied, _| {
            if copied > 0 {
                cancel.store(true, Ordering::SeqCst);
            }
        };
        assert_eq!(f.save(&mut cancel_midway, &cancel), Outcome::Cancelled);
        assert!(names(&f.output).is_empty());

        let missing = f.output.join("missing/track.flac");
        let mut read = |at, buffer: &mut [u8]| f.short_read(at, buffer);
        let result = save(
            &missing,
            300_003,
            &mut read,
            &mut |_, _| {},
            &AtomicBool::new(false),
        );
        assert_eq!(result, Outcome::WriteFailed);
    }

    /// Another writer may claim the file name after the initial existence check.
    #[test]
    fn late_collision_keeps_the_other_file() {
        let f = fixture();
        let mut claim = |copied, total| {
            if copied == total {
                fs::write(&f.destination, "other writer").unwrap();
            }
        };
        let result = f.save(&mut claim, &AtomicBool::new(false));
        assert_eq!(result, Outcome::Collision);
        assert_eq!(fs::read(&f.destination).unwrap(), b"other writer");
        assert_eq!(names(&f.output), [NAME]);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_a_collision() {
        let f = fixture();
        std::os::unix::fs::symlink(f.output.join("absent.flac"), &f.destination).unwrap();
        let result = f.save(&mut |_, _| {}, &AtomicBool::new(false));
        assert_eq!(result, Outcome::Collision);
        assert!(f.destination.is_symlink());
    }
}
