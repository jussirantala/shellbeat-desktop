//! Drives the whole application through its interface: a real library on a temporary folder with generated music, and
//! an output that nobody hears. `SHELLBEAT_PAGES=<directory>` also saves pictures of the pages.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    Event, Key, Modifiers, PointerButton, Pos2, Rect, UiBuilder, Vec2, ViewportId, accesskit::Role,
    vec2,
};
use egui_kittest::kittest::{AccessKitNode, NodeT, Queryable};
use egui_kittest::{Harness, Node, wgpu::WgpuTestRenderer};
use shellbeat::audio::{AudioPlayer, Feed, OutputDevice, OutputFormat, OutputStream};
use shellbeat::i18n::Language;
use shellbeat::library::{Library, LibraryConfig};
use shellbeat::model::Repeat;
use shellbeat::playback::Player;
use shellbeat::settings::{MemorySecrets, Settings};
use shellbeat::ui::app::App;
use shellbeat::ui::{shell, theme};
use tempfile::TempDir;

const WINDOW: Vec2 = vec2(1280.0, 800.0);
const LONG: Duration = Duration::from_secs(30);

/// Artist, album, year, colours of the cover, and the tracks with their seconds.
type Album = (
    &'static str,
    &'static str,
    u32,
    [u32; 2],
    &'static [(&'static str, u32)],
);

const ALBUMS: [Album; 9] = [
    (
        "Northern Lanterns",
        "Glass Harbour",
        2019,
        [0x2a6f97, 0x7fd0e0],
        &[("Harbour Lights", 52), ("Glass", 61), ("Breakwater", 47)],
    ),
    (
        "Juniper Quill",
        "Lanterns in August",
        2014,
        [0x6d9a4a, 0xc4d987],
        &[("August", 58), ("Fireflies", 44), ("Long Grass", 63)],
    ),
    (
        "Tomás Verhaag",
        "Midnight Cartography",
        2021,
        [0x3a2c1c, 0xb58a35],
        &[("Meridian", 71), ("Compass Rose", 49), ("Terra", 55)],
    ),
    (
        "Dr. Halcyon Reed",
        "Orbit Hymns",
        2025,
        [0x2c2942, 0x9a90bd],
        &[("Perigee", 66), ("Hymn for Io", 73)],
    ),
    (
        "Mira Okonkwo-Lund",
        "Paper Moons",
        2016,
        [0x9c4428, 0xcf9450],
        &[
            ("Paper Moons", 45),
            ("River Letters", 70),
            ("Kitchen Light", 69),
            ("Wander Home", 62),
        ],
    ),
    (
        "Sable Orchard",
        "Quiet Engines",
        2020,
        [0x80584a, 0xd0a184],
        &[("Idle", 48), ("Slow Gears", 57), ("Diesel Lullaby", 60)],
    ),
    (
        "The Velvet Anchors",
        "Salt & Static",
        2017,
        [0x1c5a60, 0xc26a5c],
        &[("Salt", 51), ("Static", 54), ("Low Tide Radio", 65)],
    ),
    (
        "Cobalt Meadow",
        "Soft Machines",
        2024,
        [0x6d1f87, 0x4fa9c9],
        &[("Soft Start", 43), ("Machine Dreams", 68)],
    ),
    (
        "Northern Lanterns",
        "Winter Signals",
        2023,
        [0x43186d, 0xc25bb5],
        &[("First Frost", 59), ("Signal Fire", 46), ("Thaw", 50)],
    ),
];

const LYRICS: &str = "[00:00.00]Folded up a moon from yesterday's news
[00:06.00]Set it on the water, let the current choose
[00:12.00]Every little crease is a promise I made
[00:18.00]Fading in the lamplight, softly unafraid
[00:24.00]Carry me, paper moon, over the hill
[00:30.00]The night is wide but the morning is still
";

// ---- music

fn crc(data: &[u8], polynomial: u32, bits: u32) -> u32 {
    data.iter().fold(0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte) << (bits - 8), |crc, _| {
            let next = crc << 1;
            (if next >> bits == 0 {
                next
            } else {
                next ^ polynomial
            }) & ((1 << bits) - 1)
        })
    })
}

