//! The desktop layout: sidebar, page, Now playing panel and player bar, and the compact mini player.

use super::background;
use super::icons::Icon;
use super::theme::{self, GAP, HIGHLIGHT, MARGIN, PRIMARY, SECONDARY};
use super::widgets::{self, Art, GlowSlider, IconButton};
use crate::i18n::tr;
use crate::model::Repeat;
use crate::playback::{Command, format_time};
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Label, Layout, Rect, RichText, ScrollArea, Sense, Ui,
    UiBuilder, Vec2, ViewportCommand, text::LayoutJob, vec2,
};

pub const MIN_SIZE: Vec2 = vec2(720.0, 480.0);
pub const MINI_SIZE: Vec2 = vec2(250.0, 400.0);
pub const PLAYER_BAR: f32 = 64.0;
const SIDEBAR: f32 = 172.0;
const PANEL: f32 = 320.0;
/// The Now playing panel hides below this window width.
const PANEL_FROM: f32 = 1020.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Artists,
    Albums,
    Playlists,
    Queue,
    Sources,
    Settings,
}

impl Page {
    const ALL: [Self; 6] = [
        Self::Artists,
        Self::Albums,
        Self::Playlists,
        Self::Queue,
        Self::Sources,
        Self::Settings,
    ];

    pub fn title(self) -> &'static str {
        tr(match self {
            Self::Artists => "Artists",
            Self::Albums => "Albums",
            Self::Playlists => "Playlists",
            Self::Queue => "Queue",
            Self::Sources => "Sources",
            Self::Settings => "Settings",
        })
    }

    fn icon(self) -> Icon {
        match self {
            Self::Artists => Icon::Artist,
            Self::Albums => Icon::Album,
            Self::Playlists => Icon::Playlist,
            Self::Queue => Icon::Queue,
            Self::Sources => Icon::Source,
            Self::Settings => Icon::Settings,
        }
    }
}

/// What the player shows. All texts are ready for display.
#[derive(Debug, Clone, Default)]
pub struct NowPlaying {
    pub has_track: bool,
    pub cover: Option<egui::load::SizedTexture>,
    /// The title, or the error text when the track cannot be played.
    pub title: String,
    pub artist: String,
    pub album: String,
    /// First line of the format card, such as "Local".
    pub source: String,
    /// Second line of the format card, such as "FLAC · 191 kbps".
    pub details: String,
    /// "Buffering…" and the like; empty when nothing is awaited.
    pub buffering: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub playing: bool,
    pub failed: bool,
    pub seekable: bool,
    pub has_previous: bool,
    pub has_next: bool,
    pub shuffle: bool,
    pub repeat: Repeat,
    pub volume: f32,
    pub muted: bool,
    /// The idle mini player: a status line, and whether there is anything to shuffle.
    pub library_status: String,
    pub can_shuffle_all: bool,
    /// The track has lyrics, so a click on the cover shows them.
    pub lyrics_found: bool,
    /// Where the lyrics come from, such as "Source: LRCLIB".
    pub lyrics_source: String,
}

impl NowPlaying {
    fn art(&self) -> Art {
        self.cover.map_or(Art::Icon(Icon::Note), Art::Image)
    }

