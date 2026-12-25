//! The library as the user interface sees it. It lives on the UI thread and never blocks it: scans, indexing, network and
//! file work run on worker threads that report back over a channel and call `wake`; [`Library::poll`] applies what they
//! found and tells what changed.
//!
//! Lists are cheap to read every frame: they are shared vectors that are computed once per index and filter text.

mod cover_pool;
mod files;
mod player;
mod playlists;
mod remote;
mod scan;
mod sources;
#[cfg(test)]
mod tests;
mod view;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::RgbImage;

use crate::covers::{CoverRequest, Covers};
use crate::i18n::{self, Language};
use crate::index::is_in_folder;
use crate::lyrics::LyricsResult;
use crate::model::{Track, TrackRef};
use crate::playlists::PlaylistStore;
use crate::scan_local::canonical_path;
use crate::settings::{QualityMode, Secrets, Settings, SourceStatus};
use crate::source_connect::{AddressPreference, NetworkWatcher, PreferenceEvent};
use crate::stream_cache::StreamCache;
use crate::transcode::Codec;
use cover_pool::{CoverPool, CoverResult};
pub use files::{Download, DownloadFormats, DownloadState, download_name};
pub use playlists::{PlaylistEntryRow, PlaylistRow};
use remote::{Access, Cancel, Files};
use scan::{ScanInput, ScanOutput};
use sources::Encoder;
pub use sources::{AlternativeResult, EncoderState, FolderRow, ServerRow, SourceDraft, TestResult};
pub use view::{AlbumRow, ArtistRow, TrackRow, unique_items};
use view::{View, ViewInput};

const SHUTDOWN: Duration = Duration::from_secs(5);
const NETWORK_CHECK: Duration = Duration::from_secs(5);
/// A volume slider changes many times a second.
const VOLUME_SAVE_DELAY: Duration = Duration::from_secs(1);
/// Lists kept per kind, for example one per filter text.
const MAX_CACHED_LISTS: usize = 32;

pub struct LibraryConfig {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub secrets: Arc<dyn Secrets>,
    /// Called from any thread when [`Library::poll`] has something new.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// What changed. Lists and states are read again from the library. The events the player needs are marked.
#[derive(Debug, Clone, PartialEq)]
pub enum LibraryEvent {
    /// A scan or the indexing after it started or ended: `Player::scan_changed`.
    ScanChanged,
    /// Sources or folders were added, removed, edited or switched, or their state changed: `Player::sources_changed`.
    SourcesChanged,
    /// New progress text of a server scan.
    SourceProgress,
    /// The source now uses its other address: `Player::source_address_changed`.
    SourceAddressChanged(String),
    /// New tracks, artists and albums.
    LibraryChanged,
    /// `Player::encoder_changed`.
    EncoderChanged(String),
    DownloadChanged,
    TestFinished(Box<TestResult>),
    PlaylistsChanged,
    LyricsReady {
        source: String,
        path: String,
        result: LyricsResult,
    },
    /// [`Library::take_covers`] has something.
    CoversReady,
    /// Albums without a cover may have one now: forget the "no cover" answers.
    RetryMissingCovers,
    /// Changes will be lost at exit.
    SettingsNotSaved,
}

/// Reports of the workers; `None` when one panicked.
enum Message {
    Loaded(Option<Box<(ViewInput, View, HashSet<String>)>>, u64),
    Progress(String, String),
    Scanned(Option<ScanOutput>),
    Indexed(Option<Box<View>>, u64),
    EncoderChecked(String, Codec, Instant, Option<EncoderState>),
    Tested(Option<Box<TestResult>>),
    DownloadProgress(f64),
    Downloaded(Option<crate::download::Outcome>),
    Lyrics(String, String, Option<LyricsResult>),
    Cover(CoverResult),
    Preference(PreferenceEvent),
    /// Something ended that nobody waits for.
    Done,
}

#[derive(Clone)]
struct Reporter {
    sender: mpsc::Sender<Message>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Reporter {
    fn send(&self, message: Message) {
        let _ = self.sender.send(message);
        (self.wake)();
    }
}

struct Job {
    thread: JoinHandle<()>,
    cancel: Arc<Cancel>,
    /// Writes something the user would miss, so quitting waits for it.
    awaited: bool,
}

/// What a scan reads. The rest of the library stays as it is.
#[derive(Default)]
struct ScanRequest {
    folders: bool,
    servers: Vec<String>,
}

type Lists<T> = HashMap<String, Arc<Vec<T>>>;

/// Lists that were asked for since they last changed.
#[derive(Default)]
struct Cache {
    artists: Lists<ArtistRow>,
    albums: Lists<AlbumRow>,
    artist_albums: Lists<AlbumRow>,
    tracks: Lists<TrackRow>,
    entries: Lists<PlaylistEntryRow>,
    playlists: Lists<PlaylistRow>,
    servers: Lists<ServerRow>,
    folders: Lists<FolderRow>,
}

fn cached<T>(lists: &mut Lists<T>, key: &str, make: impl FnOnce() -> Vec<T>) -> Arc<Vec<T>> {
    if let Some(list) = lists.get(key) {
        return list.clone();
    }
    if lists.len() >= MAX_CACHED_LISTS {
        lists.clear();
    }
    let list = Arc::new(make());
    lists.insert(key.to_owned(), list.clone());
    list
}

pub struct Library {
    data_dir: PathBuf,
    cache_dir: PathBuf,
    secrets: Arc<dyn Secrets>,
    settings: Settings,
    save_failed: bool,
    volume_changed: Option<Instant>,