/// A silent FLAC file of 32 kbps with Vorbis comments, one frame per second.
fn flac(seconds: u32, tags: &[(&str, &str)]) -> Vec<u8> {
    const RATE: u32 = 8000;
    let block = |kind: u8, data: &[u8]| {
        let size = (data.len() as u32).to_be_bytes();
        [&[kind], &size[1..], data].concat()
    };
    let samples = u64::from(RATE) << 44 | 15 << 36 | u64::from(seconds * RATE);
    let size = (RATE as u16).to_be_bytes();
    let info = [&size, &size, &[0; 6][..], &samples.to_be_bytes(), &[0; 16]].concat();
    let text = |text: &str| [&(text.len() as u32).to_le_bytes(), text.as_bytes()].concat();
    let mut comments = text("");
    comments.extend((tags.len() as u32).to_le_bytes());
    for (name, value) in tags {
        comments.extend(text(&format!("{name}={value}")));
    }
    let mut file = b"fLaC".to_vec();
    file.extend(block(0, &info));
    file.extend(block(4, &comments));
    file.extend(block(0x81, &vec![0; seconds as usize * 4000]));
    for number in 0..seconds as u8 {
        let mut frame = vec![0xff, 0xf8, 0x74, 0x08, number];
        frame.extend((RATE as u16 - 1).to_be_bytes());
        frame.push(crc(&frame, 0x07, 8) as u8);
        frame.extend([0, 0, 0]);
        frame.extend((crc(&frame, 0x8005, 16) as u16).to_be_bytes());
        file.extend(frame);
    }
    file
}

fn paint_cover(path: &Path, colors: [u32; 2]) {
    let [from, to] = colors.map(|color| {
        let [_, r, g, b] = color.to_be_bytes();
        [r, g, b].map(f32::from)
    });
    let image = image::RgbImage::from_fn(300, 300, |x, y| {
        let (x, y) = (x as f32 / 300.0, y as f32 / 300.0);
        let disc = (x - 0.3).hypot(y - 0.25) < 0.28;
        let peak = (x - 0.62).abs() * 1.3 < y - 0.12 && y < 0.7;
        let share = y * 0.35 + if disc { 0.35 } else { 0.0 } + if peak { 0.4 } else { 0.0 };
        let dim = if y > 0.7 { 0.6 } else { 1.0 };
        let mix = |i: usize| (from[i] + (to[i] - from[i]) * share.min(1.0)) * dim;
        image::Rgb([mix(0) as u8, mix(1) as u8, mix(2) as u8])
    });
    image.save(path).unwrap();
}

fn write_music(folder: &Path) {
    for (artist, album, year, colors, tracks) in ALBUMS {
        let folder = folder.join(artist).join(album);
        std::fs::create_dir_all(&folder).unwrap();
        paint_cover(&folder.join("cover.png"), colors);
        for (i, (title, seconds)) in tracks.iter().enumerate() {
            let tags = [
                ("TITLE", *title),
                ("ARTIST", artist),
                ("ALBUM", album),
                ("DATE", &year.to_string()),
                ("TRACKNUMBER", &(i + 1).to_string()),
            ];
            let file = folder.join(format!("{:02} {title}.flac", i + 1));
            std::fs::write(file, flac(*seconds, &tags)).unwrap();
        }
    }
    let song = folder.join("Mira Okonkwo-Lund/Paper Moons/01 Paper Moons.lrc");
    std::fs::write(song, LYRICS).unwrap();
}

// ---- the output

#[derive(Default)]
struct Silent(Mutex<Option<Feed>>);

const FORMAT: OutputFormat = OutputFormat {
    rate: 8000,
    channels: 1,
};

impl OutputDevice for Silent {
    fn open(&self, feed: Feed) -> Option<(OutputFormat, Box<dyn OutputStream>)> {
        *self.0.lock().unwrap() = Some(feed);
        Some((FORMAT, Box::new(Running)))
    }
}

struct Running;

impl OutputStream for Running {
    fn run(&mut self, _: bool) -> bool {
        true
    }
}

// ---- the application

struct Rig {
    harness: Harness<'static>,
    app: Rc<RefCell<App>>,
    woken: Receiver<()>,
    output: Arc<Silent>,
    dir: TempDir,
}

fn empty_dir() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    dir
}

/// With the music as the only source.
fn music_dir() -> TempDir {
    let dir = empty_dir();
    let music = dir.path().join("music");
    write_music(&music);
    let music = music.canonicalize().unwrap();
    let settings = Settings {
        folders: vec![music.display().to_string()],
        language: Language::English,
        ..Default::default()
    };
    settings.save(&dir.path().join("data")).unwrap();
    dir
}

