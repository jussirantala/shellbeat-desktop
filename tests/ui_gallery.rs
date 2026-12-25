//! Renders the widgets and the shell with sample data and saves the images for a look by eye.
//! Set `SHELLBEAT_GALLERY` to a directory to keep them; without a GPU the tests skip themselves.
//! Nothing compares pixels.

use eframe::egui::{
    Color32, ColorImage, Context, Key, Modifiers, Pos2, Rect, ScrollArea, TextureHandle,
    TextureOptions, Ui, UiBuilder, Vec2, load::SizedTexture, pos2, vec2,
};
use egui_kittest::{Harness, kittest::Queryable, wgpu::WgpuTestRenderer};
use shellbeat::model::Repeat;
use shellbeat::playback::{Command, format_time};
use shellbeat::ui::shell::{self, Action, Content, NowPlaying, Page, Shell};
use shellbeat::ui::widgets::{self, Art, Lead, RowState};
use shellbeat::ui::{background, icons::Icon, theme};
use std::path::PathBuf;
use std::sync::Arc;

const ALBUMS: [(&str, &str, [u32; 2]); 9] = [
    (
        "Glass Harbour",
        "Northern Lanterns · 2019",
        [0x2a6f97, 0x7fd0e0],
    ),
    (
        "Lanterns in August",
        "Juniper Quill · 2014",
        [0x6d9a4a, 0xc4d987],
    ),
    (
        "Midnight Cartography",
        "Tomás Verhaag · 2021",
        [0x3a2c1c, 0xb58a35],
    ),
    (
        "Orbit Hymns",
        "Dr. Halcyon Reed · 2025",
        [0x2c2942, 0x9a90bd],
    ),
    (
        "Paper Moons",
        "Mira Okonkwo-Lund · 2016",
        [0x9c4428, 0xcf9450],
    ),
    (
        "Quiet Engines",
        "Sable Orchard · 2020",
        [0x80584a, 0xd0a184],
    ),
    (
        "Salt & Static",
        "The Velvet Anchors · 2017",
        [0x1c5a60, 0xc26a5c],
    ),
    (
        "Soft Machines",
        "Cobalt Meadow · 2024",
        [0x6d1f87, 0x4fa9c9],
    ),
    (
        "Winter Signals",
        "Northern Lanterns · 2023",
        [0x43186d, 0xc25bb5],
    ),
];
const TRACKS: [(&str, &str); 4] = [
    ("Paper Moons", "0:45"),
    ("River Letters", "1:10"),
    ("Kitchen Light", "1:09"),
    ("Wander Home", "1:02"),
];
const LYRICS: [&str; 8] = [
    "Folded up a moon from yesterday's news",
    "Set it on the water, let the current choose",
    "Every little crease is a promise I made",
    "Fading in the lamplight, softly unafraid",
    "Carry me, paper moon, over the hill",
    "The night is wide but the morning is still",
    "Sing me the names of the streets that we knew",
    "I'll follow your glow till the sky turns blue",
];

fn cover(ctx: &Context, colors: [u32; 2]) -> TextureHandle {
    const SIDE: usize = 160;
    let [from, to] = colors.map(|c| {
        let [_, r, g, b] = c.to_be_bytes();
        Color32::from_rgb(r, g, b)
    });
    let pixels = (0..SIDE * SIDE).map(|i| {
        let (x, y) = ((i % SIDE) as f32 / 160.0, (i / SIDE) as f32 / 160.0);
        let disc = pos2(x, y).distance(pos2(0.3, 0.25)) < 0.28;
        let peak = (x - 0.62).abs() * 1.3 < y - 0.12 && y < 0.7;
        let shade = y * 0.35 + if disc { 0.35 } else { 0.0 } + if peak { 0.4 } else { 0.0 };
        let color = from.lerp_to_gamma(to, shade.min(1.0));
        if y > 0.7 {
            color.lerp_to_gamma(Color32::BLACK, 0.4)
        } else {
            color
        }
    });
    let image = ColorImage::new([SIDE; 2], pixels.collect());
    ctx.load_texture("cover", image, TextureOptions::LINEAR)
}

struct Sample {
    covers: Vec<TextureHandle>,
    now: NowPlaying,
    shell: Shell,
    filter: String,
    on: [bool; 3],
    quality: usize,
    grid: bool,
    album: bool,
    menu: bool,
    actions: Vec<Action>,
}