    reporter: Reporter,
    inbox: mpsc::Receiver<Message>,
    events: Vec<LibraryEvent>,
    jobs: Vec<Job>,
    /// Dropping it ends the network watcher.
    _network_watcher: mpsc::Sender<()>,
    access: Arc<Access>,

    /// Everything known, also of sources that are off.
    local: Arc<Vec<Track>>,
    remote: Arc<Vec<Track>>,
    unavailable: HashSet<String>,
    view: View,
    cache: RefCell<Cache>,

    /// The cached index is being read after the start.
    loading: bool,
    scanning: bool,
    /// The index of a finished scan is being built.
    finishing: bool,
    indexing: bool,
    /// Changes with everything the view depends on; a view of an older revision is thrown away.
    revision: u64,
    /// The servers of the running scan.
    scanned_servers: Vec<String>,
    progress: HashMap<String, String>,
    /// Removals the user confirmed during a scan, and what a switch asked to scan.
    pending_folders: Vec<String>,
    pending_sources: Vec<String>,
    pending_scan: ScanRequest,

    playlists: Option<PlaylistStore>,
    encoders: HashMap<(String, Codec), Encoder>,
    /// Sources for which the user accepted the original quality, for this session.
    originals_allowed: HashSet<String>,
    testing: bool,
    download: Option<Download>,
    stream: StreamCache,
    stream_sessions: Arc<Cancel>,
    covers: Arc<CoverPool>,
    ready_covers: Vec<CoverResult>,
}

impl Library {
    /// Reads the settings, then loads the cached index and scans the local folders in the background. Servers are never
    /// contacted before the user asks for it. An error means that the settings exist but cannot be read.
    pub fn open(config: LibraryConfig) -> io::Result<Self> {
        let settings = Settings::load(&config.data_dir)?;
        i18n::set_language(settings.language);
        settings.remove_orphan_keys(&config.data_dir);
        let (sender, inbox) = mpsc::channel();
        let reporter = Reporter {
            sender,
            wake: config.wake,
        };
        let alternatives = settings.address_preference.iter();
        let saved = alternatives
            .filter(|(_, alternative)| **alternative)
            .map(|(id, _)| id.clone())
            .collect();
        let for_events = reporter.clone();
        let preference = Arc::new(AddressPreference::new(saved, move |event| {
            for_events.send(Message::Preference(event));
        }));
        let access = Arc::new(Access::new(
            config.data_dir.clone(),
            config.secrets.clone(),
            preference.clone(),
        ));
        access.update(&settings);
        let (network_watcher, stopped) = mpsc::channel::<()>();
        thread::spawn(move || {
            let mut watcher = NetworkWatcher::new();
            while stopped.recv_timeout(NETWORK_CHECK) == Err(mpsc::RecvTimeoutError::Timeout) {
                watcher.check(&preference);
            }
        });
        let for_covers = reporter.clone();
        let cancel = Arc::<Cancel>::default();
        let covers = CoverPool::start(
            Covers::new(&config.cache_dir),
            Files::new(access.clone(), cancel.clone()),
            settings.online_covers,
            Box::new(crate::online::fetch_online_cover),
            cancel,
            move |result| for_covers.send(Message::Cover(result)),
        );
        let mut library = Self {
            playlists: PlaylistStore::open(&database_path(&config.data_dir)).ok(),
            stream: StreamCache::new(&config.cache_dir.join("stream")),
            data_dir: config.data_dir,
            cache_dir: config.cache_dir,
            secrets: config.secrets,
            settings,
            save_failed: false,
            volume_changed: None,
            reporter,
            inbox,
            events: Vec::new(),
            jobs: Vec::new(),
            _network_watcher: network_watcher,
            access,
            local: Arc::default(),
            remote: Arc::default(),
            unavailable: HashSet::new(),
            view: View::default(),
            cache: RefCell::default(),
            loading: true,
            scanning: false,
            finishing: false,
            indexing: false,
            revision: 0,
            scanned_servers: Vec::new(),
            progress: HashMap::new(),
            pending_folders: Vec::new(),
            pending_sources: Vec::new(),
            pending_scan: ScanRequest::default(),
            encoders: HashMap::new(),
            originals_allowed: HashSet::new(),
            testing: false,
            download: None,
            stream_sessions: Arc::default(),
            covers,
            ready_covers: Vec::new(),
        };
        let (database, folders) = (library.database(), library.settings.folders.clone());
        let (sources, input) = (library.source_ids(), library.view_input());
        library.spawn(
            false,
            move |_| Box::new(scan::load_view(&database, &folders, &sources, input)),
            |loaded| Message::Loaded(loaded, 0),
        );
        Ok(library)
    }