fn start(dir: TempDir, size: Vec2) -> Rig {
    let (sender, woken) = channel();
    let sender = Mutex::new(sender);
    let library = Library::open(LibraryConfig {
        data_dir: dir.path().join("data"),
        cache_dir: dir.path().join("cache"),
        secrets: Arc::new(MemorySecrets::default()),
        wake: Arc::new(move || {
            let _ = sender.lock().unwrap().send(());
        }),
    });
    let output = Arc::new(Silent::default());
    let player = Player::new(AudioPlayer::with_output(output.clone()));
    let mut app = App::new(library.unwrap(), player);
    app.pages().export_folder = Some(dir.path().join("exported"));
    let app = Rc::new(RefCell::new(app));
    let shown = app.clone();
    let mut builder = Harness::builder()
        .with_size(size)
        .with_pixels_per_point(2.0)
        .with_context_setup(theme::apply);
    if pictures().is_some() {
        builder = builder.renderer(WgpuTestRenderer::new());
    }
    let harness = builder.build_ui(move |ui| {
        let all = ui.ctx().content_rect();
        ui.set_clip_rect(all);
        let mut window = ui.new_child(UiBuilder::new().max_rect(all));
        let mut app = shown.borrow_mut();
        app.update(ui.ctx());
        app.show(&mut window);
    });
    let mut rig = Rig {
        harness,
        app,
        woken,
        output,
        dir,
    };
    rig.wait("the library", |rig| {
        !rig.app.borrow_mut().library().scanning()
    });
    rig
}

fn pictures() -> Option<PathBuf> {
    std::env::var_os("SHELLBEAT_PAGES").map(PathBuf::from)
}

impl Rig {
    fn steps(&mut self) {
        self.harness.run_steps(3);
    }

    fn wait(&mut self, what: &str, done: impl Fn(&Rig) -> bool) {
        let deadline = Instant::now() + LONG;
        self.steps();
        while !done(self) {
            assert!(Instant::now() < deadline, "waiting for {what}");
            let _ = self.woken.recv_timeout(Duration::from_millis(10));
            self.harness.step();
        }
        self.steps();
    }

    /// Lets the output take `ms` of music.
    fn listen(&mut self, ms: u32) {
        let deadline = Instant::now() + LONG;
        let target = self.app.borrow().player().position_ms() + u64::from(ms);
        while self.app.borrow().player().position_ms() < target {
            assert!(Instant::now() < deadline, "the music does not play");
            let feed = self.output.0.lock().unwrap().clone();
            if let Some(feed) = feed {
                feed.fill(&mut [0.0; 800], Duration::ZERO);
            }
            self.harness.step();
        }
    }

    fn has(&self, label: &str) -> bool {
        // Plain text has its text as the value.
        let is_it = |node: &AccessKitNode| {
            node.label().is_some_and(|text| text == label)
                || node.value().is_some_and(|text| text == label)
        };
        self.harness.query_all_by(is_it).next().is_some()
    }

    /// Everything on the screen, for the message of a failed test.
    fn texts(&self) -> Vec<String> {
        let nodes = self.harness.query_all_by(|_| true);
        let text = |node: Node| {
            let node = node.accesskit_node();
            let text = node.label().or(node.value())?;
            Some(format!("{:?} {text}", node.role()))
        };
        nodes.filter_map(text).collect()
    }

    fn row<'a>(&'a self, title: &'a str) -> Node<'a> {
        let of_title =
            move |label: &str| label == title || label.starts_with(&format!("{title}, "));
        let rows = self.harness.query_all_by(move |node| {
            node.role() == Role::ListItem && node.label().is_some_and(|l| of_title(&l))
        });
        rows.last()
            .unwrap_or_else(|| panic!("no row {title}: {:#?}", self.texts()))
    }

    fn rows(&self) -> Vec<String> {
        let rows = self
            .harness
            .query_all_by(|node| node.role() == Role::ListItem);
        let mut rows: Vec<_> = rows
            .map(|row| (row.rect().top(), row.accesskit_node().label().unwrap()))
            .collect();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        let title = |label: String| label.split(", ").next().unwrap().to_owned();
        rows.into_iter().map(|(_, label)| title(label)).collect()
    }

    fn open(&mut self, title: &str) {
        self.row(title).click();
        self.steps();
    }

    fn click(&mut self, label: &str) {
        let nodes = self.harness.query_all_by_label(label);
        nodes.last().unwrap_or_else(|| panic!("no {label}")).click();
        self.steps();
    }

    fn menu(&mut self, row: &str, label: &str) {
        self.row(row).click_secondary();
        self.steps();
        self.click(label);
    }

    fn key(&mut self, modifiers: Modifiers, key: Key) {
        self.harness.key_press_modifiers(modifiers, key);
        self.steps();
    }