impl Sample {
    fn new(ctx: &Context) -> Self {
        let covers: Vec<_> = ALBUMS.iter().map(|(.., c)| cover(ctx, *c)).collect();
        let now = NowPlaying {
            has_track: true,
            cover: Some(SizedTexture::from_handle(&covers[4])),
            title: "Paper Moons".into(),
            artist: "Mira Okonkwo-Lund".into(),
            album: "Paper Moons".into(),
            source: "Local".into(),
            details: "FLAC · 191 kbps".into(),
            position_ms: 25_000,
            duration_ms: 45_000,
            playing: true,
            seekable: true,
            has_previous: true,
            has_next: true,
            volume: 0.7,
            library_status: "32 tracks · 1 sources".into(),
            can_shuffle_all: true,
            ..Default::default()
        };
        Self {
            covers,
            now,
            shell: Shell::default(),
            filter: String::new(),
            on: [true, true, false],
            quality: 1,
            grid: false,
            album: false,
            menu: false,
            actions: Vec::new(),
        }
    }

    fn show(&mut self, ui: &mut Ui) {
        let mut shell = std::mem::take(&mut self.shell);
        let now = self.now.clone();
        let actions = shell.show(ui, &now, self);
        self.actions.extend(actions);
        self.shell = shell;
    }

    fn art(&self, i: usize) -> Art {
        Art::Image(SizedTexture::from_handle(&self.covers[i]))
    }

    fn library(&mut self, ui: &mut Ui) {
        widgets::page_header(ui, "Library", "32 tracks · 1 sources");
        widgets::search_field(ui, &mut self.filter, "Artist, album or track");
        widgets::tabs(ui, &["Artists", "Albums", "Playlists"], 1);
        if self.grid {
            ScrollArea::vertical().show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    for (i, (title, subtitle, _)) in ALBUMS.iter().enumerate() {
                        let state = RowState::default();
                        widgets::media_tile(ui, 150.0, self.art(i), title, subtitle, state);
                    }
                });
            });
            return;
        }
        widgets::virtual_list(ui, "albums", 9, theme::MEDIA_ROW, None, |ui, i| {
            let (title, subtitle, _) = ALBUMS[i];
            let state = RowState {
                selected: (2..4).contains(&i),
                ..Default::default()
            };
            widgets::media_row(ui, self.art(i), title, subtitle, state)
        });
    }

    fn album(&mut self, ui: &mut Ui) {
        widgets::page_header(ui, "Album", "");
        ui.horizontal(|ui| {
            ui.add_space(theme::MARGIN);
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(94.0), eframe::egui::Sense::hover());
            self.art(4).paint(ui.painter(), rect);
            ui.vertical(|ui| {
                ui.add_space(16.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                let title = eframe::egui::RichText::new("Paper Moons").size(theme::LARGE_SIZE);
                ui.label(title.color(theme::HIGHLIGHT));
                ui.label("Mira Okonkwo-Lund");
                ui.weak("2016 · 4 tracks · 4:06");
            });
        });
        ui.add_space(20.0);
        for (i, (title, length)) in TRACKS.iter().enumerate() {
            let number = format!("{:02}", i + 1);
            let state = RowState::default();
            let row = widgets::track_row(ui, Lead::Text(&number), title, "", length, state);
            widgets::context_menu(&row, |ui| {
                for entry in [
                    "Play",
                    "Play next",
                    "Add to queue",
                    "Add to playlist…",
                    "Download",
                ] {
                    self.menu |= widgets::menu_item(ui, entry);
                }
            });
        }
    }

    fn queue(&mut self, ui: &mut Ui) {
        widgets::page_header(ui, "Queue", "4 tracks");
        widgets::reorder_list(ui, "queue", 4, theme::TRACK_ROW, None, |ui, i| {
            let number = (i + 1).to_string();
            let lead = if i == 1 {
                Lead::Equaliser { running: false }
            } else {
                Lead::Text(&number)
            };
            let state = RowState {
                current: i == 1,
                unavailable: i == 3,
                ..Default::default()
            };
            widgets::track_row(ui, lead, TRACKS[i].0, "Mira Okonkwo-Lund", "", state)
        });
    }

    fn sources(&mut self, ui: &mut Ui) {
        widgets::page_header(ui, "Sources", "");
        let cards = [
            (
                "SFTP servers",
                "Home server",
                "25500 tracks · 2026-12-22 10:08",
            ),
            ("Local folders", "Music", "Local"),
        ];
        for (i, (section, name, status)) in cards.into_iter().enumerate() {
            widgets::section_header(ui, section);
            eframe::egui::Frame::new()
                .inner_margin(eframe::egui::Margin::symmetric(theme::MARGIN as i8, 0))
                .show(ui, |ui| {
                    widgets::card(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width() - 60.0);
                                ui.label(name);
                                ui.small(status);
                            });
                            widgets::switch_dot(ui, &mut self.on[i], name);
                        });
                    });
                });
        }
    }

    fn settings(&mut self, ui: &mut Ui) {
        widgets::page_header(ui, "Playback preferences", "");
        widgets::section_header(ui, "Streaming quality");
        let modes = ["Original", "Data saver"];
        widgets::combo(ui, "Quality", &modes, &mut self.quality);
        let presets = ["High · 128 kbps · about 58 MB/h"];
        widgets::combo(ui, "Data saver sound quality", &presets, &mut 0);
        let about = "Local copies always win over SFTP copies. Otherwise, prefer lossless audio, then higher bitrate, then higher sample rate.";
        widgets::switch(ui, &mut self.on[0], "Hide duplicates", about);
        widgets::section_header(ui, "Online features");
        let covers = "Sends artist and album names to MusicBrainz and the Cover Art Archive for albums without a cover.";
        widgets::switch(ui, &mut self.on[1], "Cover art lookup", covers);
        widgets::switch(ui, &mut self.on[2], "Online lyrics", "Off by default.");
    }
}

