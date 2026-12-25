//! Drives the sources, settings, lyrics and dialogs like a user, inside the real shell with a real library.
//! With `SHELLBEAT_GALLERY` set to a directory, [`pictures`] saves how they look.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, UNIX_EPOCH};

use eframe::egui::accesskit::Role;
use eframe::egui::{self, Key, Ui, UiBuilder, Vec2, vec2};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::{Harness, wgpu::WgpuTestRenderer};
use tempfile::TempDir;

use super::dialogs::Dialogs;
use super::lyrics::LyricsView;
use super::settings::SettingsPage;
use super::setup::{PickRequest, Picker};
use super::sources::SourcesPage;
use crate::audio::tests::wav;
use crate::audio::{AudioPlayer, Feed, OutputDevice, OutputFormat, OutputStream};
use crate::database::Database;
use crate::i18n::Language;
use crate::library::{
    DownloadState, EncoderState, Library, LibraryConfig, LibraryEvent, SourceDraft,
};
use crate::model::{SftpSource, Track, TrackRef};
use crate::playback::{Command, Player, PlayerLibrary, format_time};
use crate::settings::{MemorySecrets, QualityMode, Settings, SourceStatus, new_id};
use crate::ssh::test_server::{PASS, TestServer, USER};
use crate::ui::context::{CoverTextures, PageContext, Request};
use crate::ui::shell::{self, Content, NowPlaying, Page, Shell};
use crate::ui::widgets::Toasts;
use crate::ui::{background, theme};

const LONG: Duration = Duration::from_secs(20);

/// Plays into nothing.
struct Silent;

struct SilentStream(#[allow(dead_code)] Feed);

impl OutputStream for SilentStream {
    fn run(&mut self, _: bool) -> bool {
        true
    }
}

impl OutputDevice for Silent {
    fn open(&self, feed: Feed) -> Option<(OutputFormat, Box<dyn OutputStream>)> {
        let format = OutputFormat {
            rate: 48_000,
            channels: 2,
        };
        Some((format, Box::new(SilentStream(feed))))
    }
}

struct Pages {
    library: Library,
    player: Player<AudioPlayer>,
    covers: CoverTextures,
    toasts: Toasts,
    requests: Vec<Request>,
    sources: SourcesPage,
    settings: SettingsPage,
    lyrics: LyricsView,
    dialogs: Dialogs,
    lyrics_clicked: bool,
}

impl Pages {
    fn context(&mut self) -> (PageContext<'_>, Parts<'_>) {
        (
            PageContext {
                library: &mut self.library,
                player: &mut self.player,
                covers: &mut self.covers,
                toasts: &mut self.toasts,
                requests: &mut self.requests,
            },
            Parts {
                sources: &mut self.sources,
                settings: &mut self.settings,
                lyrics: &mut self.lyrics,
                dialogs: &mut self.dialogs,
            },
        )
    }

    fn request(&mut self, request: Request) {
        let (mut cx, parts) = self.context();
        parts.dialogs.open(&request, &mut cx);
    }

    fn poll(&mut self) {
        for event in self.library.poll() {
            match &event {
                LibraryEvent::ScanChanged => self.player.scan_changed(&mut self.library),
                LibraryEvent::SourcesChanged => self.player.sources_changed(&mut self.library),
                LibraryEvent::EncoderChanged(id) => {
                    self.player.encoder_changed(id, &mut self.library);
                }
                _ => {}
            }
            self.sources.event(&event);
            self.settings.event(&event);
            self.lyrics.event(&event);
            self.dialogs.event(&event);
        }
        self.player.tick(Instant::now(), &mut self.library);
    }
}

struct Parts<'a> {
    sources: &'a mut SourcesPage,
    settings: &'a mut SettingsPage,
    lyrics: &'a mut LyricsView,
    dialogs: &'a mut Dialogs,
}

impl Content for Pages {
    fn page(&mut self, ui: &mut Ui, page: Page) {
        let (mut cx, parts) = self.context();
        match page {
            Page::Settings => parts.settings.show(ui, &mut cx),
            _ => parts.sources.show(ui, &mut cx),
        }
    }

    fn lyrics(&mut self, ui: &mut Ui) {
        let (mut cx, parts) = self.context();
        parts.lyrics.show(ui, &mut cx);
        let clicked = parts.lyrics.clicked();
        self.lyrics_clicked |= clicked;
    }

    fn track_menu(&mut self, _ui: &mut Ui) {}
}

struct App {
    pages: Pages,
    shell: Shell,
    /// The proportions of the phone: only the page, without sidebar and player.
    phone: bool,
}

fn frame(ui: &mut Ui, app: &mut App) {
    ui.set_clip_rect(ui.ctx().content_rect());
    let window = UiBuilder::new().max_rect(ui.ctx().content_rect());
    let ui = &mut ui.new_child(window);
    let App { pages, shell, .. } = app;
    pages.poll();
    let info = pages.player.now_playing().cloned().unwrap_or_default();
    let now = NowPlaying {
        has_track: pages.player.has_track(),
        title: info.title,
        artist: info.artist_label,
        album: info.album_label,
        source: info.source_label,
        details: pages.player.quality_label().to_owned(),
        position_ms: pages.player.position_ms(),
        duration_ms: pages.player.duration_ms(),
        playing: pages.player.playing(),
        seekable: pages.player.seekable(),
        volume: 0.7,
        ..Default::default()
    };
    if app.phone {
        background::paint(ui.painter(), ui.max_rect());
        background::paint_strip(ui.painter(), ui.max_rect());
        pages.page(ui, shell.page);
    } else {
        shell.show(ui, &now, pages);
    }
    let (mut cx, parts) = pages.context();
    parts.dialogs.show(ui.ctx(), &mut cx);
    pages.toasts.show(ui.ctx(), shell::PLAYER_BAR);
    for request in std::mem::take(&mut pages.requests) {
        if let Request::OpenPage(page) = request {
            shell.page = page;
        }
    }
}