    fn type_text(&mut self, text: &str) {
        self.harness.event(Event::Text(text.to_owned()));
        self.steps();
    }

    fn click_with(&mut self, title: &str, modifiers: Modifiers) {
        self.row(title).click_modifiers(modifiers);
        self.steps();
    }

    fn queue(&self) -> Vec<String> {
        let app = self.app.borrow();
        let items = app.player().items().iter();
        items.map(|item| item.title.clone()).collect()
    }

    fn current(&self) -> Option<String> {
        let app = self.app.borrow();
        app.player().current().map(|track| track.title.clone())
    }

    fn playing(&self) -> bool {
        self.app.borrow().player().playing()
    }

    /// Lets a countdown of five seconds run out.
    fn wait_for_countdown(&mut self) {
        self.harness.run_steps(26);
    }

    fn picture(&mut self, name: &str) {
        let Some(folder) = pictures() else { return };
        self.harness.run_steps(8);
        let image = self.harness.render().unwrap();
        image.save(folder.join(name).with_extension("png")).unwrap();
    }

    fn restart(self) -> Rig {
        let Rig {
            harness, app, dir, ..
        } = self;
        app.borrow_mut().shutdown();
        drop((harness, app));
        start(dir, WINDOW)
    }
}

// ---- tests

#[test]
fn browsing_searching_and_going_back() {
    let mut rig = start(music_dir(), vec2(1280.0, 480.0));
    assert!(rig.has("Library\n26 tracks · 1 sources"));
    assert!(rig.has("8 artists"));
    assert_eq!(rig.rows()[0], "Cobalt Meadow");
    assert!(rig.has("Cobalt Meadow, 1 album · 2 tracks"));

    // An artist with one album leads to the album, others to their albums.
    rig.open("Cobalt Meadow");
    assert_eq!(rig.rows(), ["Soft Start", "Machine Dreams"]);
    assert!(rig.has("2024 · 2 tracks · 1:51"));
    rig.click("Back");
    rig.key(Modifiers::COMMAND, Key::F);
    rig.type_text("lanterns");
    assert!(rig.has("2 artists · matching “lanterns”"));
    rig.open("Northern Lanterns");
    assert!(rig.has("Northern Lanterns\n2 albums"));
    assert!(rig.has("Winter Signals, 2023 · 3 tracks"));
    rig.open("Glass Harbour");
    assert!(rig.has("Harbour Lights, 0:52"));
    rig.key(Modifiers::NONE, Key::Escape);
    assert!(rig.has("Northern Lanterns\n2 albums"));
    rig.key(Modifiers::ALT, Key::ArrowLeft);
    assert!(rig.has("2 artists · matching “lanterns”"));

    // The search stays for the albums; Escape clears it and does not leave the page.
    rig.click("Albums");
    assert!(rig.has("3 albums · matching “lanterns”"));
    rig.key(Modifiers::COMMAND, Key::F);
    rig.key(Modifiers::NONE, Key::Escape);
    assert!(rig.has("9 albums"));
    rig.key(Modifiers::COMMAND, Key::F);
    rig.type_text("no such thing");
    assert!(rig.has("Nothing matches"));
    rig.click("Clear search");

    // The way back keeps the scroll position; the open tab leads to the top.
    rig.row("Glass Harbour").focus();
    rig.steps();
    rig.key(Modifiers::NONE, Key::End);
    rig.steps();
    assert!(!rig.rows().contains(&"Glass Harbour".to_owned()));
    let before = rig.rows();
    rig.open("Winter Signals");
    let mouse = |pressed| Event::PointerButton {
        pos: Pos2::new(400.0, 300.0),
        button: PointerButton::Extra1,
        pressed,
        modifiers: Modifiers::NONE,
    };
    rig.harness.event(mouse(true));
    rig.harness.event(mouse(false));
    rig.steps();
    assert_eq!(rig.rows(), before);
    rig.click("Albums");
    rig.steps();
    assert_eq!(rig.rows()[0], "Glass Harbour");

    // The grid has the same albums and follows the arrow keys.
    rig.click("Show as a grid");
    rig.steps();
    let first = rig.row("Glass Harbour").rect();
    let second = rig.row("Lanterns in August").rect();
    assert_eq!(first.top(), second.top());
    rig.row("Lanterns in August").focus();
    rig.steps();
    rig.key(Modifiers::NONE, Key::ArrowDown);
    let focused = rig
        .harness
        .query_all_by(|node| node.role() == Role::ListItem && node.is_focused());
    let focused: Vec<_> = focused.map(|node| node.rect()).collect();
    assert_eq!(focused.len(), 1);
    assert_eq!(focused[0].left(), second.left());
    rig.key(Modifiers::NONE, Key::Enter);
    assert!(rig.has("Album"));
}