impl Content for Sample {
    fn page(&mut self, ui: &mut Ui, page: Page) {
        match page {
            Page::Albums if self.album => self.album(ui),
            Page::Queue => self.queue(ui),
            Page::Sources => self.sources(ui),
            Page::Settings => self.settings(ui),
            Page::Playlists => {
                widgets::page_header(ui, "Playlists", "");
                widgets::empty_state(ui, "No playlists yet", "Use New playlist to create one");
            }
            _ => self.library(ui),
        }
    }

    fn lyrics(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            for (i, line) in LYRICS.iter().enumerate() {
                let color = if i == 6 {
                    theme::HIGHLIGHT
                } else {
                    theme::SECONDARY
                };
                ui.colored_label(color, *line);
            }
        });
    }

    fn track_menu(&mut self, ui: &mut Ui) {
        self.menu |= widgets::menu_item(ui, "Go to album");
    }
}

/// The test harness adds a margin that the real window does not have.
fn whole_window(ui: &mut Ui) -> Ui {
    ui.set_clip_rect(ui.ctx().content_rect());
    ui.new_child(UiBuilder::new().max_rect(ui.ctx().content_rect()))
}

/// None without a graphics adapter, as on some CI runners.
fn renderer() -> Option<WgpuTestRenderer> {
    let renderer = std::panic::catch_unwind(WgpuTestRenderer::new).ok();
    if renderer.is_none() {
        eprintln!("skipped: no graphics adapter");
    }
    renderer
}

fn setup(ctx: &Context) {
    theme::apply(ctx);
    let fonts = egui_system_font_provider::SystemFontProvider::new();
    ctx.add_font_provider(Arc::new(fonts));
}

fn harness<'a>(size: Vec2, mut show: impl FnMut(&mut Ui, &mut Sample) + 'a) -> Harness<'a> {
    let mut sample = None;
    Harness::builder()
        .with_size(size)
        .with_context_setup(setup)
        .build_ui(move |ui| {
            let sample = sample.get_or_insert_with(|| Sample::new(ui.ctx()));
            show(&mut whole_window(ui), sample);
        })
}

/// Renders `show`, after `act` has prepared the state, and saves the picture as `name`.png.
fn picture(
    name: &str,
    size: Vec2,
    show: impl FnMut(&mut Ui, &mut Sample),
    act: impl FnOnce(&mut Harness),
) {
    let Some(renderer) = renderer() else {
        return;
    };
    let mut show = show;
    let mut sample = None;
    let mut harness = Harness::builder()
        .with_size(size)
        .with_pixels_per_point(2.0)
        .with_context_setup(setup)
        .renderer(renderer)
        .build_ui(|ui| {
            let sample = sample.get_or_insert_with(|| Sample::new(ui.ctx()));
            show(&mut whole_window(ui), sample);
        });
    harness.run_steps(3);
    act(&mut harness);
    let image = harness.render().expect("render");
    assert_eq!(image.dimensions(), (size.x as u32 * 2, size.y as u32 * 2));
    let first = image.get_pixel(0, 0);
    assert!(image.pixels().any(|p| p != first), "{name} is blank");
    let dir = std::env::var_os("SHELLBEAT_GALLERY")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
    image
        .save(dir.join(name).with_extension("png"))
        .expect("save");
}