    /// Applies what the workers reported and returns what changed since the last call. Call it once per frame.
    pub fn poll(&mut self) -> Vec<LibraryEvent> {
        while let Ok(message) = self.inbox.try_recv() {
            self.apply(message);
        }
        if self
            .volume_changed
            .is_some_and(|at| at.elapsed() >= VOLUME_SAVE_DELAY)
        {
            self.save_settings();
        }
        std::mem::take(&mut self.events)
    }

    /// Cancels the workers, deletes the stream file and saves the settings. Call `Player::save_now` before.
    pub fn shutdown(&mut self) {
        let deadline = Instant::now() + SHUTDOWN;
        for job in &self.jobs {
            job.cancel.cancel();
        }
        self.covers.stop();
        self.stream.shutdown();
        self.stream_sessions.abort_sessions();
        if self.volume_changed.is_some() {
            self.save_settings();
        }
        self.jobs.retain(|job| job.awaited);
        while !self.jobs.is_empty() && Instant::now() < deadline {
            self.jobs.retain(|job| !job.thread.is_finished());
            thread::sleep(Duration::from_millis(5));
        }
        // A thread that is stuck in the network is left to die with the process.
        self.jobs.clear();
        self.stream
            .wait_for_jobs(deadline.saturating_duration_since(Instant::now()));
    }

    // ---- state

    /// A scan, or the indexing after it, is running. Sources cannot be added or edited then.
    pub fn scanning(&self) -> bool {
        self.loading || self.scanning || self.finishing
    }

    /// The scan is done and its index is being built ("Updating library…").
    pub fn indexing_scan(&self) -> bool {
        self.finishing
    }

    pub fn track_count(&self) -> usize {
        self.view.tracks.len()
    }

    pub fn duplicates_hidden(&self) -> usize {
        self.view.enabled_tracks - self.view.tracks.len()
    }

    pub fn source_count(&self) -> usize {
        self.settings.folders.len() + self.settings.sources.len()
    }

    /// Sources that are switched on.
    pub fn active_source_count(&self) -> usize {
        self.enabled_folders().count() + self.settings.sources.iter().filter(|s| s.enabled).count()
    }

    /// Switched-on folders that could not be read.
    pub fn unavailable_folders(&self) -> usize {
        self.enabled_folders()
            .filter(|path| self.unavailable.contains(*path))
            .count()
    }

    // ---- lists

    /// All artists, or those with a track whose title, artist or album contains the filter.
    pub fn artists(&self, filter: &str) -> Arc<Vec<ArtistRow>> {
        match filter.trim() {
            "" => self.view.artists.clone(),
            filter => cached(&mut self.cache.borrow_mut().artists, filter, || {
                self.view.filtered_artists(filter)
            }),
        }
    }