    fn second_line(&self) -> &str {
        if self.buffering.is_empty() {
            &self.artist
        } else {
            &self.buffering
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Player(Command),
    ToggleMute,
    /// Plays the whole library in random order.
    ShuffleAll,
    /// Switches between the main window and the mini player.
    MiniPlayer(bool),
    /// A page of the sidebar, also when it is already open.
    Open(Page),
    /// Lyrics or, with false, the cover in the Now playing panel.
    ShowLyrics(bool),
}

/// The parts that the application fills in.
pub trait Content {
    fn page(&mut self, ui: &mut Ui, page: Page);
    /// Lyrics in place of the cover; `ui` is as large as the cover.
    fn lyrics(&mut self, ui: &mut Ui);
    /// Called in place of [`Self::lyrics`] while the cover shows; must not draw anything.
    fn hidden_lyrics(&mut self, _ui: &mut Ui) {}
    /// Entries of the menu in the Now playing panel, made with [`widgets::menu_item`].
    fn track_menu(&mut self, ui: &mut Ui);
}

#[derive(Debug, Default)]
pub struct Shell {
    pub page: Page,
    /// The Now playing panel shows lyrics instead of the cover.
    pub lyrics: bool,
    /// Now playing covers the page. Only for windows too narrow for the panel.
    pub now_playing: bool,
}

impl Shell {
    /// Draws the main window into all of `ui` and returns what the user asked for.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        now: &NowPlaying,
        content: &mut dyn Content,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        let all = ui.max_rect();
        background::paint(ui.painter(), all);
        let bar = if now.has_track { PLAYER_BAR } else { 0.0 };
        let (main, bar) = all.split_top_bottom_at_y(all.bottom() - bar);
        let (sidebar, rest) = main.split_left_right_at_x(main.left() + SIDEBAR);
        let wide = all.width() >= PANEL_FROM && now.has_track;
        self.now_playing &= now.has_track && !wide;
        let panel = if wide { PANEL } else { 0.0 };
        let (page, panel) = rest.split_left_right_at_x(rest.right() - panel);

        area(ui, sidebar, "sidebar", |ui| {
            self.sidebar(ui, now, &mut actions)
        });
        if self.now_playing {
            area(ui, page, "now playing", |ui| {
                self.panel(ui, now, content, &mut actions);
            });
        } else {
            area(ui, page, "page", |ui| content.page(ui, self.page));
        }
        if wide {
            ui.painter()
                .rect_filled(panel, 0.0, Color32::from_black_alpha(50));
            area(ui, panel, "now playing", |ui| {
                self.panel(ui, now, content, &mut actions);
            });
        }
        if now.has_track {
            area(ui, bar, "player bar", |ui| {
                self.player_bar(ui, now, wide, &mut actions);
            });
        }
        background::paint_strip(ui.painter(), all);
        actions
    }

    fn sidebar(&mut self, ui: &mut Ui, now: &NowPlaying, actions: &mut Vec<Action>) {
        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, Color32::from_black_alpha(50));
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add_space(22.0);
        for page in Page::ALL {
            if page == Page::Sources {
                ui.add_space(18.0);
            }
            let selected = self.page == page && !self.now_playing;
            if widgets::sidebar_item(ui, page.icon(), page.title(), selected).clicked() {
                self.now_playing = false;
                actions.push(Action::Open(page));
            }
        }
        // With a track it is in the player bar.
        if !now.has_track {
            ui.add_space(18.0);
            let title = tr("Mini player");
            if widgets::sidebar_item(ui, Icon::MiniPlayer, title, false).clicked() {
                actions.push(Action::MiniPlayer(true));
            }
        }
    }