const WINDOW: Vec2 = vec2(1280.0, 800.0);

fn page(name: &str, size: Vec2, page: Page, mut change: impl FnMut(&mut Sample)) {
    let show = |ui: &mut Ui, sample: &mut Sample| {
        sample.shell.page = page;
        change(sample);
        sample.show(ui);
    };
    picture(name, size, show, |_| {});
}

#[test]
fn shell_pages() {
    page("shell-library", WINDOW, Page::Artists, |_| {});
    page("shell-grid", WINDOW, Page::Albums, |s| s.grid = true);
    page("shell-lyrics", WINDOW, Page::Albums, |s| {
        s.album = true;
        s.shell.lyrics = true;
    });
    page("shell-queue", WINDOW, Page::Queue, |s| {
        s.now.shuffle = true;
        s.now.repeat = Repeat::One;
    });
    page("shell-sources", WINDOW, Page::Sources, |_| {});
    page("shell-settings", WINDOW, Page::Settings, |_| {});
    page("shell-empty", WINDOW, Page::Playlists, |s| {
        s.now.has_track = false
    });
    page("shell-minimum", shell::MIN_SIZE, Page::Artists, |_| {});
    let narrow = vec2(800.0, 700.0);
    page("shell-now-playing", narrow, Page::Artists, |s| {
        s.shell.now_playing = true
    });
    // The proportions of the phone, for a comparison side by side.
    let phone = vec2(351.0, 773.0);
    for (name, show) in [
        ("phone-library", Sample::library as fn(&mut Sample, &mut Ui)),
        ("phone-album", Sample::album),
        ("phone-queue", Sample::queue),
        ("phone-sources", Sample::sources),
        ("phone-settings", Sample::settings),
    ] {
        let show = |ui: &mut Ui, sample: &mut Sample| {
            background::paint(ui.painter(), ui.max_rect());
            background::paint_strip(ui.painter(), ui.max_rect());
            show(sample, ui);
        };
        picture(name, phone, show, |_| {});
    }
}

#[test]
fn mini_player() {
    let size = shell::MINI_SIZE;
    let mini = |ui: &mut Ui, now: &NowPlaying| {
        shell::show_mini(ui, now);
    };
    picture("mini-cover", size, |ui, s| mini(ui, &s.now), |_| {});
    let note = |ui: &mut Ui, s: &mut Sample| {
        s.now.cover = None;
        s.now.playing = false;
        mini(ui, &s.now);
    };
    picture("mini-note", size, note, |_| {});
    let idle = |ui: &mut Ui, s: &mut Sample| {
        s.now.has_track = false;
        mini(ui, &s.now);
    };
    picture("mini-idle", size, idle, |_| {});
}

#[test]
fn menus_and_notices() {
    let album = |ui: &mut Ui, s: &mut Sample| {
        s.shell.page = Page::Albums;
        s.album = true;
        s.show(ui);
    };
    picture("context-menu", WINDOW, album, |harness| {
        harness
            .get_by_label_contains("River Letters")
            .click_secondary();
        harness.run_steps(8);
        harness.get_by_label("Add to queue").hover();
        harness.run_steps(8);
    });
    let mut name = String::from("Öinen ajelu");
    let dialog = move |ui: &mut Ui, s: &mut Sample| {
        s.show(ui);
        widgets::dialog(ui.ctx(), "New playlist", "Save", "Cancel", |ui| {
            widgets::text_field(ui, "Playlist name", &mut name, "", false);
            !name.is_empty()
        });
    };
    picture("dialog", WINDOW, dialog, |harness| harness.run_steps(8));
    let mut undo = widgets::UndoBar::new("Clearing queue");
    let undo = move |ui: &mut Ui, s: &mut Sample| {
        s.show(ui);
        undo.show(ui.ctx(), shell::PLAYER_BAR);
    };
    picture("undo", WINDOW, undo, |harness| harness.run_steps(8));
    let mut toasts = widgets::Toasts::default();
    toasts.push("Added to queue");
    let toast = move |ui: &mut Ui, s: &mut Sample| {
        s.show(ui);
        toasts.show(ui.ctx(), shell::PLAYER_BAR);
    };
    picture("toast", WINDOW, toast, |harness| harness.run_steps(8));
}