type Picks = Rc<RefCell<Vec<(PickRequest, Option<PathBuf>)>>>;

struct Rig {
    harness: Harness<'static, App>,
    woken: mpsc::Receiver<()>,
    /// The next answers of the picker.
    answers: Rc<RefCell<Vec<Option<PathBuf>>>>,
    asked: Picks,
    dir: TempDir,
}

fn rig(settings: Settings) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    rig_in(dir, settings, shell::MIN_SIZE, false, None)
}

fn rig_in(
    dir: TempDir,
    settings: Settings,
    size: Vec2,
    phone: bool,
    gpu: Option<WgpuTestRenderer>,
) -> Rig {
    settings.save(&dir.path().join("data")).unwrap();
    let (sender, woken) = mpsc::channel();
    let sender = Mutex::new(sender);
    let library = Library::open(LibraryConfig {
        data_dir: dir.path().join("data"),
        cache_dir: dir.path().join("cache"),
        secrets: Arc::new(MemorySecrets::default()),
        wake: Arc::new(move || {
            let _ = sender.lock().unwrap().send(());
        }),
    });
    let answers: Rc<RefCell<Vec<Option<PathBuf>>>> = Rc::default();
    let asked = Picks::default();
    let (given, seen) = (answers.clone(), asked.clone());
    let picker = Picker::new(move |request, answer| {
        let path = given.borrow_mut().remove(0);
        seen.borrow_mut().push((request, path.clone()));
        answer(path);
    });
    let (mut sources, mut dialogs) = (SourcesPage::default(), Dialogs::default());
    dialogs.picker = picker.another();
    sources.picker = picker;
    let app = App {
        pages: Pages {
            library: library.unwrap(),
            player: Player::new(AudioPlayer::with_output(Arc::new(Silent))),
            covers: CoverTextures::default(),
            toasts: Toasts::default(),
            requests: Vec::new(),
            dialogs,
            sources,
            settings: SettingsPage::default(),
            lyrics: LyricsView::default(),
            lyrics_clicked: false,
        },
        shell: Shell {
            page: Page::Sources,
            ..Default::default()
        },
        phone,
    };
    let mut builder = Harness::builder()
        .with_size(size)
        .with_step_dt(0.1)
        .with_context_setup(theme::apply);
    if let Some(gpu) = gpu {
        builder = builder.with_pixels_per_point(2.0).renderer(gpu);
    }
    let mut rig = Rig {
        harness: builder.build_ui_state(frame, app),
        woken,
        answers,
        asked,
        dir,
    };
    rig.settle();
    rig
}

impl Rig {
    fn library(&mut self) -> &mut Library {
        &mut self.harness.state_mut().pages.library
    }

    fn pages(&mut self) -> &mut Pages {
        &mut self.harness.state_mut().pages
    }

    fn wait(&mut self, what: impl Fn(&mut Pages) -> bool) {
        let deadline = Instant::now() + LONG;
        self.harness.step();
        while !what(self.pages()) {
            let _ = self.woken.recv_timeout(Duration::from_millis(20));
            self.harness.step();
            assert!(Instant::now() < deadline, "waited in vain");
        }
        self.harness.run_steps(4);
    }

    fn settle(&mut self) {
        self.wait(|pages| !pages.library.scanning());
    }

    #[track_caller]
    fn click(&mut self, label: &str) {
        // Rows, buttons and entries, not the texts inside or beside them.
        let texts = [Role::Label, Role::Heading, Role::Dialog];
        let node = self
            .harness
            .query_all_by_label(label)
            .find(|node| !texts.contains(&node.accesskit_node().role()));
        let node = node.unwrap_or_else(|| panic!("nothing to click: {label}"));
        node.scroll_to_me();
        self.harness.run_steps(6);
        let node = self
            .harness
            .query_all_by_label(label)
            .find(|node| !texts.contains(&node.accesskit_node().role()));
        node.unwrap().click();
        self.harness.run_steps(4);
    }

    fn type_in(&mut self, label: &str, text: &str) {
        self.click(label);
        self.harness
            .key_press_modifiers(egui::Modifiers::COMMAND, Key::A);
        self.harness.event(egui::Event::Text(text.to_owned()));
        self.harness.run_steps(2);
    }

    fn sees(&self, text: &str) -> bool {
        self.harness
            .query_all_by_label_contains(text)
            .next()
            .is_some()
    }

    #[track_caller]
    fn expect(&self, text: &str) {
        assert!(self.sees(text), "not shown: {text}");
    }

    /// Longer than the countdown of an undoable action.
    fn countdown(&mut self) {
        self.harness.run_steps(55);
    }
}

/// An album of short, silent files; each title is its file name.
fn album(folder: &Path, titles: &[&str]) {
    fs::create_dir_all(folder).unwrap();
    for title in titles {
        let path = folder.join(format!("{title}.wav"));
        fs::write(path, wav(8000, 1, 8000 * 45, |_, _| 0)).unwrap();
    }
}

const LYRICS: &str = "[00:01.00]Folded up a moon from yesterday's news
[00:05.00]Set it on the water, let the current choose
[00:09.00]Every little crease is a promise I made
[00:13.00]Fading in the lamplight, softly unafraid
[00:17.00]Carry me, paper moon, over the hill
[00:21.00]The night is wide but the morning is still
[00:25.00]Sing me the names of the streets that we knew
[00:29.00]I'll follow your glow till the sky turns blue
[00:33.00]Carry me, paper moon, over the hill
[00:37.00]The night is wide but the morning is still
";