    /// Now playing: the cover above the rest, or beside it where the room is wider than high.
    fn panel(
        &mut self,
        ui: &mut Ui,
        now: &NowPlaying,
        content: &mut dyn Content,
        actions: &mut Vec<Action>,
    ) {
        // Everything but the cover: header, texts, slider, transport and format card.
        const OTHER: f32 = 398.0;
        let all = ui.available_rect_before_wrap();
        let beside = all.width() > all.height();
        let details = if beside {
            let side = (all.height() - 2.0 * MARGIN).min(all.width() * 0.45);
            let left = all.with_max_x(all.left() + side + 2.0 * MARGIN);
            let cover = Rect::from_center_size(left.center(), Vec2::splat(side));
            self.cover_or_lyrics(ui, cover, now, content, actions);
            all.with_min_x(left.right())
        } else {
            all
        };
        area(ui, details, "details", |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                let header = widgets::page_header(ui, tr("Now playing"), "").rect;
                let menu =
                    Rect::from_min_size(header.min + vec2(MARGIN - 8.0, 13.0), Vec2::splat(36.0));
                ui.scope_builder(UiBuilder::new().max_rect(menu), |ui| {
                    let button = IconButton::new(Icon::More, tr("Track menu"));
                    widgets::menu_button(ui, button, |ui| content.track_menu(ui));
                });
                if !beside {
                    ui.add_space(4.0);
                    let width = all.width() - 2.0 * MARGIN;
                    let side = width.min((all.height() - OTHER).max(130.0));
                    let (rect, _) = ui.allocate_exact_size(vec2(all.width(), side), Sense::hover());
                    // Lyrics need the full width even when the window is too low for a large cover.
                    let width = if self.lyrics { width } else { side };
                    let rect = Rect::from_center_size(rect.center(), vec2(width, side));
                    self.cover_or_lyrics(ui, rect, now, content, actions);
                    ui.add_space(10.0);
                }
                self.details(ui, now, details.width(), actions);
            });
        });
    }

    fn cover_or_lyrics(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        now: &NowPlaying,
        content: &mut dyn Content,
        actions: &mut Vec<Action>,
    ) {
        if self.lyrics {
            area(ui, rect, "lyrics", |ui| content.lyrics(ui));
            // Not a widget over the lyrics: it would keep them from scrolling. The bar at their edge is left out.
            let text = rect.with_max_x(rect.right() - 12.0);
            let clicked = ui.input(|input| input.pointer.primary_clicked());
            if clicked && now.lyrics_found && ui.rect_contains_pointer(text) {
                actions.push(Action::ShowLyrics(false));
            }
            return;
        }
        now.art().paint(ui.painter(), rect);
        area(ui, rect, "lyrics", |ui| content.hidden_lyrics(ui));
        if now.lyrics_found {
            let cover = ui.interact(rect, ui.unique_id().with("cover"), Sense::CLICK);
            if cover.on_hover_text(tr("Show lyrics")).clicked() {
                actions.push(Action::ShowLyrics(true));
            }
        }
    }

    /// What stands under or beside the cover.
    fn details(&self, ui: &mut Ui, now: &NowPlaying, width: f32, actions: &mut Vec<Action>) {
        ui.vertical_centered(|ui| {
            ui.set_max_width(width - 2.0 * MARGIN);
            if self.lyrics && !now.lyrics_source.is_empty() {
                let source = RichText::new(&now.lyrics_source).small();
                ui.add(Label::new(source.color(SECONDARY)).truncate());
            }
            let text = if self.lyrics {
                "Show cover"
            } else {
                "Show lyrics"
            };
            if widgets::wide_button(ui, tr(text)).clicked() {
                actions.push(Action::ShowLyrics(!self.lyrics));
            }
            ui.add_space(4.0);
            let font = theme::light(theme::LARGE_SIZE);
            let room = ui.available_width();
            let mut title = LayoutJob::simple(now.title.clone(), font, HIGHLIGHT, room);
            title.wrap.max_rows = 2;
            title.halign = Align::Center;
            ui.label(title);
            let names = [now.artist.as_str(), now.album.as_str()];
            let names = names.into_iter().filter(|name| !name.is_empty());
            let names = names.collect::<Vec<_>>().join(" · ");
            ui.add(Label::new(RichText::new(names).color(SECONDARY)).truncate());
        });
        let shown = position_slider(ui, now, false, actions);
        let times = vec2(width, 18.0);
        let (rect, _) = ui.allocate_exact_size(times, Sense::hover());
        let rect = rect.shrink2(vec2(MARGIN, 0.0));
        let font = theme::light(theme::SMALL_SIZE);
        for (align, text, color) in [
            (Align2::LEFT_TOP, format_time(shown), SECONDARY),
            (Align2::CENTER_TOP, now.buffering.clone(), HIGHLIGHT),
            (Align2::RIGHT_TOP, format_time(now.duration_ms), SECONDARY),
        ] {
            let at = align.pos_in_rect(&rect);
            ui.painter().text(at, align, text, font.clone(), color);
        }
        centered_row(ui, TRANSPORT_LARGE, 46.0, |ui| {
            transport(ui, now, true, actions);
        });
        ui.add_space(8.0);
        let bounds = ui.available_rect_before_wrap();
        let bounds = bounds.shrink2(vec2(MARGIN, 0.0));
        if !(now.source.is_empty() && now.details.is_empty()) {
            ui.scope_builder(UiBuilder::new().max_rect(bounds), |ui| {
                widgets::card(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let source = RichText::new(&now.source).size(theme::BODY_SIZE - 1.0);
                    ui.add(Label::new(source.color(HIGHLIGHT)).truncate());
                    ui.label(RichText::new(&now.details).small().color(SECONDARY));
                });
            });
        }
        ui.add_space(MARGIN);
    }

    fn player_bar(&mut self, ui: &mut Ui, now: &NowPlaying, wide: bool, actions: &mut Vec<Action>) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, theme::PLAYER_BAR);
        let line = Rect::from_min_size(rect.min, vec2(rect.width(), 10.0));
        let shown = area(ui, line, "progress", |ui| {
            position_slider(ui, now, true, actions)
        });

        let row = rect.with_min_y(rect.top() + 4.0);
        let center = Rect::from_center_size(row.center(), vec2(TRANSPORT_SMALL, 46.0));
        let left = row.with_max_x(center.left() - GAP);
        let right = row.with_min_x(center.right() + GAP);
        area(ui, left, "track", |ui| {
            ui.set_clip_rect(left.intersect(ui.clip_rect()));
            let track = ui.interact(left, ui.unique_id().with("open"), Sense::click());
            let label = [tr("Now playing"), &now.title, &now.artist].join(", ");
            track.widget_info(|| {
                egui::WidgetInfo::labeled(egui::accesskit::Role::Button, !wide, &label)
            });
            let cover = Align2::LEFT_CENTER
                .align_size_within_rect(Vec2::splat(48.0), left.with_min_x(left.left() + MARGIN));
            now.art().paint(ui.painter(), cover);
            let text = left
                .with_min_x(cover.right() + GAP)
                .with_max_x(left.right() - 4.0);
            widgets::two_lines(ui, text, &now.title, now.second_line(), Default::default());
            widgets::focus_ring(ui, &track, left);
            if track.clicked() && !wide {
                self.now_playing = !self.now_playing;
            }
        });
        area(ui, center, "transport", |ui| {
            ui.horizontal_centered(|ui| transport(ui, now, false, actions));
        });
        area(ui, right, "volume", |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.add_space(MARGIN - 6.0);
                let mini = IconButton::new(Icon::MiniPlayer, tr("Mini player"));
                if ui.add(mini).clicked() {
                    actions.push(Action::MiniPlayer(true));
                }
                let percent = |value: f32| format!("{:.0} %", value * 100.0);
                let volume = if now.muted { 0.0 } else { now.volume };
                let slider = GlowSlider::new(tr("Volume"), volume, 1.0)
                    .step(0.05)
                    .width((right.width() - 190.0).clamp(76.0, 130.0))
                    .describe(&percent)
                    .show(ui);
                if let Some(volume) = slider.preview.or(slider.committed) {
                    actions.push(Action::Player(Command::SetVolume(volume)));
                }
                let (icon, label) = if now.muted {
                    (Icon::Mute, "Unmute")
                } else {
                    (Icon::Volume, "Mute")
                };
                if ui.add(IconButton::new(icon, tr(label))).clicked() {
                    actions.push(Action::ToggleMute);
                }
                let times = [format_time(shown), format_time(now.duration_ms)].join(" / ");
                let times = RichText::new(times).small().color(SECONDARY);
                if ui.available_width() > 80.0 {
                    ui.add_space(6.0);
                    ui.label(times);
                }
            });
        });
    }
}