#[test]
fn widget_sheet() {
    let sheet = |ui: &mut Ui, s: &mut Sample| {
        background::paint(ui.painter(), ui.max_rect());
        background::paint_strip(ui.painter(), ui.max_rect());
        ui.add_space(20.0);
        ui.horizontal_wrapped(|ui| {
            for icon in Icon::ALL {
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::splat(56.0), eframe::egui::Sense::hover());
                icon.paint(ui.painter(), rect.shrink(8.0), Color32::WHITE);
            }
            for icon in [Icon::Play, Icon::Pause, Icon::Next, Icon::Note] {
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::splat(56.0), eframe::egui::Sense::hover());
                icon.paint_filled(ui.painter(), rect.shrink(8.0), Color32::WHITE);
            }
        });
        ui.horizontal(|ui| {
            ui.set_height(60.0);
            ui.add_space(20.0);
            widgets::spinner(ui, 32.0);
            widgets::wide_button(ui, "Show lyrics");
            let _ = ui.button("Browse…");
            ui.add_enabled(false, eframe::egui::Button::new("Disabled"));
            for on in [true, false] {
                let button = widgets::IconButton::new(Icon::Shuffle, "Shuffle");
                ui.add(button.toggle(on).size(44.0));
            }
        });
        ui.horizontal(|ui| {
            for running in [true, false] {
                let (_, rect) = ui.allocate_space(vec2(40.0, 26.0));
                widgets::equaliser(
                    ui,
                    Rect::from_center_size(rect.center(), vec2(16.0, 13.0)),
                    running,
                );
            }
        });
        let time = |seconds: f32| format_time((seconds * 1000.0) as u64);
        widgets::GlowSlider::new("Position", 25.0, 45.0)
            .describe(&time)
            .show(ui);
        for (i, title) in [
            "Yö tähtien alla, Åland, Мир и любовь, Αθήνα",
            "東京の夜 · 春天在哪里 · 서울의 밤",
            "A very long track title that does not fit into the width of one row and must be shortened with an ellipsis instead of overflowing",
        ]
        .into_iter()
        .enumerate()
        {
            let state = RowState {
                current: i == 1,
                ..Default::default()
            };
            widgets::track_row(ui, Lead::Art(s.art(i)), title, "Artist", "3:21", state);
        }
        widgets::media_row(
            ui,
            Art::Icon(Icon::Playlist),
            "Road trip",
            "12 tracks",
            RowState::default(),
        );
        widgets::media_row(
            ui,
            Art::Icon(Icon::Note),
            "No cover",
            "Unknown artist",
            RowState::default(),
        );
        ui.add_space(8.0);
        eframe::egui::Frame::new().inner_margin(18).show(ui, |ui| {
            let mut host = String::from("music.example");
            widgets::text_field(ui, "Host", &mut host, "", false);
        });
    };
    picture("widgets", vec2(760.0, 800.0), sheet, |harness| {
        harness.get_by_label_contains("Road trip").focus();
        harness.run_steps(2);
    });
    let quality = |ui: &mut Ui, s: &mut Sample| {
        s.shell.page = Page::Settings;
        s.show(ui);
    };
    picture("combo", vec2(900.0, 640.0), quality, |harness| {
        harness.get_by_label("Quality").click();
        harness.run_steps(8);
    });
}

/// The first name must be drawn by the bundled fonts, the others by the fonts of the system.
#[test]
fn track_names_have_glyphs() {
    let mut harness = harness(vec2(400.0, 200.0), |ui, _| {
        ui.label("Yö tähtien alla, Ålesund, Мир, Αθήνα");
        ui.label("東京の夜 春天在哪里 서울의 밤");
    });
    harness.run_steps(3);
    let missing = |text: &str| {
        harness.ctx.fonts_mut(|fonts| {
            let mut has = |c| fonts.has_glyph(&theme::light(17.0), c);
            text.chars().filter(|c| !has(*c)).collect::<String>()
        })
    };
    assert_eq!(missing("Yöäå ÅМирАθήνα"), "");
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        assert_eq!(missing("東京の夜春天在哪里서울의밤"), "");
    }
}