    pub fn albums(&self, filter: &str) -> Arc<Vec<AlbumRow>> {
        match filter.trim() {
            "" => self.view.albums.clone(),
            filter => cached(&mut self.cache.borrow_mut().albums, filter, || {
                self.view.filtered_albums(filter)
            }),
        }
    }

    /// Albums with tracks by the artist, given by its row id or by name.
    pub fn artist_albums(&self, artist: &str) -> Arc<Vec<AlbumRow>> {
        cached(&mut self.cache.borrow_mut().artist_albums, artist, || {
            self.view.artist_albums(artist)
        })
    }

    pub fn artist_label(&self, artist: &str) -> String {
        let groups = self.view.index.artists();
        let label = groups.resolve(artist).map_or("", |id| groups.label(id));
        view::or_unknown(label, "Unknown artist")
    }

    /// `None` when the album is gone.
    pub fn album(&self, key: &str) -> Option<&AlbumRow> {
        self.view.album(key)
    }

    pub fn tracks(&self, album_key: &str) -> Arc<Vec<TrackRow>> {
        cached(&mut self.cache.borrow_mut().tracks, album_key, || {
            self.view.album_tracks(album_key)
        })
    }

    pub fn album_items(&self, album_key: &str) -> Vec<TrackRef> {
        self.view.items(self.view.index.rows(album_key))
    }

    /// The artist's own tracks, album by album.
    pub fn artist_items(&self, artist: &str) -> Vec<TrackRef> {
        self.view.items(&self.view.index.rows_for_artist(artist))
    }

    /// Every track, for "Shuffle all".
    pub fn all_items(&self) -> Vec<TrackRef> {
        self.view.tracks.iter().map(view::track_ref).collect()
    }

    // ---- covers

    /// Asks for a cover; the answer arrives through [`Self::take_covers`]. The latest requests are served first and old
    /// ones are dropped, so call this every frame for each visible cover that has no answer yet.
    pub fn request_cover(&self, request: &Arc<CoverRequest>) {
        self.covers.request(request);
    }

    /// Covers that were loaded since the last call, `None` for an album without one.
    pub fn take_covers(&mut self) -> Vec<(Arc<CoverRequest>, Option<RgbImage>)> {
        std::mem::take(&mut self.ready_covers)
    }

    pub fn cover_for_track(&self, source: &str, path: &str) -> Option<Arc<CoverRequest>> {
        let row = self.view.row_of(source, path)?;
        let album = self.view.album(self.view.index.key_for_row(row))?;
        Some(album.cover.clone())
    }

    /// The image file of a cover that was loaded before, for the system media controls. Looks at the disk.
    pub fn cover_file(&self, request: &CoverRequest) -> Option<PathBuf> {
        self.covers.covers.cached_file(request)
    }

    // ---- settings

    /// Read-only; every change goes through a method.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Applies to the next track that is loaded.
    pub fn set_quality_mode(&mut self, mode: QualityMode) {
        self.change_setting(|settings| settings.quality_mode = mode);
    }

    /// 0 (64 kbps) to 4 (320 kbps); anything else is ignored.
    pub fn set_quality_preset(&mut self, preset: u8) {
        if preset <= 4 {
            self.change_setting(|settings| settings.quality_preset = preset);
        }
    }

    pub fn set_hide_duplicates(&mut self, hide: bool) {
        if self.change_setting(|settings| settings.hide_duplicates = hide) {
            self.update_index();
        }
    }

    pub fn set_now_playing_lyrics(&mut self, show: bool) {
        self.change_setting(|settings| settings.now_playing_lyrics = show);
    }

    pub fn set_online_covers(&mut self, on: bool) {
        if self.change_setting(|settings| settings.online_covers = on) {
            self.covers.online.store(on, Ordering::Relaxed);
            self.emit(LibraryEvent::RetryMissingCovers);
        }
    }

    pub fn set_online_lyrics(&mut self, on: bool) {
        self.change_setting(|settings| settings.online_lyrics = on);
    }

    pub fn set_online_tabs(&mut self, on: bool) {
        self.change_setting(|settings| settings.online_tabs = on);
    }