/// The mini player, in the look of the phone's app cover. Dragging it moves the window.
pub fn show_mini(ui: &mut Ui, now: &NowPlaying) -> Vec<Action> {
    let mut actions = Vec::new();
    let all = ui.max_rect();
    background::paint_mini(ui.painter(), all);
    let drag = ui.interact(all, ui.unique_id().with("move window"), Sense::drag());
    if drag.drag_started() {
        ui.send_viewport_cmd(ViewportCommand::StartDrag);
    }
    let split = all.top() + all.height() * 0.62;
    let (above, below) = all.split_top_bottom_at_y(split);
    if now.has_track {
        mini_track(ui, now, all, below, &mut actions);
        if let Some(cover) = now.cover {
            let crop = above.size() / above.size().max_elem();
            let shape = cover.size / cover.size.min_elem();
            let uv = Rect::from_center_size(egui::pos2(0.5, 0.5), crop / shape);
            ui.painter().image(cover.id, above, uv, Color32::WHITE);
        } else {
            let side = Vec2::splat(all.width() * 0.34);
            let note = Rect::from_center_size(above.center(), side);
            let color = Color32::from_rgb(0x2b, 0x8a, 0xa2);
            Icon::Note.paint_filled(ui.painter(), note, color);
        }
    } else {
        mini_idle(ui, now, all, &mut actions);
    }
    let restore = Rect::from_min_size(all.right_top() + vec2(-42.0, 6.0), Vec2::splat(36.0));
    if now.has_track {
        // Readable on a bright cover.
        let disc = Color32::from_black_alpha(140);
        ui.painter().circle_filled(restore.center(), 18.0, disc);
    }
    let button = IconButton::new(Icon::MiniPlayer, tr("Open the main window"));
    if ui.put(restore, button).clicked() {
        actions.push(Action::MiniPlayer(false));
    }
    actions
}