#[test]
fn slider_reports_preview_then_commit() {
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let log = events.clone();
    let mut harness = harness(vec2(228.0, 60.0), move |ui, _| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        let slider = widgets::GlowSlider::new("Position", 50.0, 100.0).step(5.0);
        let output = slider.width(228.0).show(ui);
        let mut log = log.borrow_mut();
        log.extend(output.preview.map(|value| ("preview", value.round())));
        log.extend(output.committed.map(|value| ("commit", value.round())));
    });
    harness.run();
    let rect = harness.get_by_label("Position").rect();
    let at = |share: f32| Pos2::new(rect.left() + 14.0 + 200.0 * share, rect.center().y);
    harness.drag_at(at(0.5));
    harness.run();
    harness.hover_at(at(0.8));
    harness.run();
    assert_eq!(events.borrow().last(), Some(&("preview", 80.0)));
    harness.drop_at(at(0.8));
    harness.run();
    let commits = |events: &[(&str, f32)]| -> Vec<f32> {
        let commits = events.iter().filter(|(kind, _)| *kind == "commit");
        commits.map(|(_, value)| *value).collect()
    };
    assert_eq!(commits(&events.borrow()), [80.0]);

    events.borrow_mut().clear();
    harness.get_by_label("Position").focus();
    harness.run();
    harness.key_press(Key::ArrowRight);
    harness.run();
    harness.key_press(Key::Home);
    harness.run();
    harness.get_by_label("Position").set_value_accesskit(12.0);
    harness.run();
    assert_eq!(commits(&events.borrow()), [55.0, 0.0, 12.0]);
}

#[test]
fn long_list_draws_visible_rows_and_keeps_keyboard_focus() {
    let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = drawn.clone();
    let mut harness = harness(vec2(400.0, 500.0), move |ui, _| {
        count.set(0);
        widgets::virtual_list(ui, "tracks", 25_000, theme::TRACK_ROW, None, |ui, i| {
            count.set(count.get() + 1);
            let state = RowState::default();
            widgets::track_row(ui, Lead::Text(""), &format!("Track {i}"), "", "", state)
        });
    });
    harness.run();
    assert!((10..15).contains(&drawn.get()), "{} rows", drawn.get());
    harness.get_by_label("Track 0").focus();
    harness.run();
    let mut expect = |key: Key, label: &str| {
        harness.key_press(key);
        harness.run();
        let row = harness.get_by_label(label);
        assert!(row.is_focused(), "{label}");
        let window = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 500.0));
        assert!(
            window.expand(0.5).contains_rect(row.rect()),
            "{label} {:?}",
            row.rect()
        );
    };
    expect(Key::ArrowDown, "Track 1");
    for i in 1..20 {
        expect(Key::ArrowDown, &format!("Track {}", i + 1));
    }
    expect(Key::ArrowUp, "Track 19");
    expect(Key::End, "Track 24999");
    expect(Key::ArrowDown, "Track 24999");
    expect(Key::PageUp, "Track 24989");
    expect(Key::Home, "Track 0");
}

#[test]
fn rows_reorder_by_drag_and_by_key() {
    let order = std::rc::Rc::new(std::cell::RefCell::new(vec!["a", "b", "c", "d"]));
    let rows = order.clone();
    let mut harness = harness(vec2(300.0, 300.0), move |ui, _| {
        let mut rows = rows.borrow_mut();
        let row = |ui: &mut Ui, i: usize| {
            let state = RowState::default();
            widgets::track_row(ui, Lead::Text(""), rows[i], "", "", state)
        };
        if let Some((from, to)) = widgets::reorder_list(ui, "queue", 4, 50.0, None, row) {
            let row = rows.remove(from);
            rows.insert(to, row);
        }
    });
    harness.run();
    let grip = |i: f32| pos2(275.0, 50.0 * i + 25.0);
    let mut drag = |from: f32, to: Pos2| {
        harness.drag_at(grip(from));
        harness.run();
        harness.hover_at(to);
        harness.run_steps(3);
        harness.drop_at(to);
        harness.run();
    };
    drag(0.0, pos2(270.0, 145.0));
    assert_eq!(*order.borrow(), ["b", "c", "a", "d"]);
    drag(3.0, pos2(270.0, 5.0));
    assert_eq!(*order.borrow(), ["d", "b", "c", "a"]);
    drag(1.0, pos2(270.0, 80.0));
    assert_eq!(*order.borrow(), ["d", "b", "c", "a"]);

    let grips = || "Drag to reorder";
    harness.get_all_by_label(grips()).next().unwrap().focus();
    harness.run();
    for expected in [["b", "d", "c", "a"], ["b", "c", "d", "a"]] {
        harness.key_press(Key::ArrowDown);
        harness.run();
        assert_eq!(*order.borrow(), expected);
    }
}

