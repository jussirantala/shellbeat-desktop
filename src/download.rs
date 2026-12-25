//! Saves a copy of a track. The file appears under its name only when it is complete, and nothing is ever replaced.

use crate::stream_cache::Opener;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tempfile::NamedTempFile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Saved,
    Cancelled,
    Collision,
    ReadFailed,
    ConvertFailed,
    WriteFailed,
}

pub enum Input {
    Local(PathBuf),
    Remote(Opener),
    Converted {
        convert: Convert,
        /// The estimated size in bytes, 0 when unknown.
        expected: u64,
    },
}

/// Runs the conversion on the server, with the embedded cover or without it: hands over the output and returns the exit
/// status (-1 when it did not end by itself), or `None` without a connection. Setting the flag ends it.
pub type Convert = Box<dyn FnMut(bool, &mut dyn FnMut(&[u8]), &AtomicBool) -> Option<i32> + Send>;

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
        Input::Converted {
            mut convert,
            expected,
        } => save_converted(destination, expected, &mut convert, &mut report, cancel),
    }
}

pub fn save(
    destination: &Path,
    size: u64,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<usize>,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Outcome {
    publish(destination, cancel, |temp| {
        let mut buffer = vec![0; 128 * 1024];
        progress(0, size);
        let mut offset = 0;
        while offset < size {
            if cancel.load(Ordering::SeqCst) {
                return Outcome::Cancelled;
            }
            let wanted = (size - offset).min(buffer.len() as u64) as usize;
            let got = read_at(offset, &mut buffer[..wanted]);
            if cancel.load(Ordering::SeqCst) {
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
        Outcome::Saved
    })
}

/// Saves what the server makes of a track. `expected` is the estimated size, 0 when unknown.
fn save_converted(
    destination: &Path,
    expected: u64,
    convert: &mut Convert,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Outcome {
    let mut attempt = |cover| {
        let mut no_output = false;
        let outcome = publish(destination, cancel, |temp| {
            let (mut written, mut failed) = (0, false);
            let stop = AtomicBool::new(false);
            let mut on_chunk = |chunk: &[u8]| {
                failed = failed || temp.write_all(chunk).is_err();
                if failed || cancel.load(Ordering::SeqCst) {
                    return stop.store(true, Ordering::SeqCst);
                }
                written += chunk.len() as u64;
                if expected > 0 {
                    // Only an estimate: the end is reached when the file is saved.
                    progress(written, expected.max(written + 1));
                }
            };
            let status = convert(cover, &mut on_chunk, &stop);
            if cancel.load(Ordering::SeqCst) {
                return Outcome::Cancelled;
            }
            if failed {
                return Outcome::WriteFailed;
            }
            match status {
                Some(0) if written > 0 => {
                    fix_id3_size(temp);
                    Outcome::Saved
                }
                Some(status) => {
                    no_output = status > 0 && written == 0;
                    Outcome::ConvertFailed
                }
                None => Outcome::ReadFailed,
            }
        });
        (outcome, no_output)
    };
    match attempt(true) {
        // A cover that cannot be copied into an MP3 makes ffmpeg fail before any output.
        (Outcome::ConvertFailed, true) => attempt(false).0,
        (outcome, _) => outcome,
    }
}

/// `produce` fills a temporary file, which gets its name only when that returns [`Outcome::Saved`].
fn publish(
    destination: &Path,
    cancel: &AtomicBool,
    produce: impl FnOnce(&mut NamedTempFile) -> Outcome,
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
    let produced = produce(&mut temp);
    if produced != Outcome::Saved {
        return produced;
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

/// ffmpeg cannot go back on a pipe, so the ID3 header of its MP3 says that the tag is empty and players skip it. Writes
/// the real size; a file that does not look exactly like that stays as it is.
fn fix_id3_size(file: &mut (impl Read + Write + Seek)) {
    if let Some(size) = unsized_id3_length(file)
        && file.seek(SeekFrom::Start(6)).is_ok()
    {
        // A failure here leaves a file that plays, only without tags.
        let _ = file.write_all(&[21, 14, 7, 0].map(|shift| (size >> shift) as u8 & 0x7f));
    }
}

/// The length of an ID3v2.3 or 2.4 tag whose header says 0, without the header: up to the first MPEG frame.
fn unsized_id3_length(file: &mut (impl Read + Seek)) -> Option<u64> {
    let is_audio = |bytes: &[u8]| bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0;
    let mut header = [0; 10];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut header).ok()?;
    let [b'I', b'D', b'3', version @ (3 | 4), _, 0, 0, 0, 0, 0] = header else {
        return None;
    };
    let mut position = 10;
    loop {
        let mut frame = [0; 10];
        file.seek(SeekFrom::Start(position)).ok()?;
        file.read_exact(&mut frame).ok()?;
        if is_audio(&frame) {
            break;
        }
        if frame[0] == 0 {
            file.seek(SeekFrom::Start(position)).ok()?;
            let bytes = BufReader::new(&mut *file).bytes();
            position += bytes.take_while(|byte| matches!(byte, Ok(0))).count() as u64;
            file.seek(SeekFrom::Start(position)).ok()?;
            file.read_exact(&mut frame[..2]).ok()?;
            if !is_audio(&frame) {
                return None;
            }
            break;
        }
        let (id, size) = (&frame[..4], &frame[4..8]);
        let known = |c: &u8| c.is_ascii_uppercase() || c.is_ascii_digit();
        if !id.iter().all(known) || (version == 4 && size.iter().any(|b| *b > 0x7f)) {
            return None;
        }
        let bits = if version == 4 { 7 } else { 8 };
        position += 10
            + size
                .iter()
                .fold(0, |size, b| (size << bits) | u64::from(*b));
    }
    Some(position - 10).filter(|size| *size < 1 << 28)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::growing::Failure;
    use crate::stream_cache::RemoteFetch;
    use std::sync::Arc;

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

    /// A server's answer: the output in chunks, then the exit status.
    fn convert_to(
        f: &Fixture,
        mut answer: impl FnMut(bool) -> (Vec<u8>, Option<i32>) + Send + 'static,
    ) -> Outcome {
        let convert: Convert = Box::new(move |cover, on_chunk, _| {
            let (output, status) = answer(cover);
            output.chunks(4096).for_each(on_chunk);
            status
        });
        let input = Input::Converted {
            convert,
            expected: 1000,
        };
        let mut progress = |done| assert!(done < 1.0, "only an estimate");
        run(
            input,
            &f.destination,
            &mut progress,
            &AtomicBool::new(false),
        )
    }

    #[test]
    fn a_conversion_is_saved_only_when_complete() {
        let f = fixture();
        let bytes = f.bytes.clone();
        for (status, outcome) in [
            (Some(1), Outcome::ConvertFailed),
            (Some(-1), Outcome::ConvertFailed),
            (None, Outcome::ReadFailed),
        ] {
            let bytes = bytes.clone();
            let answer = move |cover| {
                assert!(cover, "a cover is no reason to fail after some output");
                (bytes.clone(), status)
            };
            assert_eq!(convert_to(&f, answer), outcome);
        }
        assert_eq!(
            convert_to(&f, |_| (Vec::new(), Some(0))),
            Outcome::ConvertFailed
        );
        assert!(names(&f.output).is_empty());

        // The cover made ffmpeg fail; the second run goes without it.
        let output = bytes.clone();
        let answer = move |cover| match cover {
            true => (Vec::new(), Some(234)),
            false => (output.clone(), Some(0)),
        };
        assert_eq!(convert_to(&f, answer), Outcome::Saved);
        assert!(fs::read(&f.destination).unwrap() == bytes);
        assert_eq!(convert_to(&f, |_| panic!("not asked")), Outcome::Collision);
    }

    #[test]
    fn a_cancelled_conversion_stops_the_server_and_leaves_nothing() {
        let f = fixture();
        let cancel = Arc::new(AtomicBool::new(false));
        let for_server = cancel.clone();
        let convert: Convert = Box::new(move |_, on_chunk, stop| {
            on_chunk(b"some");
            assert!(!stop.load(Ordering::SeqCst));
            for_server.store(true, Ordering::SeqCst);
            on_chunk(b"more");
            assert!(stop.load(Ordering::SeqCst));
            None
        });
        let input = Input::Converted {
            convert,
            expected: 0,
        };
        let outcome = run(input, &f.destination, &mut |_| {}, &cancel);
        assert_eq!(outcome, Outcome::Cancelled);
        assert!(names(&f.output).is_empty());
    }

    const AUDIO: &[u8] = b"\xff\xfb\x90\x00UUUUUUUUUUUU";

    fn id3_frame(id: &str, size: u32, version: u8) -> Vec<u8> {
        let bits = if version == 4 { 7 } else { 8 };
        let mask = (1 << bits) - 1;
        let size_bytes = [3, 2, 1, 0].map(|i| (size >> (i * bits) & mask) as u8);
        let content = vec![b'x'; size as usize];
        [id.as_bytes(), &size_bytes, &[0, 0], &content].concat()
    }

    fn id3_file(version: u8, frames: &[u8], padding: usize, audio: &[u8]) -> Vec<u8> {
        let header = [b'I', b'D', b'3', version, 0, 0, 0, 0, 0, 0];
        [&header, frames, &vec![0; padding], audio].concat()
    }

    fn fixed(file: &[u8]) -> Vec<u8> {
        let mut file = io::Cursor::new(file.to_vec());
        fix_id3_size(&mut file);
        file.into_inner()
    }

    #[test]
    fn the_tag_of_a_converted_file_gets_its_size() {
        for version in [3, 4] {
            // 130 and 20000 differ between the plain and the 7-bit sizes.
            let frames: Vec<u8> = [("TIT2", 11), ("TPE1", 130), ("APIC", 20_000)]
                .iter()
                .flat_map(|(id, size)| id3_frame(id, *size, version))
                .collect();
            for padding in [0, 1, 5000] {
                let file = id3_file(version, &frames, padding, AUDIO);
                let result = fixed(&file);
                let size = result[6..10]
                    .iter()
                    .fold(0, |size, b| (size << 7) | usize::from(*b));
                assert_eq!(size, frames.len() + padding);
                assert!(result[..6] == file[..6] && result[10..] == file[10..]);
                assert!(fixed(&result) == result);
            }
        }
    }

    #[test]
    fn other_files_stay_as_they_are() {
        let frames = id3_frame("TIT2", 11, 3);
        let good = id3_file(3, &frames, 0, AUDIO);
        let with = |at: usize, byte| {
            let mut file = good.clone();
            file[at] = byte;
            file
        };
        for file in [
            Vec::new(),
            b"ID3".to_vec(),
            b"RIFF....WAVEfmt ".to_vec(),
            id3_file(2, &frames, 0, AUDIO),
            id3_file(5, &frames, 0, AUDIO),
            id3_file(3, &frames, 0, &[b'a'; 40]),
            id3_file(3, &frames, 3, b"\xff\x00\x90\x00"),
            id3_file(3, &frames, 40, b""),
            id3_file(3, &frames, 0, b""),
            id3_file(4, b"TIT2\0\0\0\x81\0\0abc", 0, AUDIO),
            with(5, 0x40),  // an extended header
            with(9, 5),     // a size already
            with(10, b't'), // no frame id
            with(15, 0xff), // a frame larger than the file
        ] {
            assert!(fixed(&file) == file, "{file:?}");
        }
    }

    /// The command that a server gets, with real files; skipped when ffmpeg or its encoders are missing.
    #[cfg(unix)]
    #[test]
    fn real_conversions_keep_tags_and_cover() {
        use crate::tags::{embedded_picture, read_local_track};
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let shell = |command: &str| {
            let output = Command::new("/bin/sh").args(["-c", command]).output();
            output.unwrap()
        };
        let folder = dir.path().to_str().unwrap();
        let sine = "ffmpeg -v error -f lavfi -i sine=duration=3";
        let make_image = "ffmpeg -v error -f lavfi -i color=red:size=64x64 -frames:v 1";
        shell(&format!("{make_image} {folder}/red.png"));
        let picture = format!("-i {folder}/red.png -map 0:a -map 1:v");
        let tags = "-metadata title=Söng -metadata artist=AC/DC -metadata album=Loud";
        for (name, options) in [
            (
                "it's.flac",
                format!("{picture} -c:v png -disposition:v attached_pic"),
            ),
            ("b.opus", "-c:a libopus".to_owned()),
        ] {
            let original = format!("{folder}/{name}");
            let quoted = crate::transcode::shell_quote(&original);
            if !shell(&format!("{sine} {options} {tags} {quoted}"))
                .status
                .success()
            {
                eprintln!("skipped: ffmpeg cannot make {name}");
                continue;
            }
            let destination = dir.path().join(format!("{name}.mp3"));
            let convert: Convert = Box::new(move |cover, on_chunk, _| {
                let command = crate::transcode::ffmpeg_mp3_command(&original, 192, cover)?;
                let output = shell(&command);
                on_chunk(&output.stdout);
                output.status.code()
            });
            let input = Input::Converted {
                convert,
                expected: 72_000,
            };
            let outcome = run(input, &destination, &mut |_| {}, &AtomicBool::new(false));
            assert_eq!(outcome, Outcome::Saved, "{name}");
            let track = read_local_track(destination.to_str().unwrap());
            assert_eq!(
                (
                    track.title.as_str(),
                    track.artist.as_str(),
                    track.album.as_str()
                ),
                ("Söng", "AC/DC", "Loud"),
                "{name}"
            );
            assert_eq!(
                (track.duration_secs, track.bitrate / 1000),
                (3, 192),
                "{name}"
            );
            let mut file = File::open(&destination).unwrap();
            let cover = embedded_picture(&mut file, "x.mp3");
            assert_eq!(cover.is_some(), name.ends_with("flac"), "{name}");
        }
    }
}