/// A rig with one album in a local folder; the folder is `music` in the rig's directory.
fn with_album() -> Rig {
    let mut rig = rig(Settings::default());
    let music = rig.dir.path().join("music");
    album(&music, &["Paper Moons", "River Letters"]);
    fs::write(music.join("Paper Moons.lrc"), LYRICS).unwrap();
    assert!(rig.library().add_folder(&music));
    rig.settle();
    rig
}

fn drop_file(rig: &mut Rig, path: &Path) {
    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err(String::new())
        }
    }
    let files = &mut rig.harness.input_mut().dropped_files;
    files.push(Arc::new(Dropped(path.to_owned())));
}

#[test]
fn folders_are_added_switched_and_removed() {
    let mut rig = rig(Settings::default());
    rig.expect("No servers yet. Choose Add SFTP server to add one.");
    rig.expect("No local folders yet.");
    let root = rig.dir.path().to_owned();
    let (music, more) = (root.join("music"), root.join("more"));
    album(&music, &["Paper Moons", "River Letters"]);
    album(&more, &["Kitchen Light"]);

    // A cancelled picker changes nothing.
    rig.answers.borrow_mut().extend([None, Some(music.clone())]);
    rig.click("Add local folder");
    assert_eq!(rig.library().source_count(), 0);
    rig.click("Add local folder");
    rig.settle();
    assert!(rig.asked.borrow().iter().all(|(request, _)| request.folder));
    let name = crate::scan_local::canonical_path(&music).unwrap();
    rig.expect("Local · 2 tracks · 20");
    assert_eq!(rig.library().track_count(), 2);

    // Its switch.
    rig.harness.get_by_role(Role::ListItem).click();
    rig.harness.run_steps(4);
    assert!(rig.library().local_folders()[0].enabled, "only the switch");
    // The library follows in the background, without a scan to wait for.
    let switch = |rig: &mut Rig, tracks| {
        let role = Role::Switch;
        rig.harness.get_by_role_and_label(role, &name).click();
        rig.harness.run_steps(4);
        rig.wait(|pages| pages.library.track_count() == tracks);
    };
    switch(&mut rig, 0);
    rig.expect("Switched off");
    switch(&mut rig, 2);

    // Several at once from the file manager, on any page; the scans follow each other.
    rig.harness.state_mut().shell.page = Page::Settings;
    let hovered = egui::HoveredFile {
        path: Some(more.clone()),
        ..Default::default()
    };
    rig.harness.input_mut().hovered_files.push(hovered);
    rig.harness.step();
    rig.harness.input_mut().hovered_files.clear();
    drop_file(&mut rig, &more);
    drop_file(&mut rig, &music.join("Paper Moons.wav"));
    rig.wait(|pages| pages.library.local_folders().len() == 2 && !pages.library.scanning());
    assert_eq!(rig.harness.state().shell.page, Page::Sources);
    rig.settle();
    rig.expect("This folder could not be added.");
    assert_eq!(rig.library().track_count(), 3);

    // Removal can be undone, by the visible button and by the context menu; it also ends on another page.
    rig.click(&format!("Menu of {name}"));
    rig.click("Remove");
    rig.expect("Removing · music");
    rig.click("Undo");
    rig.countdown();
    assert_eq!(rig.library().local_folders().len(), 2);
    let card = rig
        .harness
        .get_by_role_and_label(Role::Switch, &name)
        .rect();
    let card = card.left_center() - vec2(200.0, 0.0);
    for pressed in [true, false] {
        rig.harness.event(egui::Event::PointerMoved(card));
        rig.harness.event(egui::Event::PointerButton {
            pos: card,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        rig.harness.step();
    }
    rig.harness.run_steps(3);
    rig.click("Remove");
    rig.harness.state_mut().shell.page = Page::Settings;
    rig.countdown();
    rig.settle();
    assert_eq!(rig.library().local_folders().len(), 1);
    assert_eq!(rig.library().track_count(), 1);
    assert!(music.join("Paper Moons.wav").exists());
}

#[test]
fn a_server_is_tested_trusted_edited_and_removed() {
    let encoder = Arc::new(AtomicU32::new(10));
    let status = encoder.clone();
    let ssh = TestServer::start(move |command, _| {
        let known = command.contains("-encoders");
        let (output, status) = if known {
            (Vec::new(), status.load(Ordering::SeqCst))
        } else if command.contains("libmp3lame") {
            (b"an MP3".to_vec(), 0)
        } else {
            (Vec::new(), 127)
        };
        Some((output, status))
    });
    let other = TestServer::start(|_, _| None);
    ssh.add("/music/Album/Song.wav", wav(8000, 1, 8000, |_, _| 0));
    let mut rig = rig(Settings::default());
    let test = |rig: &mut Rig| {
        rig.click("Test connection");
        rig.wait(|pages| !pages.library.testing());
    };

    // The form names what is missing.
    rig.click("Add SFTP server");
    rig.expect("Used when the main address can't be reached");
    rig.click("Save");
    rig.expect("Enter a host name");
    // Enter leads from field to field.
    rig.click("Name");
    for text in ["Home server", "127.0.0.1"] {
        rig.harness.event(egui::Event::Text(text.into()));
        rig.harness.step();
        rig.harness.key_press(Key::Enter);
        rig.harness.run_steps(3);
    }
    rig.type_in("Port", "70000");
    test(&mut rig);
    rig.expect("The port must be between 1 and 65535");
    rig.type_in("Port", &ssh.port.to_string());
    rig.type_in("User name", USER);
    rig.type_in("Remote music folder", "/music");
    assert!(!rig.sees("Tests with"));
    rig.type_in("Password", PASS);
    rig.expect("Tests with the password typed above");
    let alternative = format!("127.0.0.1:{}", other.port);
    rig.type_in("Alternative address", &alternative);

    // First use: the fingerprint is shown and nothing is sent before it is trusted.
    test(&mut rig);
    rig.expect("Main address: The server's host key is not known yet.");
    rig.expect("Alternative address: Trust the host key of the main address first.");
    rig.expect(&ssh.fingerprint);
    assert!(ssh.logins().is_empty());
    rig.type_in("Port", "1");
    let trust = rig.harness.get_by_label("Trust this host key");
    assert!(trust.accesskit_node().is_disabled(), "another server now");
    rig.type_in("Port", &ssh.port.to_string());
    rig.click("Trust this host key");
    rig.wait(|pages| !pages.library.testing());
    rig.expect("Main address: Connected. Music folder found.");
    rig.expect("Alternative address: WARNING");
    rig.expect(&other.fingerprint);
    rig.expect("Key the alternative address presents:");
    assert!(other.logins().is_empty());

    // Saved and scanned.
    rig.type_in("Alternative address", "");
    rig.click("Save");
    rig.settle();
    rig.expect(&format!("{USER}@127.0.0.1:{} · /music", ssh.port));
    rig.expect("SFTP fallback (partial reads) · 1 track · 20");
    let row = rig.library().servers()[0].clone();
    assert_eq!((row.name.as_str(), row.tracks), ("Home server", 1));

    // Data saver of this server, in the settings.
    rig.harness.state_mut().shell.page = Page::Settings;
    rig.harness.run_steps(2);
    for (status, text) in [(10, "Not available (ffmpeg not found)"), (0, "available")] {
        encoder.store(status, Ordering::SeqCst);
        let state = rig.library().servers()[0].encoder.clone();
        let text_now = match state {
            EncoderState::Unknown => "Not checked yet · click to check",
            _ => "Not available (ffmpeg not found)",
        };
        rig.click(&format!("Home server, {text_now}"));
        rig.wait(|pages| pages.library.servers()[0].encoder != EncoderState::Checking);
        rig.expect(text);
    }
    rig.expect("Data saver available");

    // The same server can convert a download; the choice stays when the folder is chosen again.
    let folder = rig.dir.path().to_owned();
    fs::write(folder.join("Song.mp3"), "mine").unwrap();
    fs::create_dir(folder.join("b")).unwrap();
    let answers = [Some(folder.clone()), Some(folder.join("b"))];
    rig.answers.borrow_mut().extend(answers);
    let track = rig.library().all_items()[0].clone();
    rig.pages().request(Request::Download {
        source: track.source,
        path: track.path,
    });
    rig.harness.run_steps(2);
    rig.wait(|pages| {
        let track = pages.library.all_items()[0].clone();
        let formats = pages.library.download_formats(&track.source, &track.path);
        formats.mp3.is_some()
    });
    rig.expect("Song.wav");
    rig.click("Format");
    rig.click("MP3 (160 kbps)");
    rig.expect("Song.mp3");
    rig.expect("The server converts the track to MP3.");
    rig.click("Choose folder…");
    let finished =
        |pages: &mut Pages| pages.library.download().is_some() && !pages.library.downloading();
    rig.wait(finished);
    rig.expect("A file with this name already exists. Choose another folder.");
    rig.click("Choose another folder");
    rig.wait(|pages| pages.library.download().unwrap().state == DownloadState::Saved);
    rig.expect("MP3 saved.");
    assert_eq!(fs::read(folder.join("b/Song.mp3")).unwrap(), b"an MP3");
    rig.click("Done");
    rig.harness.state_mut().shell.page = Page::Sources;
    rig.harness.run_steps(2);

    // Another key than the trusted one: replaced only after the countdown.
    let port = ssh.port;
    rig.library()
        .trust_host("127.0.0.1", port, &other.fingerprint);
    rig.click(&label_of(&rig, "Home server, "));
    rig.expect("Edit SFTP server");
    let logins = ssh.logins().len();
    test(&mut rig);
    rig.expect("WARNING: the host key of this server has CHANGED.");
    rig.expect("Trusted key:");
    rig.expect(&other.fingerprint);
    rig.expect("Key the server presents now:");
    rig.expect(&ssh.fingerprint);
    let pin = |rig: &mut Rig| {
        let pin = rig.library().trusted_host_key("127.0.0.1", port);
        pin.unwrap().to_owned()
    };
    rig.click("Replace trusted key");
    rig.click("Undo");
    rig.countdown();
    assert_eq!(pin(&mut rig), other.fingerprint);
    assert_eq!(ssh.logins().len(), logins);
    rig.click("Replace trusted key");
    assert_eq!(pin(&mut rig), other.fingerprint);
    rig.countdown();
    rig.wait(|pages| !pages.library.testing());
    assert_eq!(pin(&mut rig), ssh.fingerprint);
    rig.expect("Connected. Music folder found.");

    // A key login instead, with a key file from the picker.
    let key = russh::keys::PrivateKey::random(
        &mut russh::keys::key::safe_rng(),
        russh::keys::Algorithm::Ed25519,
    )
    .unwrap();
    *ssh.shared.client_key.lock().unwrap() = Some(key.public_key().clone());
    let (file, junk) = (rig.dir.path().join("id"), rig.dir.path().join("junk"));
    let ending = russh::keys::ssh_key::LineEnding::LF;
    fs::write(&file, key.to_openssh(ending).unwrap().as_bytes()).unwrap();
    fs::write(&junk, "junk").unwrap();
    rig.answers.borrow_mut().extend([Some(junk), Some(file)]);
    rig.click("Sign in with");
    rig.click("Private key");
    rig.expect("Pick a key file.");
    test(&mut rig);
    rig.expect("Import a private key file");
    rig.click("Import private key…");
    rig.expect("Key import failed: The file is not a PEM, OpenSSH or PuTTY key");
    rig.click("Import private key…");
    rig.expect("Key imported into private storage.");
    assert!(
        rig.asked
            .borrow()
            .iter()
            .rev()
            .take(2)
            .all(|(request, _)| !request.folder)
    );
    test(&mut rig);
    rig.expect("Connected. Music folder found.");
    rig.type_in("Key passphrase (optional)", "words");
    rig.click("Scan mode");
    rig.click("SFTP only");
    rig.expect("Never run commands on the server");
    rig.click("Save");
    rig.settle();

    // What is stored is only hinted at, and the passphrase can be removed.
    let id = rig.library().servers()[0].id.clone();
    rig.click(&label_of(&rig, "Home server, "));
    rig.expect("A key is stored privately in the app.");
    rig.expect("Replace private key…");
    assert!(rig.library().source_draft(&id).has_passphrase);
    rig.click("Remove the saved passphrase");
    rig.click("Save");
    rig.settle();
    let draft = rig.library().source_draft(&id);
    assert!(draft.use_key && !draft.has_passphrase);

    // Back without saving, then remove.
    rig.click(&label_of(&rig, "Home server, "));
    rig.click("Back");
    rig.expect("Local folders");
    rig.click(&label_of(&rig, "Home server, "));
    rig.click("Remove server");
    rig.expect("Removing server");
    rig.countdown();
    rig.settle();
    assert!(rig.library().servers().is_empty());
}

fn label_of(rig: &Rig, part: &str) -> String {
    let node = rig.harness.get_by_label_contains(part);
    node.accesskit_node().label().unwrap()
}

#[test]
fn settings_take_effect_at_once() {
    let mut rig = rig(Settings::default());
    rig.harness.state_mut().shell.page = Page::Settings;
    rig.harness.run_steps(2);
    let preset = "Data saver sound quality";
    let node = rig.harness.get_by_role_and_label(Role::ComboBox, preset);
    assert!(node.accesskit_node().is_disabled());
    rig.expect("No SFTP servers yet.");
    rig.click("Quality");
    rig.click("Data saver");
    rig.click(preset);
    rig.click("High · 128 kbps · about 58 MB/h");
    rig.click("Now playing shows");
    rig.click("Lyrics");
    for switch in [
        "Hide duplicates",
        "Cover art lookup",
        "Online lyrics",
        "Tab search",
    ] {
        rig.click(switch);
    }
    let settings = rig.library().settings().clone();
    assert_eq!(settings.quality_mode, QualityMode::DataSaver);
    assert_eq!(settings.quality_preset, 2);
    assert!(settings.now_playing_lyrics && !settings.hide_duplicates);
    assert!(settings.online_covers && settings.online_lyrics && settings.online_tabs);
    let stored = Settings::load(&rig.dir.path().join("data")).unwrap();
    assert_eq!(stored, settings);

    // The language is global, so only its choice is checked and the texts stay English for the other tests.
    rig.click("Language");
    rig.click("English");
    assert_eq!(rig.library().settings().language, Language::English);

    rig.expect(&format!("Version {}", env!("CARGO_PKG_VERSION")));
    rig.expect("PolyForm Noncommercial 1.0.0");
    rig.click("Third-party notices");
    rig.expect("Shellbeat Desktop contains the software and the font listed here.");
    rig.harness.key_press(Key::Escape);
    rig.harness.run_steps(3);
    rig.expect("Playback preferences");
}

#[test]
fn lyrics_follow_the_track() {
    let mut rig = with_album();
    rig.harness.state_mut().shell.lyrics = true;
    rig.harness.set_size(vec2(1180.0, 760.0));
    let pages = rig.pages();
    let items = pages.library.all_items();
    assert_eq!(items[0].title, "Paper Moons");
    pages.player.play_queue(items, 0, &mut pages.library);
    let seek = Command::SeekTo(26_000);
    pages.player.command(Command::Pause, &mut pages.library);
    rig.wait(|pages| pages.lyrics.found());
    let pages = rig.pages();
    pages.player.command(seek, &mut pages.library);
    assert_eq!(
        pages.lyrics.source_text(),
        "Source: .lrc file next to the track"
    );
    rig.wait(|pages| pages.player.position_ms() == 26_000);
    rig.harness.run_steps(10);

    // The current line is in the middle, and moves there when the position changes.
    let middle = |rig: &Rig, text: &str| {
        let view = rig.harness.get_by_role_and_label(Role::Document, "Lyrics");
        let line = rig.harness.get_by_label(text).rect();
        (line.center().y - view.rect().center().y).abs()
    };
    let line = "Sing me the names of the streets that we knew";
    assert!(middle(&rig, line) < 2.0, "{}", middle(&rig, line));
    let pages = rig.pages();
    pages
        .player
        .command(Command::SeekTo(2000), &mut pages.library);
    rig.harness.run_steps(12);
    assert!(middle(&rig, "Folded up a moon from yesterday's news") < 2.0);

    // The arrow keys scroll, a click asks for the cover.
    let view = rig.harness.get_by_role_and_label(Role::Document, "Lyrics");
    view.focus();
    rig.harness.run_steps(2);
    rig.harness.key_press(Key::ArrowDown);
    rig.harness.run_steps(8);
    assert!(middle(&rig, "Folded up a moon from yesterday's news") > 30.0);
    assert!(!rig.pages().lyrics_clicked);
    let view = rig.harness.get_by_role_and_label(Role::Document, "Lyrics");
    view.click();
    rig.harness.run_steps(2);
    assert!(rig.pages().lyrics_clicked);

    // The next track has none.
    let pages = rig.pages();
    pages.player.command(Command::Next, &mut pages.library);
    rig.wait(|pages| pages.player.current().unwrap().title == "River Letters");
    rig.wait(|pages| !pages.lyrics.loading());
    assert!(!rig.pages().lyrics.found());
    assert_eq!(rig.pages().lyrics.source_text(), "");
    rig.expect("No lyrics found");
    rig.expect("Online lookup is off in Settings.");

    // Plain text; short text stands in the middle.
    let text = rig.dir.path().join("music/River Letters.txt");
    fs::write(text, "One line\nAnother line").unwrap();
    rig.pages().lyrics = LyricsView::default();
    rig.wait(|pages| pages.lyrics.found());
    assert!(middle(&rig, "One line\nAnother line") < 2.0);
    assert!(rig.pages().lyrics.source_text().contains(".txt"));

    // An online answer that comes after online lyrics were switched off is not shown.
    let track = rig.pages().player.current().unwrap().clone();
    let mut result = rig.pages().lyrics_result();
    result.origin = crate::lyrics::LyricsOrigin::Online;
    rig.pages().lyrics.event(&LibraryEvent::LyricsReady {
        source: track.source,
        path: track.path,
        result,
    });
    assert!(rig.pages().lyrics.source_text().contains(".txt"));
}

impl Pages {
    fn lyrics_result(&self) -> crate::lyrics::LyricsResult {
        crate::lyrics::LyricsResult {
            lyrics: Some(crate::lyrics::parse_lyrics_text("From the web")),
            ..Default::default()
        }
    }
}

#[test]
fn tracks_are_added_to_playlists() {
    let mut rig = with_album();
    let items = rig.library().all_items();
    let twice: Vec<TrackRef> = items.iter().chain(&items).cloned().collect();
    rig.pages().request(Request::AddToPlaylist(twice));
    rig.harness.run_steps(3);
    rig.expect("2 tracks");
    rig.expect("Create the first one above");
    rig.click("New playlist…, ");
    let save = rig.harness.get_by_label("Save");
    assert!(save.accesskit_node().is_disabled());
    // The field has the focus and Enter accepts.
    rig.harness.event(egui::Event::Text("  Evening ".into()));
    rig.harness.step();
    rig.harness.key_press(Key::Enter);
    rig.harness.run_steps(4);
    let rows = rig.library().playlists();
    assert_eq!((rows[0].name.as_str(), rows[0].count), ("Evening", 2));

    let one = Request::AddToPlaylist(vec![items[0].clone()]);
    rig.pages().request(one.clone());
    rig.harness.run_steps(3);
    rig.click("Evening, 2 tracks");
    assert_eq!(rig.library().playlists()[0].count, 3);
    assert!(!rig.sees("Add to playlist"));

    // A playlist that is gone by now: the dialog stays and says so.
    rig.pages().request(one);
    rig.harness.run_steps(3);
    rig.click("New playlist…, ");
    rig.click("Cancel");
    rig.expect("Add to playlist");
    rig.harness.key_press(Key::Escape);
    rig.harness.run_steps(3);
    assert!(!rig.sees("Add to playlist"));
    assert_eq!(rig.library().playlists().len(), 1);
}

#[test]
fn a_track_is_downloaded_and_tabs_are_found() {
    let mut rig = with_album();
    let (first, second) = (rig.dir.path().join("a"), rig.dir.path().join("b"));
    for folder in [&first, &second] {
        fs::create_dir(folder).unwrap();
    }
    fs::write(first.join("Paper Moons.wav"), "mine").unwrap();
    let missing = rig.dir.path().join("missing");
    let answers = [
        None,
        Some(missing),
        Some(first.clone()),
        Some(second.clone()),
    ];
    rig.answers.borrow_mut().extend(answers);
    let track = rig.library().all_items()[0].clone();
    let request = Request::Download {
        source: track.source,
        path: track.path.clone(),
    };
    rig.pages().request(Request::ShowDownload);
    rig.pages().request(request.clone());
    rig.harness.run_steps(3);
    assert!(!rig.sees("Download"), "the picker was cancelled");
    rig.pages().request(request);
    rig.harness.run_steps(3);
    rig.expect("Choose a writable download folder.");
    let finished =
        |pages: &mut Pages| pages.library.download().is_some() && !pages.library.downloading();
    rig.click("Choose another folder");
    rig.wait(finished);
    rig.expect("A file with this name already exists. Choose another folder.");
    rig.click("Choose another folder");
    rig.wait(|pages| {
        matches!(
            pages.library.download().unwrap().state,
            DownloadState::Saved
        )
    });
    rig.expect("Original track saved.");
    rig.click("Done");
    let same = fs::read(second.join("Paper Moons.wav")).unwrap() == fs::read(track.path).unwrap();
    assert!(same && fs::read(first.join("Paper Moons.wav")).unwrap() == b"mine");
    assert!(!rig.sees("Original track saved."));
    rig.pages().request(Request::ShowDownload);
    rig.harness.run_steps(3);
    rig.expect("Original track saved.");
    rig.harness.key_press(Key::Enter);
    rig.harness.run_steps(3);
    assert!(!rig.sees("Original track saved."));

    let query = "Mira Okonkwo-Lund Paper Moons";
    let tabs = Request::FindTabs {
        query: query.into(),
    };
    let opened = |rig: &Rig| {
        let commands = &rig.harness.output().platform_output.commands;
        commands.iter().find_map(|command| match command {
            egui::OutputCommand::OpenUrl(url) => Some(url.url.clone()),
            _ => None,
        })
    };
    rig.pages().request(tabs);
    rig.harness.run_steps(3);
    rig.expect(&format!("sends it the text “{query} guitar”"));
    rig.click("Instrument");
    rig.click("Bass");
    rig.type_in("Search for", "Moons & more");
    rig.expect("sends it the text “Moons & more bass”");
    assert_eq!(opened(&rig), None);
    rig.harness.get_by_label("Open").click();
    let mut url = None;
    for _ in 0..4 {
        rig.harness.step();
        url = url.or_else(|| opened(&rig));
    }
    let expected = "https://www.songsterr.com/?pattern=Moons%20%26%20more%20bass";
    assert_eq!(url.as_deref(), Some(expected));
}

#[test]
fn the_original_plays_in_data_saver_only_when_accepted() {
    let ssh = TestServer::start(|_, _| Some((Vec::new(), 10)));
    ssh.add("/music/Album/Song.wav", wav(8000, 1, 80_000, |_, _| 0));
    let mut rig = rig(Settings::default());
    let mut draft = rig.library().source_draft("");
    let id = draft.id.clone();
    draft.name = "Home server".into();
    draft.host = "127.0.0.1".into();
    draft.port = ssh.port.to_string();
    draft.user = USER.into();
    draft.root = "/music".into();
    draft.password = PASS.into();
    let library = rig.library();
    library.trust_host("127.0.0.1", ssh.port, &ssh.fingerprint);
    library.save_source(&draft).unwrap();
    library.set_quality_mode(QualityMode::DataSaver);
    rig.settle();
    for accept in [false, true] {
        let pages = rig.pages();
        let items = pages.library.all_items();
        pages.player.play_queue(items, 0, &mut pages.library);
        rig.wait(|pages| pages.player.quality_question().is_some());
        rig.expect("Data saver is not available on Home server");
        rig.expect("ffmpeg not found");
        rig.click(if accept { "Play original" } else { "Cancel" });
        assert!(rig.pages().player.quality_question().is_none());
        assert_eq!(rig.pages().player.playing(), accept);
    }
    assert!(rig.library().is_available(&id, "/music/Album/Song.wav"));
}

// ---------------------------------------------------------------------------------------------------------
// Pictures

/// None without a graphics adapter, as on some CI runners.
fn renderer() -> Option<WgpuTestRenderer> {
    std::panic::catch_unwind(WgpuTestRenderer::new).ok()
}

fn servers() -> Settings {
    let server = |name: &str, host: &str, port, enabled| SftpSource {
        id: new_id(),
        name: name.into(),
        host: host.into(),
        port,
        user: "mira".into(),
        root: "/srv/music".into(),
        enabled,
        ..Default::default()
    };
    let sources = vec![
        server("Home server", "music.example.net", 22, true),
        server("Summer cottage", "cottage.example.net", 2222, true),
        server("Old laptop", "192.0.2.14", 22, false),
    ];
    let status = |mode, tracks, error: &str| SourceStatus {
        mode,
        tracks,
        error: error.into(),
        time: 1_798_000_000,
        ..Default::default()
    };
    let source_status = [
        (sources[0].id.clone(), status(4, 25_500, "")),
        (
            sources[1].id.clone(),
            status(2, 812, "Cannot connect to server"),
        ),
        (sources[2].id.clone(), status(1, 90, "")),
    ];
    Settings {
        sources,
        source_status: source_status.into(),
        folders: vec!["/Volumes/Archive/Music".into()],
        quality_mode: QualityMode::DataSaver,
        quality_preset: 2,
        now_playing_lyrics: true,
        online_covers: true,
        ..Default::default()
    }
}

const WINDOW: Vec2 = vec2(1280.0, 800.0);
const PHONE: Vec2 = vec2(351.0, 773.0);

fn picture(name: &str, size: Vec2, phone: bool, act: impl FnOnce(&mut Rig)) {
    let Some(folder) = std::env::var_os("SHELLBEAT_GALLERY") else {
        return;
    };
    let Some(gpu) = renderer() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let music = PathBuf::from(crate::scan_local::canonical_path(dir.path()).unwrap()).join("Music");
    album(&music, &["Paper Moons", "River Letters", "Kitchen Light"]);
    fs::write(music.join("Paper Moons.lrc"), LYRICS).unwrap();
    let words: Vec<_> = LYRICS.lines().map(|line| &line[10..]).collect();
    fs::write(music.join("River Letters.txt"), words.join("\n")).unwrap();
    // The program does not read tags of WAV files, so the cache of an earlier scan names the album.
    let track = |(i, title): (usize, &str)| {
        let path = music.join(format!("{title}.wav"));
        let file = fs::metadata(&path).unwrap();
        let changed = file.modified().unwrap().duration_since(UNIX_EPOCH);
        Track {
            path: path.to_str().unwrap().into(),
            title: title.into(),
            artist: "Mira Okonkwo-Lund".into(),
            album: "Paper Moons".into(),
            number: i as u32 + 1,
            duration_secs: 45,
            has_audio_properties: true,
            size: file.len(),
            mtime: changed.unwrap().as_secs() as i64,
            ..Default::default()
        }
    };
    let titles = ["Paper Moons", "River Letters", "Kitchen Light"];
    let tracks: Vec<_> = titles.into_iter().enumerate().map(track).collect();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let mut database = Database::open(&data.join("library.sqlite")).unwrap();
    database.replace_source_tracks("", &tracks).unwrap();
    drop(database);
    // Folders are scanned at the start, servers never are.
    let mut settings = servers();
    settings
        .folders
        .insert(0, music.to_str().unwrap().to_owned());
    let mut rig = rig_in(dir, settings, size, phone, Some(gpu));
    if !phone {
        let pages = rig.pages();
        let items = pages.library.all_items();
        if let Some(at) = items.iter().position(|item| item.title == "Paper Moons") {
            pages.player.play_queue(items, at, &mut pages.library);
            pages.player.command(Command::Pause, &mut pages.library);
            pages
                .player
                .command(Command::SeekTo(26_000), &mut pages.library);
        }
        assert_eq!(format_time(pages.player.position_ms()), "0:26");
    }
    act(&mut rig);
    rig.harness.run_steps(10);
    let image = rig.harness.render().expect("render");
    let path = Path::new(&folder).join(name).with_extension("png");
    image.save(path).expect("save");
}

fn page(rig: &mut Rig, page: Page) {
    rig.harness.state_mut().shell.page = page;
    rig.harness.run_steps(3);
}

#[test]
fn pictures() {
    picture("phone-sources", PHONE, true, |_| {});
    picture("phone-settings", PHONE, true, |rig| {
        page(rig, Page::Settings)
    });
    picture("phone-server-form", PHONE, true, |rig| {
        rig.click("Add SFTP server");
    });
    picture("sources", WINDOW, false, |_| {});
    picture("sources-minimum", shell::MIN_SIZE, false, |_| {});
    picture("sources-drop", WINDOW, false, |rig| {
        rig.harness
            .input_mut()
            .hovered_files
            .push(Default::default());
    });
    picture("sources-removing", WINDOW, false, |rig| {
        rig.click("Menu of /Volumes/Archive/Music");
        rig.click("Remove");
    });
    picture("settings", WINDOW, false, |rig| page(rig, Page::Settings));
    picture("settings-end", WINDOW, false, |rig| {
        page(rig, Page::Settings);
        let last = rig.harness.get_by_label("Third-party notices");
        last.scroll_to_me();
    });
    picture("settings-notices", WINDOW, false, |rig| {
        page(rig, Page::Settings);
        rig.click("Third-party notices");
    });
    picture("lyrics", WINDOW, false, |rig| {
        rig.harness.state_mut().shell.lyrics = true;
        rig.wait(|pages| pages.lyrics.found());
    });
    for (name, track) in [
        ("lyrics-plain", "River Letters"),
        ("lyrics-none", "Kitchen Light"),
    ] {
        picture(name, WINDOW, false, |rig| {
            rig.harness.state_mut().shell.lyrics = true;
            let pages = rig.pages();
            let items = pages.library.all_items();
            let at = items.iter().position(|item| item.title == track).unwrap();
            pages.player.play_queue(items, at, &mut pages.library);
            pages.player.command(Command::Pause, &mut pages.library);
            rig.wait(|pages| !pages.lyrics.loading());
        });
    }
    picture("dialog-playlist", WINDOW, false, |rig| {
        let items = rig.library().all_items();
        for name in ["Evening", "Kitchen radio"] {
            let id = rig.library().create_playlist(name).unwrap();
            rig.library().add_to_playlist(id, &items);
        }
        rig.pages().request(Request::AddToPlaylist(items));
    });
    picture("dialog-new-playlist", WINDOW, false, |rig| {
        let items = rig.library().all_items();
        rig.pages().request(Request::AddToPlaylist(items));
        rig.harness.run_steps(3);
        rig.click("New playlist…, ");
    });
    picture("dialog-tabs", WINDOW, false, |rig| {
        rig.pages().request(Request::FindTabs {
            query: "Mira Okonkwo-Lund Paper Moons".into(),
        });
    });
    picture("dialog-download", WINDOW, false, |rig| {
        let folder = rig.dir.path().join("Music");
        rig.answers.borrow_mut().push(Some(folder));
        let track = rig.library().all_items()[0].clone();
        rig.pages().request(Request::Download {
            source: track.source,
            path: track.path,
        });
        rig.wait(|pages| pages.library.download().is_some() && !pages.library.downloading());
    });
}

#[test]
fn picture_of_the_download_format() {
    let ssh = TestServer::start(|command, _| {
        let status = if command.contains("-encoders") {
            0
        } else {
            127
        };
        Some((Vec::new(), status))
    });
    ssh.add("/music/Song.wav", wav(8000, 1, 8000, |_, _| 0));
    picture("dialog-format", WINDOW, false, |rig| {
        let library = rig.library();
        library.trust_host("127.0.0.1", ssh.port, &ssh.fingerprint);
        let draft = SourceDraft {
            host: "127.0.0.1".into(),
            port: ssh.port.to_string(),
            user: USER.into(),
            root: "/music".into(),
            password: PASS.into(),
            ..library.source_draft("")
        };
        library.save_source(&draft).unwrap();
        rig.settle();
        let request = Request::Download {
            source: draft.id.clone(),
            path: "/music/Song.wav".into(),
        };
        rig.pages().request(request);
        rig.wait(move |pages| {
            let formats = pages.library.download_formats(&draft.id, "/music/Song.wav");
            formats.mp3.is_some()
        });
        rig.click("Format");
        rig.click("MP3 (160 kbps)");
    });
}

#[test]
fn pictures_of_host_keys() {
    let ssh = TestServer::start(|_, _| None);
    for (name, trusted, size) in [
        ("server-form", None, WINDOW),
        ("server-form-new-key", Some(None), WINDOW),
        (
            "server-form-changed-key",
            Some(Some("SHA256:0lnZrvlvgpNvGfd3HnTTjnyc2ZMEjvhu8HXQJD7sYBg")),
            WINDOW,
        ),
        ("server-form-minimum", None, shell::MIN_SIZE),
    ] {
        let port = ssh.port;
        picture(name, size, false, |rig| {
            if let Some(Some(pin)) = trusted {
                rig.library().trust_host("127.0.0.1", port, pin);
            }
            rig.click("Add SFTP server");
            for (field, text) in [
                ("Name", "Home server"),
                ("Host", "127.0.0.1"),
                ("Port", &port.to_string()),
                ("User name", "mira"),
                ("Remote music folder", "/srv/music"),
                ("Password", "secret words"),
            ] {
                rig.type_in(field, text);
            }
            if trusted.is_some() {
                rig.click("Test connection");
                rig.wait(|pages| !pages.library.testing());
                let last = rig.harness.get_by_label("Save");
                last.scroll_to_me();
            }
        });
    }
}
