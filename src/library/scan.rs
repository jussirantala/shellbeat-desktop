//! The worker that reads the local folders and then the servers, one after another.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::remote::{Access, Cancel};
use super::view::{View, ViewInput};
use crate::database::Database;
use crate::i18n::{tr, tr_args};
use crate::index::is_in_folder;
use crate::model::Track;
use crate::scan_local::{self, canonical_path};
use crate::scan_sftp::{self, ScanError, ScanProgress, ScanSource, SftpScan};
use crate::settings::SourceStatus;
use crate::source_connect::{ConnectError, host_key_problem_text};
use crate::ssh::Status;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

pub(super) struct ScanInput {
    pub database: PathBuf,
    /// Without it the folders are not read, only the servers.
    pub read_folders: bool,
    pub folders: Vec<String>,
    pub disabled_folders: Vec<String>,
    /// The sources to scan.
    pub servers: Vec<String>,
}

pub(super) struct ScanOutput {
    /// The tracks and the folders that cannot be read, `None` when the folders were not read.
    pub local: Option<(Vec<Track>, HashSet<String>)>,
    /// The tracks of each server that was read.
    pub remote: Vec<(String, Vec<Track>)>,
    /// By source id. An `Err` text leaves the older numbers as they are.
    pub statuses: Vec<(String, Result<SourceStatus, String>)>,
}

/// The index as the last run left it.
pub(super) struct Cached {
    pub local: Vec<Track>,
    pub remote: Vec<Track>,
    pub unavailable: HashSet<String>,
}

pub(super) fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |time| time.as_secs() as i64)
}

fn in_any(path: &str, folders: &[String]) -> bool {
    folders.iter().any(|folder| is_in_folder(path, folder))
}

/// Splits the folders into those that can be read now and the rest, such as an unplugged drive.
fn check_folders(folders: &[String]) -> (Vec<String>, Vec<String>) {
    folders.iter().cloned().partition(|folder| {
        canonical_path(Path::new(folder)).as_ref() == Some(folder) && fs::read_dir(folder).is_ok()
    })
}

/// Tracks of folders that can be read now: one that is gone shows nothing until it returns.
pub(super) fn load(database: &Path, folders: &[String], sources: &[String]) -> Cached {
    let (available, unavailable) = check_folders(folders);
    let tracks = Database::open(database).and_then(|database| database.load_tracks());
    let (local, remote): (Vec<_>, Vec<_>) = tracks
        .unwrap_or_default()
        .into_iter()
        .filter(|track| match track.source_id.as_str() {
            "" => in_any(&track.path, &available),
            id => sources.iter().any(|source| source == id),
        })
        .partition(|track| track.source_id.is_empty());
    Cached {
        local,
        remote,
        unavailable: unavailable.into_iter().collect(),
    }
}

/// The cached index with a view of it, ready to show.
pub(super) fn load_view(
    database: &Path,
    folders: &[String],
    sources: &[String],
    mut input: ViewInput,
) -> (ViewInput, View, HashSet<String>) {
    let cached = load(database, folders, sources);
    (input.local, input.remote) = (Arc::new(cached.local), Arc::new(cached.remote));
    let view = View::build(&input);
    (input, view, cached.unavailable)
}

pub(super) fn run(
    input: &ScanInput,
    access: &Access,
    on_progress: &dyn Fn(&str, String),
    cancel: &Cancel,
) -> ScanOutput {
    let mut database = Database::open(&input.database).ok();
    let tracks = database
        .as_ref()
        .and_then(|database| database.load_tracks().ok());
    let mut cached: HashMap<String, HashMap<String, Track>> = HashMap::new();
    for track in tracks.unwrap_or_default() {
        let source = cached.entry(track.source_id.clone()).or_default();
        source.insert(track.path.clone(), track);
    }

    let cached_local = cached.remove("").unwrap_or_default();
    let local = input
        .read_folders
        .then(|| read_folders(input, &cached_local, &mut database, cancel));

    let (mut statuses, mut remote) = (Vec::new(), Vec::new());
    for id in &input.servers {
        if cancel.is_cancelled() {
            break;
        }
        let cached = cached.entry(id.clone()).or_default();
        let last = Cell::new(None::<Instant>);
        let progress = |text: String| {
            if last
                .get()
                .is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL)
            {
                last.set(Some(Instant::now()));
                on_progress(id, text);
            }
        };
        progress(tr("Connecting…").to_owned());
        let result = scan_server(id, access, cached, &progress, cancel);
        if !access.is_enabled(id) {
            continue; // switched off meanwhile: not an error
        }
        statuses.push((
            id.clone(),
            result.and_then(|scan| {
                if let Some(database) = &mut database {
                    let _ = database.replace_source_tracks(id, &scan.tracks);
                }
                let status = SourceStatus {
                    error: scan.error.as_ref().map(error_text).unwrap_or_default(),
                    mode: mode_number(scan.mode),
                    tracks: scan.tracks.len(),
                    time: now(),
                    tag_bytes: scan.tag_bytes_read,
                };
                let lost = scan.error == Some(ScanError::ConnectionLost);
                remote.push((id.clone(), scan.tracks));
                if lost { Err(status.error) } else { Ok(status) }
            }),
        ));
    }
    ScanOutput {
        local,
        remote,
        statuses,
    }
}