    pub fn set_language(&mut self, language: Language) {
        if self.change_setting(|settings| settings.language = language) {
            i18n::set_language(language);
            self.update_index(); // the rows hold texts such as "Unknown artist"
            self.emit(LibraryEvent::SourcesChanged);
        }
    }

    /// Remembers the player's volume.
    pub fn set_volume(&mut self, volume: f32) {
        if volume.is_finite() && volume != self.settings.volume {
            self.settings.volume = volume.clamp(0.0, 1.0);
            self.volume_changed = Some(Instant::now());
        }
    }

    fn change_setting(&mut self, change: impl FnOnce(&mut Settings)) -> bool {
        let before = self.settings.clone();
        change(&mut self.settings);
        let changed = self.settings != before;
        if changed {
            self.save_settings();
        }
        changed
    }

    /// Stores the settings and tells the workers about them.
    fn save_settings(&mut self) {
        self.volume_changed = None;
        self.access.update(&self.settings);
        let result = self.settings.save(&self.data_dir);
        self.report_save(result);
    }

    fn report_save(&mut self, result: io::Result<()>) {
        let failed = result.is_err();
        if failed && !self.save_failed {
            self.emit(LibraryEvent::SettingsNotSaved);
        }
        self.save_failed = failed;
    }

    // ---- folders

    /// Adds a folder and scans. False when it cannot be read or a scan is running.
    pub fn add_folder(&mut self, path: &Path) -> bool {
        if self.scanning() || std::fs::read_dir(path).is_err() {
            return false;
        }
        let Some(folder) = canonical_path(path) else {
            return false;
        };
        if !self.settings.folders.contains(&folder) {
            self.settings.folders.push(folder);
            self.save_settings();
            self.emit(LibraryEvent::SourcesChanged);
        }
        self.rescan();
        true
    }

    /// During a scan the folder is removed when the scan ends.
    pub fn remove_folder(&mut self, path: &str) {
        if !self.settings.folders.iter().any(|folder| folder == path) {
            return;
        }
        if self.scanning() {
            if !self.pending_folders.iter().any(|folder| folder == path) {
                self.pending_folders.push(path.to_owned());
            }
            return;
        }
        self.settings.folders.retain(|folder| folder != path);
        self.settings.set_folder_enabled(path, true); // forget the switch
        self.save_settings();
        let folders = &self.settings.folders;
        Arc::make_mut(&mut self.local).retain(|t| folders.iter().any(|f| is_in_folder(&t.path, f)));
        self.update_index();
        self.emit(LibraryEvent::SourcesChanged);
        self.rescan();
    }

    /// Off hides the folder's tracks and stops reading it; the cached index stays, so switching it on is instant.
    pub fn set_folder_enabled(&mut self, path: &str, enabled: bool) {
        let known = self.settings.folders.iter().any(|folder| folder == path);
        if !known || enabled == self.folder_enabled(path) {
            return;
        }
        self.settings.set_folder_enabled(path, enabled);
        self.save_settings();
        self.update_index();
        self.emit(LibraryEvent::SourcesChanged);
        if enabled && !self.local.iter().any(|t| is_in_folder(&t.path, path)) {
            // Nothing is remembered of it.
            self.scan_when_possible(ScanRequest {
                folders: true,
                servers: Vec::new(),
            });
        }
    }

    fn folder_enabled(&self, path: &str) -> bool {
        !self.settings.disabled_folders.iter().any(|f| f == path)
    }

    fn enabled_folders(&self) -> impl Iterator<Item = &String> {
        let folders = self.settings.folders.iter();
        folders.filter(|path| self.folder_enabled(path))
    }

    // ---- scanning

    /// Reads the folders and then the servers that are switched on.
    pub fn rescan(&mut self) {
        self.start_scan(ScanRequest {
            folders: true,
            servers: self.source_ids(),
        });
    }

    fn scan_when_possible(&mut self, request: ScanRequest) {
        if self.scanning() {
            self.pending_scan.folders |= request.folders;
            self.pending_scan.servers.extend(request.servers);
        } else {
            self.start_scan(request);
        }
    }