#[test]
fn playing_from_lists_and_menus() {
    let mut rig = start(music_dir(), WINDOW);
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.open("Paper Moons");
    rig.open("River Letters");
    let album = [
        "Paper Moons",
        "River Letters",
        "Kitchen Light",
        "Wander Home",
    ];
    assert_eq!(rig.queue(), album);
    assert_eq!(rig.current().as_deref(), Some("River Letters"));
    rig.listen(1500);
    assert!(rig.has("Mira Okonkwo-Lund · Paper Moons"));
    assert!(rig.has("Local"));
    assert!(rig.has("FLAC · 32 kbps"));
    rig.click("Repeat");
    rig.click("Shuffle");
    rig.steps();
    assert!(rig.has("FLAC · 32 kbps · Shuffle · Repeat all"));
    rig.click("Shuffle");
    rig.click("Repeat all");
    rig.click("Repeat one");
    assert_eq!(rig.app.borrow().player().repeat(), Repeat::Off);

    rig.menu("Wander Home", "Play next");
    rig.key(Modifiers::COMMAND, Key::Num1);
    rig.menu("Cobalt Meadow", "Add to queue");
    assert_eq!(
        rig.queue(),
        [
            "Paper Moons",
            "River Letters",
            "Wander Home",
            "Kitchen Light",
            "Wander Home",
            "Soft Start",
            "Machine Dreams"
        ]
    );
    rig.menu("Sable Orchard", "Play");
    assert_eq!(rig.queue(), ["Idle", "Slow Gears", "Diesel Lullaby"]);
    rig.menu("Sable Orchard", "Add to playlist…");
    assert!(rig.has("Add to playlist"));
    rig.key(Modifiers::NONE, Key::Escape);

    // The buttons and the menu of the pages.
    rig.open("Northern Lanterns");
    rig.click("Play all");
    assert_eq!(rig.queue().len(), 6);
    assert_eq!(rig.current().as_deref(), Some("Harbour Lights"));
    rig.click("Shuffle all");
    assert!(rig.app.borrow().player().shuffle());
    rig.click("Track menu");
    rig.click("Go to album");
    assert!(rig.has("Album"));
    rig.click("More actions");
    rig.click("Add to queue");
    assert_eq!(rig.queue().len(), 9);
}

#[test]
fn queue_edits_with_undo() {
    let mut rig = start(music_dir(), WINDOW);
    rig.key(Modifiers::COMMAND, Key::Num4);
    assert!(rig.has("The queue is empty"));
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.open("Paper Moons");
    rig.click("Play album");
    rig.key(Modifiers::COMMAND, Key::Num4);
    assert!(rig.has("Queue\n4 tracks"));
    let album = [
        "Paper Moons",
        "River Letters",
        "Kitchen Light",
        "Wander Home",
    ];
    assert_eq!(rig.rows(), album);

    rig.menu("Wander Home", "Play next");
    rig.menu("Kitchen Light", "Move up");
    let order = [
        "Paper Moons",
        "Wander Home",
        "Kitchen Light",
        "River Letters",
    ];
    assert_eq!(rig.queue(), order);
    rig.row("Kitchen Light").click_secondary();
    rig.steps();
    assert!(rig.has("Move up") && rig.has("Move down") && rig.has("Remove"));
    rig.key(Modifiers::NONE, Key::Escape);
    // By the grip at the end of the row.
    let from = rig.row("River Letters").rect();
    let grip = |rect: Rect| Pos2::new(rect.right() + 14.0, rect.center().y);
    let to = grip(rig.row("Wander Home").rect()) - vec2(0.0, 24.0);
    rig.harness.drag_at(grip(from));
    rig.steps();
    rig.harness.hover_at(to);
    rig.steps();
    rig.harness.drop_at(to);
    rig.steps();
    let order = [
        "Paper Moons",
        "River Letters",
        "Wander Home",
        "Kitchen Light",
    ];
    assert_eq!(rig.queue(), order);

    rig.menu("Wander Home", "Remove");
    rig.click("Undo");
    assert_eq!(rig.queue().len(), 4);
    rig.row("Wander Home").focus();
    rig.steps();
    rig.key(Modifiers::NONE, Key::Delete);
    // Another queue than the one the user saw.
    rig.click("Shuffle");
    rig.wait_for_countdown();
    let mut left = rig.queue();
    left.sort();
    assert_eq!(left, ["Kitchen Light", "Paper Moons", "River Letters"]);

    rig.click("More actions");
    rig.click("Save as playlist…");
    rig.type_text("Kept");
    rig.click("Save");
    assert_eq!(rig.app.borrow_mut().library().playlists()[0].count, 3);

    // A click plays the entry and leads back.
    rig.open("Kitchen Light");
    assert_eq!(rig.current().as_deref(), Some("Kitchen Light"));
    assert!(rig.has("Album"));
    rig.key(Modifiers::COMMAND, Key::Num4);
    rig.click("More actions");
    rig.click("Clear queue");
    rig.wait_for_countdown();
    assert!(rig.queue().is_empty() && rig.has("Album"));
}