#[test]
fn context_menu_opens_from_the_keyboard() {
    let chosen = std::rc::Rc::new(std::cell::Cell::new(false));
    let choice = chosen.clone();
    let mut harness = harness(vec2(400.0, 300.0), move |ui, _| {
        let state = RowState::default();
        let row = widgets::track_row(ui, Lead::Text("1"), "Song", "", "", state);
        widgets::context_menu(&row, |ui| {
            choice.set(choice.get() | widgets::menu_item(ui, "Play next"));
        });
    });
    harness.run();
    harness.get_by_label("Song").focus();
    harness.run();
    harness.key_press_modifiers(Modifiers::SHIFT, Key::F10);
    harness.run();
    harness.get_by_label("Play next");
    harness.key_press(Key::ArrowDown);
    harness.run();
    harness.key_press(Key::Enter);
    harness.run();
    assert!(chosen.get());
    assert!(harness.query_by_label("Play next").is_none());
}

#[test]
fn undo_bar_finishes_or_is_undone() {
    use widgets::{Countdown, UndoBar};
    for undo in [true, false] {
        let result = std::rc::Rc::new(std::cell::Cell::new(None));
        let output = result.clone();
        let mut bar = Some(UndoBar::new("Removing"));
        let mut harness = harness(vec2(500.0, 300.0), move |ui, _| {
            if let Some(end) = bar.as_mut().and_then(|bar| bar.show(ui.ctx(), 0.0)) {
                output.set(Some(end));
                bar = None;
            }
        });
        harness.run_steps(4);
        assert_eq!(result.get(), None);
        if undo {
            harness.get_by_label("Undo").click();
            harness.run_steps(3);
            assert_eq!(result.get(), Some(Countdown::Undone));
        } else {
            harness.run_steps(25);
            assert_eq!(result.get(), Some(Countdown::Finished));
        }
    }
}

#[test]
fn dialog_accepts_with_enter_and_cancels_with_escape() {
    for (key, expected) in [(Key::Enter, true), (Key::Escape, false)] {
        let result = std::rc::Rc::new(std::cell::Cell::new(None));
        let output = result.clone();
        let mut text = String::from("Jazz");
        let mut harness = harness(vec2(600.0, 400.0), move |ui, _| {
            if output.get().is_none() {
                output.set(widgets::dialog(ui.ctx(), "New", "Save", "Cancel", |ui| {
                    widgets::text_field(ui, "Name", &mut text, "", false);
                    !text.is_empty()
                }));
            }
        });
        harness.run_steps(4);
        harness.get_by_label("Name").focus();
        harness.run_steps(2);
        harness.key_press(key);
        harness.run_steps(3);
        // Escape first leaves the text field.
        if result.get().is_none() {
            harness.key_press(key);
            harness.run_steps(3);
        }
        assert_eq!(result.get(), Some(expected));
    }
}

#[test]
fn shell_reports_player_actions() {
    let actions = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let log = actions.clone();
    let mut harness = harness(shell::MIN_SIZE, move |ui, sample| {
        sample.now.playing = false;
        sample.show(ui);
        log.borrow_mut().append(&mut sample.actions);
    });
    harness.run();
    for label in ["Play", "Next", "Shuffle", "Repeat", "Mute", "Mini player"] {
        harness.get_by_label(label).click();
        harness.run();
    }
    let expected = [
        Action::Player(Command::Toggle),
        Action::Player(Command::Next),
        Action::Player(Command::SetShuffle(true)),
        Action::Player(Command::SetRepeat(Repeat::All)),
        Action::ToggleMute,
        Action::MiniPlayer(true),
    ];
    assert_eq!(*actions.borrow(), expected);
    // Narrow windows show Now playing in place of the page.
    assert!(harness.query_by_label("Show lyrics").is_none());
    harness.get_by_label_contains("Now playing, ").click();
    harness.run();
    harness.get_by_label("Show lyrics");
    harness.get_by_label("Queue").click();
    harness.run();
    assert!(harness.query_by_label("Show lyrics").is_none());
}