fn mini_track(ui: &mut Ui, now: &NowPlaying, all: Rect, below: Rect, actions: &mut Vec<Action>) {
    ui.painter()
        .rect_filled(below, 0.0, Color32::from_black_alpha(38));
    let inner = below.shrink2(vec2(all.width() * 0.08, 0.0));
    let place = |from: f32, to: f32| {
        Rect::from_x_y_ranges(
            inner.x_range(),
            below.top() + below.height() * from..=below.top() + below.height() * to,
        )
    };
    let line = |ui: &Ui, rect: Rect, text: &str, font: FontId, color: Color32| {
        widgets::text_at(ui, rect, Align2::LEFT_CENTER, text, font, color);
    };
    let title = theme::light(theme::TITLE_SIZE);
    line(ui, place(0.0, 0.22), &now.title, title, PRIMARY);
    let small = theme::light(theme::BODY_SIZE + 2.0);
    line(ui, place(0.2, 0.38), now.second_line(), small, SECONDARY);
    let progress = Rect::from_center_size(place(0.42, 0.42).center(), vec2(inner.width(), 2.5));
    let teal = Color32::from_rgb(0x2b, 0x8a, 0xa2);
    ui.painter().rect_filled(progress, 0.0, teal);
    if now.duration_ms > 0 {
        let share = (now.position_ms as f32 / now.duration_ms as f32).min(1.0);
        let done = progress.with_max_x(progress.left() + progress.width() * share);
        ui.painter().rect_filled(done, 0.0, HIGHLIGHT);
    }
    let buttons = place(0.46, 0.96);
    let (left, right) = buttons.split_left_right_at_fraction(0.5);
    let (icon, label) = play_icon(now);
    let toggle = IconButton::new(icon, label).filled().size(76.0);
    if place_button(ui, left, !now.failed, toggle) {
        actions.push(Action::Player(Command::Toggle));
    }
    let next = IconButton::new(Icon::Next, tr("Next")).filled().size(76.0);
    if place_button(ui, right, now.has_next, next) {
        actions.push(Action::Player(Command::Next));
    }
}

fn mini_idle(ui: &mut Ui, now: &NowPlaying, all: Rect, actions: &mut Vec<Action>) {
    let column = Rect::from_center_size(all.center(), vec2(all.width() - 24.0, 210.0));
    area(ui, column, "idle", |ui| {
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(76.0), Sense::hover());
            super::paint_logo(ui.painter(), rect);
            ui.add_space(6.0);
            let name = RichText::new("Shellbeat").size(theme::LARGE_SIZE);
            ui.label(name.color(HIGHLIGHT));
            ui.label(RichText::new(&now.library_status).small().color(SECONDARY));
            ui.add_space(8.0);
            let shuffle = IconButton::new(Icon::Shuffle, tr("Shuffle all")).size(52.0);
            if now.can_shuffle_all && ui.add(shuffle).clicked() {
                actions.push(Action::ShuffleAll);
            }
        });
    });
}

/// A separate region with its own ids, drawn at `rect` without moving the cursor of `ui`.
fn area<R>(ui: &mut Ui, rect: Rect, name: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    let layout = Layout::top_down(Align::Min);
    let id = ui.make_persistent_id(name);
    let builder = UiBuilder::new().scope_id(id).max_rect(rect).layout(layout);
    let mut child = ui.new_child(builder);
    child.shrink_clip_rect(rect);
    child.spacing_mut().item_spacing = vec2(GAP, 0.0);
    add(&mut child)
}