#[test]
fn several_rows_at_once() {
    let mut rig = start(music_dir(), WINDOW);
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.click("More actions");
    rig.click("Select multiple");
    assert!(rig.has("Selected: 0") && !rig.has("More actions"));
    rig.open("Glass Harbour");
    rig.open("Paper Moons");
    rig.open("Glass Harbour");
    assert!(rig.has("Selected: 1"));
    // No menu in this mode.
    rig.row("Paper Moons").click_secondary();
    rig.steps();
    assert!(!rig.has("Play next"));
    rig.key(Modifiers::NONE, Key::Escape);
    assert!(!rig.has("Selected: 1") && rig.has("9 albums"));

    rig.click_with("Lanterns in August", Modifiers::COMMAND);
    rig.click_with("Paper Moons", Modifiers::SHIFT);
    assert!(rig.has("Selected: 4"));
    rig.key(Modifiers::COMMAND, Key::A);
    assert!(rig.has("Selected: 9"));
    rig.key(Modifiers::COMMAND, Key::F);
    rig.type_text("paper");
    assert!(!rig.has("Cancel"));

    rig.key(Modifiers::NONE, Key::Enter);
    rig.open("Paper Moons");
    rig.click_with("River Letters", Modifiers::COMMAND);
    rig.click("Add to playlist…");
    assert!(rig.has("Add to playlist") && !rig.has("Selected: 1"));
}

#[test]
fn playlists() {
    let mut rig = start(music_dir(), WINDOW);
    rig.key(Modifiers::COMMAND, Key::Num3);
    assert!(rig.has("No playlists yet"));
    rig.click("New playlist");
    rig.type_text("  Road trip ");
    // Leaves the field, then accepts.
    rig.key(Modifiers::NONE, Key::Enter);
    if rig.has("Save") {
        rig.key(Modifiers::NONE, Key::Enter);
    }
    assert!(rig.has("Road trip, 0 tracks") && rig.has("1 playlist"));
    rig.open("Road trip");
    assert!(rig.has("This playlist is empty"));

    let id = {
        let mut app = rig.app.borrow_mut();
        let library = app.library();
        let id = library.playlists()[0].id;
        let mut items = library.all_items();
        items.retain(|item| item.path.contains("Paper Moons"));
        let mut missing = items[0].clone();
        (missing.path, missing.title) = ("/gone.flac".into(), "Gone".into());
        items.insert(1, missing);
        assert!(library.add_to_playlist(id, &items));
        id
    };
    rig.steps();
    assert!(rig.has("Road trip\n5 tracks"));
    assert!(rig.has("Gone, Not in the library"));
    rig.open("Gone");
    assert!(rig.queue().is_empty());
    rig.open("River Letters");
    assert_eq!(rig.queue().len(), 4);
    assert_eq!(rig.current().as_deref(), Some("River Letters"));

    rig.menu("Wander Home", "Move up");
    rig.menu("Gone", "Remove");
    rig.wait_for_countdown();
    let order = [
        "Paper Moons",
        "River Letters",
        "Wander Home",
        "Kitchen Light",
    ];
    assert_eq!(rig.rows(), order);

    rig.click("More actions");
    rig.click("Export as M3U8");
    let file = rig.dir.path().join("exported").join("Road trip.m3u8");
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("Wander Home")
    );
    assert!(rig.has(&format!("Exported to {}", file.display())));

    rig.click("More actions");
    rig.click("Rename");
    rig.key(Modifiers::COMMAND, Key::A);
    rig.type_text("Night drive");
    rig.click("Save");
    assert!(rig.has("Night drive\n4 tracks"));

    rig.click("More actions");
    rig.click("Delete playlist");
    rig.click("Undo");
    rig.click("More actions");
    rig.click("Delete playlist");
    rig.wait_for_countdown();
    assert!(rig.has("No playlists yet"));
    assert_eq!(rig.app.borrow_mut().library().playlist_name(id), None);
}