fn read_folders(
    input: &ScanInput,
    cached_local: &HashMap<String, Track>,
    database: &mut Option<Database>,
    cancel: &Cancel,
) -> (Vec<Track>, HashSet<String>) {
    let is_enabled = |folder: &&String| !input.disabled_folders.contains(folder);
    let enabled: Vec<String> = input.folders.iter().filter(is_enabled).cloned().collect();
    let (available, _) = check_folders(&enabled);
    let mut local = scan_local::scan(&available, cached_local, &cancel.flag).tracks;
    // Rows of folders that are off or unavailable stay. Files that are gone and folders that were removed are forgotten.
    let kept = cached_local
        .values()
        .filter(|t| in_any(&t.path, &input.folders) && !in_any(&t.path, &available));
    if let Some(database) = database
        && !cancel.is_cancelled()
    {
        let mut rows = local.clone();
        rows.extend(kept.clone().cloned());
        let unchanged = rows.len() == cached_local.len()
            && rows.iter().all(|t| cached_local.get(&t.path) == Some(t));
        if !unchanged {
            // The cache is a convenience: a failed write only means reading the files again.
            let _ = database.replace_source_tracks("", &rows);
        }
    }
    local.extend(
        kept.filter(|t| in_any(&t.path, &input.disabled_folders))
            .cloned(),
    );
    local.sort_by(|a, b| a.path.cmp(&b.path));
    let unavailable = check_folders(&input.folders).1;
    (local, unavailable.into_iter().collect())
}

fn scan_server(
    id: &str,
    access: &Access,
    cached: &HashMap<String, Track>,
    progress: &dyn Fn(String),
    cancel: &Cancel,
) -> Result<SftpScan, String> {
    let connected = access.connect(id, &cancel.flag);
    let mut client = connected
        .map_err(|error| connect_error_text(&error))?
        .client;
    cancel.watch(&client);
    let Some(Ok((source, context))) = access.context(id) else {
        return Err(tr("Cancelled").to_owned());
    };
    let report = |step| progress(progress_text(step));
    let result = scan_sftp::scan(
        &mut client,
        &source,
        &context,
        cached,
        &report,
        &cancel.flag,
    );
    result.map_err(|error| error_text(&error))
}

fn connect_error_text(error: &ConnectError) -> String {
    match error.error.status {
        Status::HostKeyUnknown | Status::HostKeyMismatch => {
            tr(host_key_problem_text(error)).to_owned()
        }
        _ if error.error.message == "Cancelled" => tr("Cancelled").to_owned(),
        _ => tr_args("Connection failed: %1", &[tr(&error.error.message)]),
    }
}

fn error_text(error: &ScanError) -> String {
    match error {
        ScanError::Cancelled => tr("Cancelled").to_owned(),
        ScanError::CannotOpenSftp(cause) => tr_args("Cannot open SFTP: %1", &[cause]),
        ScanError::CannotListRoot(cause) => tr_args("Cannot list the music folder: %1", &[cause]),
        ScanError::ConnectionLost => tr("Connection lost during server scan").to_owned(),
        ScanError::FilesUnreadable(count) => {
            tr_args("%1 files could not be read", &[&count.to_string()])
        }
    }
}

fn progress_text(progress: ScanProgress) -> String {
    let (text, a, b) = match progress {
        ScanProgress::Listing { folders, files } => {
            ("Listing folders (%1), %2 music files", folders, files)
        }
        ScanProgress::Server { done, total } => ("Server scan: %1 of %2 files", done, total),
        ScanProgress::Sftp { done, total } => ("SFTP fallback: %1 of %2 files", done, total),
    };
    tr_args(text, &[&a.to_string(), &b.to_string()])
}

/// The number kept in the settings; 0 means never scanned.
fn mode_number(mode: ScanSource) -> u8 {
    match mode {
        ScanSource::Cached => 1,
        ScanSource::Server => 2,
        ScanSource::Sftp => 3,
        ScanSource::Mixed => 4,
    }
}

pub(super) fn mode_label(mode: u8) -> &'static str {
    match mode {
        1 => tr("No changes since last scan"),
        2 => tr("Server scan (ffprobe)"),
        3 => tr("SFTP fallback (partial reads)"),
        4 => tr("Server scan + SFTP fallback"),
        _ => "",
    }
}