    /// Skips what is switched off.
    fn start_scan(&mut self, request: ScanRequest) {
        let sources = self.settings.sources.iter();
        let servers: Vec<String> = sources
            .filter(|s| s.enabled && request.servers.contains(&s.id))
            .map(|s| s.id.clone())
            .collect();
        let read_folders = request.folders && self.enabled_folders().next().is_some();
        let nothing = servers.is_empty() && !read_folders;
        if self.scanning() || nothing {
            return;
        }
        self.pending_scan.folders &= !read_folders;
        self.pending_scan.servers.retain(|id| !servers.contains(id));
        self.scanning = true;
        self.scanned_servers = servers.clone();
        self.progress.clear();
        let input = ScanInput {
            database: self.database(),
            read_folders,
            folders: self.settings.folders.clone(),
            disabled_folders: self.settings.disabled_folders.clone(),
            servers,
        };
        let (access, reporter) = (self.access.clone(), self.reporter.clone());
        self.spawn(
            true,
            move |cancel| {
                let progress =
                    |id: &str, text| reporter.send(Message::Progress(id.to_owned(), text));
                scan::run(&input, &access, &progress, cancel)
            },
            Message::Scanned,
        );
        self.emit(LibraryEvent::ScanChanged);
        self.emit(LibraryEvent::SourcesChanged);
    }

    fn scan_finished(&mut self, output: Option<ScanOutput>) {
        self.scanning = false;
        self.finishing = true;
        if let Some(output) = output {
            if let Some((local, unavailable)) = output.local {
                self.local = Arc::new(local);
                self.unavailable = unavailable;
                if self.unavailable_folders() < self.enabled_folders().count() {
                    self.settings.local_scan_time = scan::now();
                }
            }
            if !output.remote.is_empty() {
                let known = Arc::make_mut(&mut self.remote);
                for (id, tracks) in output.remote {
                    known.retain(|t| t.source_id != id);
                    known.extend(tracks);
                }
                known.sort_by(|a, b| (&a.source_id, &a.path).cmp(&(&b.source_id, &b.path)));
            }
            for (id, status) in output.statuses {
                let known = self.settings.source_status.entry(id).or_default();
                *known = status.unwrap_or_else(|error| SourceStatus {
                    error,
                    ..known.clone()
                });
            }
            self.save_settings();
        }
        self.covers.covers.retry_missing();
        self.update_index();
        self.emit(LibraryEvent::RetryMissingCovers);
        self.emit(LibraryEvent::ScanChanged);
        self.emit(LibraryEvent::SourcesChanged);
    }

    fn view_input(&self) -> ViewInput {
        let disabled = self.settings.sources.iter().filter(|s| !s.enabled);
        ViewInput {
            local: self.local.clone(),
            remote: self.remote.clone(),
            disabled_folders: self.settings.disabled_folders.clone(),
            disabled_sources: disabled.map(|s| s.id.clone()).collect(),
            hide_duplicates: self.settings.hide_duplicates,
        }
    }

    /// Something the view depends on changed: builds a new one in the background.
    fn update_index(&mut self) {
        self.revision += 1;
        if !self.loading && !self.indexing {
            self.start_index();
        }
    }

    fn start_index(&mut self) {
        self.indexing = true;
        let (input, revision) = (self.view_input(), self.revision);
        self.spawn(
            false,
            move |_| Box::new(View::build(&input)),
            move |view| Message::Indexed(view, revision),
        );
    }

    fn loaded(&mut self, loaded: Option<Box<(ViewInput, View, HashSet<String>)>>, revision: u64) {
        self.loading = false;
        if let Some(loaded) = loaded {
            let (input, view, unavailable) = *loaded;
            (self.local, self.remote) = (input.local, input.remote);
            self.unavailable = unavailable;
            if revision == self.revision {
                self.view = view;
            }
        }
        if revision != self.revision {
            self.start_index();
        }
        self.emit(LibraryEvent::LibraryChanged);
        self.emit(LibraryEvent::ScanChanged);
        self.emit(LibraryEvent::SourcesChanged);
        self.start_scan(ScanRequest {
            folders: true,
            servers: Vec::new(),
        });
        self.apply_pending();
    }

    fn indexed(&mut self, view: Option<Box<View>>, revision: u64) {
        self.indexing = false;
        if revision != self.revision {
            return self.start_index(); // switched meanwhile
        }
        if let Some(view) = view {
            self.view = *view;
        }
        if self.finishing {
            self.finishing = false;
            self.scanned_servers.clear();
            self.progress.clear();
        }
        self.emit(LibraryEvent::LibraryChanged);
        self.emit(LibraryEvent::ScanChanged);
        self.emit(LibraryEvent::SourcesChanged);
        self.apply_pending();
    }