#[test]
fn keys_volume_and_restart() {
    let mut rig = start(music_dir(), WINDOW);
    rig.key(Modifiers::COMMAND, Key::Num2);
    // While typing, a space is a space.
    rig.key(Modifiers::COMMAND, Key::F);
    rig.type_text("paper");
    rig.key(Modifiers::NONE, Key::Space);
    rig.key(Modifiers::NONE, Key::Enter);
    rig.open("Paper Moons");
    rig.open("Paper Moons");
    rig.listen(500);
    assert!(rig.playing());
    // The clicked row has the focus, but the space bar belongs to the player.
    rig.key(Modifiers::NONE, Key::Space);
    assert!(!rig.playing());
    assert_eq!(rig.current().as_deref(), Some("Paper Moons"));
    rig.key(Modifiers::COMMAND, Key::ArrowRight);
    assert_eq!(rig.current().as_deref(), Some("River Letters"));
    rig.key(Modifiers::COMMAND, Key::ArrowLeft);
    assert_eq!(rig.current().as_deref(), Some("Paper Moons"));
    rig.listen(200);
    rig.key(Modifiers::SHIFT, Key::ArrowRight);
    let position = rig.app.borrow().player().position_ms();
    assert!((10_000..12_000).contains(&position), "{position}");

    for _ in 0..4 {
        rig.key(Modifiers::COMMAND, Key::ArrowDown);
    }
    let volume = |rig: &Rig| rig.app.borrow().player().volume();
    assert!((volume(&rig) - 0.8).abs() < 0.01);
    rig.click("Mute");
    assert_eq!(volume(&rig), 0.0);
    rig.click("Unmute");
    assert!((volume(&rig) - 0.8).abs() < 0.01);

    // Paused: nothing asks for another frame.
    rig.key(Modifiers::NONE, Key::Space);
    let deadline = Instant::now() + LONG;
    loop {
        rig.harness.step();
        let output = rig.harness.output().viewport_output.get(&ViewportId::ROOT);
        if output.unwrap().repaint_delay > Duration::from_secs(3600) {
            break;
        }
        assert!(Instant::now() < deadline, "the paused player keeps drawing");
    }

    // The mini player and back.
    rig.click("Mini player");
    assert!(rig.has("Open the main window") && !rig.has("Albums"));
    rig.click("Open the main window");
    assert!(rig.has("Albums"));

    let mut rig = rig.restart();
    assert_eq!(rig.queue().len(), 4);
    assert_eq!(rig.current().as_deref(), Some("Paper Moons"));
    assert!(!rig.playing());
    let app = rig.app.borrow();
    assert!(app.player().position_ms() >= 10_000);
    assert!((app.player().volume() - 0.8).abs() < 0.01);
    drop(app);
    rig.key(Modifiers::NONE, Key::Space);
    assert!(rig.playing());
}

#[test]
fn lyrics_take_the_place_of_the_cover() {
    let mut rig = start(music_dir(), WINDOW);
    let setting = |rig: &Rig| {
        let mut app = rig.app.borrow_mut();
        app.library().settings().now_playing_lyrics
    };
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.open("Paper Moons");
    rig.open("River Letters");
    // A track without lyrics: the empty state, until the next track.
    rig.click("Show lyrics");
    assert!(rig.has("Show cover") && !setting(&rig));
    rig.wait("the answer", |rig| rig.has("No lyrics found"));
    rig.open("Kitchen Light");
    assert!(rig.has("Show lyrics") && !rig.has("No lyrics found"));

    // A click on the cover shows the lyrics, once they are there, for good.
    rig.open("Paper Moons");
    let deadline = Instant::now() + LONG;
    while !rig.has("Show cover") {
        assert!(Instant::now() < deadline);
        let button = rig.harness.get_by_label("Show lyrics").rect();
        let cover = button.center_top() - vec2(0.0, 80.0);
        rig.harness.drag_at(cover);
        rig.harness.drop_at(cover);
        rig.steps();
    }
    assert!(setting(&rig));
    rig.steps();
    assert!(rig.has("Set it on the water, let the current choose"));
    rig.open("River Letters");
    assert!(rig.has("Show lyrics"));
    rig.open("Paper Moons");
    rig.wait("the lyrics", |rig| rig.has("Show cover"));
    let line = "Set it on the water, let the current choose";
    let line = rig.harness.get_by_label(line).rect().center();
    rig.harness.drag_at(line);
    rig.harness.drop_at(line);
    rig.steps();
    assert!(rig.has("Show lyrics") && !setting(&rig));
}