fn centered_row(ui: &mut Ui, width: f32, height: f32, add: impl FnOnce(&mut Ui)) {
    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), height));
    let rect = Rect::from_center_size(rect.center(), vec2(width, height));
    area(ui, rect, "row", |ui| ui.horizontal_centered(add));
}

fn place_button(ui: &mut Ui, rect: Rect, enabled: bool, button: IconButton) -> bool {
    let builder = UiBuilder::new()
        .max_rect(rect)
        .layout(Layout::centered_and_justified(egui::Direction::TopDown));
    let mut child = ui.new_child(builder);
    child.add_enabled(enabled, button).clicked()
}

fn play_icon(now: &NowPlaying) -> (Icon, &'static str) {
    if now.playing {
        (Icon::Pause, tr("Pause"))
    } else {
        (Icon::Play, tr("Play"))
    }
}

/// The seek slider; returns the position to show, which follows the pointer during a drag.
fn position_slider(ui: &mut Ui, now: &NowPlaying, edge: bool, actions: &mut Vec<Action>) -> u64 {
    /// The slider of the panel is narrower than the cover.
    const INSET: f32 = 24.0;
    let describe = |seconds: f32| format_time((seconds * 1000.0) as u64);
    let position = now.position_ms.min(now.duration_ms);
    let seconds = now.duration_ms as f32 / 1000.0;
    let slider = GlowSlider::new(tr("Position"), position as f32 / 1000.0, seconds)
        .step(5.0)
        .describe(&describe);
    let output = ui
        .add_enabled_ui(true, |ui| {
            if !now.seekable {
                ui.disable();
                ui.set_opacity(1.0);
            }
            if edge {
                return slider.edge_line().show(ui);
            }
            ui.horizontal(|ui| {
                ui.add_space(INSET);
                slider.width(ui.available_width() - INSET).show(ui)
            })
            .inner
        })
        .inner;
    let ms = |seconds: f32| (f64::from(seconds) * 1000.0) as u64;
    if let Some(target) = output.committed {
        actions.push(Action::Player(Command::SeekTo(ms(target))));
    }
    output.preview.or(output.committed).map_or(position, ms)
}

const TRANSPORT_LARGE: f32 = 2.0 * 36.0 + 2.0 * 32.0 + 46.0 + 4.0 * GAP;
const TRANSPORT_SMALL: f32 = 2.0 * 34.0 + 2.0 * 30.0 + 38.0 + 4.0 * GAP;

fn transport(ui: &mut Ui, now: &NowPlaying, large: bool, actions: &mut Vec<Action>) {
    let (plain, small, big) = if large {
        (36.0, 32.0, 46.0)
    } else {
        (34.0, 30.0, 38.0)
    };
    ui.spacing_mut().item_spacing.x = GAP;
    let shuffle = IconButton::new(Icon::Shuffle, tr("Shuffle")).size(plain);
    if ui.add(shuffle.toggle(now.shuffle)).clicked() {
        actions.push(Action::Player(Command::SetShuffle(!now.shuffle)));
    }
    let mut button = |ui: &mut Ui, enabled, button: IconButton, command| {
        if ui.add_enabled(enabled, button.round()).clicked() {
            actions.push(Action::Player(command));
        }
    };
    let previous = IconButton::new(Icon::Previous, tr("Previous")).size(small);
    button(ui, now.has_previous, previous, Command::Previous);
    let (icon, label) = play_icon(now);
    let mut toggle = IconButton::new(icon, label).size(big);
    if !large {
        toggle = toggle.filled();
    }
    button(ui, !now.failed, toggle, Command::Toggle);
    let next = IconButton::new(Icon::Next, tr("Next")).size(small);
    button(ui, now.has_next, next, Command::Next);
    let (icon, label, following) = match now.repeat {
        Repeat::Off => (Icon::Repeat, "Repeat", Repeat::All),
        Repeat::All => (Icon::Repeat, "Repeat all", Repeat::One),
        Repeat::One => (Icon::RepeatOne, "Repeat one", Repeat::Off),
    };
    let repeat = IconButton::new(icon, tr(label)).size(plain);
    if ui.add(repeat.toggle(now.repeat != Repeat::Off)).clicked() {
        actions.push(Action::Player(Command::SetRepeat(following)));
    }
}