    fn apply_pending(&mut self) {
        if self.scanning() {
            return;
        }
        for id in std::mem::take(&mut self.pending_sources) {
            self.remove_source(&id);
        }
        // Removing a folder starts a scan, so the rest waits for the next round.
        while let Some(path) = self.pending_folders.pop() {
            self.remove_folder(&path);
            if self.scanning() {
                return;
            }
        }
        let request = std::mem::take(&mut self.pending_scan);
        self.start_scan(request);
    }

    // ---- workers

    fn apply(&mut self, message: Message) {
        match message {
            Message::Loaded(loaded, revision) => self.loaded(loaded, revision),
            Message::Progress(id, text) => {
                self.progress.insert(id, text);
                self.emit(LibraryEvent::SourceProgress);
            }
            Message::Scanned(output) => self.scan_finished(output),
            Message::Indexed(view, revision) => self.indexed(view, revision),
            Message::EncoderChecked(id, codec, started, state) => {
                self.encoder_checked(id, codec, started, state);
            }
            Message::Tested(result) => {
                self.testing = false;
                self.emit(LibraryEvent::TestFinished(result.unwrap_or_default()));
            }
            Message::DownloadProgress(fraction) => self.download_progress(fraction),
            Message::Downloaded(outcome) => self.download_finished(outcome),
            Message::Lyrics(source, path, result) => self.emit(LibraryEvent::LyricsReady {
                source,
                path,
                result: result.unwrap_or_default(),
            }),
            Message::Cover(result) => {
                self.ready_covers.push(result);
                self.emit(LibraryEvent::CoversReady);
            }
            Message::Done => {}
            Message::Preference(event) => match event {
                PreferenceEvent::SelectionChanged(id) => {
                    self.emit(LibraryEvent::SourceAddressChanged(id));
                }
                PreferenceEvent::WarningChanged => self.emit(LibraryEvent::SourcesChanged),
                PreferenceEvent::Save(ids) => {
                    let preference = ids.into_iter().map(|id| (id, true)).collect();
                    self.change_setting(|settings| settings.address_preference = preference);
                }
            },
        }
    }

    /// Queues an event and drops the lists that it makes stale.
    fn emit(&mut self, event: LibraryEvent) {
        let cache = self.cache.get_mut();
        match event {
            LibraryEvent::LibraryChanged => *cache = Cache::default(),
            LibraryEvent::PlaylistsChanged => {
                cache.playlists.clear();
                cache.entries.clear();
            }
            LibraryEvent::SourceProgress | LibraryEvent::ScanChanged => cache.servers.clear(),
            LibraryEvent::SourcesChanged => {
                cache.servers.clear();
                cache.folders.clear();
                cache.playlists.clear();
                cache.entries.clear();
            }
            _ => {}
        }
        if matches!(
            event,
            LibraryEvent::LibraryChanged | LibraryEvent::SourcesChanged
        ) {
            self.stop_impossible_download();
        }
        // One event of a kind is enough: they say that something changed, not what.
        if !self.events.contains(&event) {
            self.events.push(event);
            (self.reporter.wake)();
        }
    }

    fn spawn<T: Send + 'static>(
        &mut self,
        awaited: bool,
        work: impl FnOnce(&Arc<Cancel>) -> T + Send + 'static,
        message: impl FnOnce(Option<T>) -> Message + Send + 'static,
    ) -> Arc<Cancel> {
        self.jobs.retain(|job| !job.thread.is_finished());
        let cancel = Arc::<Cancel>::default();
        let (for_thread, reporter) = (cancel.clone(), self.reporter.clone());
        let thread = thread::spawn(move || {
            // Damaged files must not leave the library waiting for a worker that is gone.
            let result = catch_unwind(AssertUnwindSafe(|| work(&for_thread))).ok();
            reporter.send(message(result));
        });
        self.jobs.push(Job {
            thread,
            cancel: cancel.clone(),
            awaited,
        });
        cancel
    }

    fn database(&self) -> PathBuf {
        database_path(&self.data_dir)
    }

    fn source_ids(&self) -> Vec<String> {
        self.settings.sources.iter().map(|s| s.id.clone()).collect()
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join("library.sqlite")
}