#[test]
fn small_window_and_idle_mini_player() {
    let rig = start(empty_dir(), shell::MIN_SIZE);
    assert!(rig.has("No music sources yet"));
    let mut rig = {
        rig.app.borrow_mut().shutdown();
        drop(rig);
        start(music_dir(), shell::MIN_SIZE)
    };
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.open("Glass Harbour");
    rig.click("Play album");
    let bar = "Now playing, Harbour Lights, Northern Lanterns";
    rig.click(bar);
    assert!(rig.has("Now playing") && !rig.has("Album"));
    rig.key(Modifiers::NONE, Key::Escape);
    assert!(rig.has("Album"));
    rig.click(bar);
    rig.click("Track menu");
    rig.click("Show queue");
    assert!(rig.has("Queue\n3 tracks"));
    rig.click("More actions");
    rig.click("Clear queue");
    rig.wait_for_countdown();

    rig.app.borrow_mut().open_mini(&rig.harness.ctx, WINDOW);
    rig.steps();
    assert!(rig.has("26 tracks · 1 sources"));
    rig.click("Shuffle all");
    assert_eq!(rig.queue().len(), 26);
    assert!(rig.playing() && rig.has("Pause"));
}

/// Pictures for a look by eye, next to the screenshots of the phone app.
#[test]
fn gallery() {
    if pictures().is_none() {
        return;
    }
    let mut rig = start(music_dir(), WINDOW);
    rig.picture("artists-empty-player");
    {
        let mut app = rig.app.borrow_mut();
        let library = app.library();
        for (name, artists) in [
            ("Late evening", ["Sable Orchard", "Mira Okonkwo-Lund"]),
            ("Road trip", ["Cobalt Meadow", "The Velvet Anchors"]),
        ] {
            let id = library.create_playlist(name).unwrap();
            for artist in artists {
                let items = library.artist_items(artist);
                library.add_to_playlist(id, &items);
            }
        }
    }
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.open("Paper Moons");
    rig.open("Paper Moons");
    rig.listen(27_000);
    rig.picture("album");
    rig.row("River Letters").click_secondary();
    rig.picture("album-menu");
    rig.key(Modifiers::NONE, Key::Escape);
    rig.app.borrow_mut().library().set_now_playing_lyrics(true);
    rig.wait("the lyrics", |rig| rig.has("Show cover"));
    rig.picture("album-lyrics");
    rig.click("Show cover");
    rig.key(Modifiers::COMMAND, Key::Num1);
    rig.picture("artists");
    rig.open("Northern Lanterns");
    rig.picture("artist");
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.picture("albums");
    rig.click_with("Midnight Cartography", Modifiers::COMMAND);
    rig.click_with("Orbit Hymns", Modifiers::SHIFT);
    rig.picture("albums-selection");
    rig.key(Modifiers::NONE, Key::Escape);
    rig.key(Modifiers::COMMAND, Key::F);
    rig.type_text("lanterns");
    rig.picture("albums-search");
    rig.key(Modifiers::NONE, Key::Escape);
    rig.click("Show as a grid");
    rig.picture("albums-grid");
    rig.key(Modifiers::COMMAND, Key::Num3);
    rig.picture("playlists");
    rig.click("New playlist");
    rig.type_text("Öinen ajelu");
    rig.picture("playlist-name");
    rig.click("Cancel");
    rig.open("Late evening");
    rig.click("More actions");
    rig.picture("playlist-menu");
    rig.click("Export as M3U8");
    rig.picture("playlist");
    rig.key(Modifiers::COMMAND, Key::Num4);
    rig.picture("queue");
    rig.menu("Kitchen Light", "Remove");
    rig.picture("queue-undo");
    rig.click("Undo");
    rig.click("Mini player");
    rig.harness.set_size(shell::MINI_SIZE);
    rig.picture("mini");
    rig.click("Open the main window");
    rig.harness.set_size(shell::MIN_SIZE);
    rig.steps();
    rig.picture("small-queue");
    rig.key(Modifiers::COMMAND, Key::Num2);
    rig.picture("small-albums");
    rig.click("Now playing, Paper Moons, Mira Okonkwo-Lund");
    rig.picture("small-now-playing");
    rig.harness.set_size(vec2(760.0, 900.0));
    rig.steps();
    rig.picture("narrow-now-playing");
}
