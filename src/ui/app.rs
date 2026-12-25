//! The application behind the window: it connects the library, the player and the system's media controls with the
//! pages. The window itself is set up in [`super::run`].

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Context, Event, Key, Modifiers, PointerButton, Popup, Ui, UiBuilder, Vec2,
    ViewportCommand, WindowLevel, vec2,
};

use super::context::{CoverTextures, PageContext, Request};
use super::pages::dialogs::Dialogs;
use super::pages::lyrics::LyricsView;
use super::pages::{Pages, download_entry, entry, library_status};
use super::shell::{self, Action, Content, NowPlaying, Page, Shell};
use super::widgets::{Toasts, menu_item};
use crate::audio::AudioPlayer;
use crate::i18n::{number, tr, tr_args};
use crate::library::{Library, LibraryEvent};
use crate::media_controls::MediaControls;
use crate::model::{Repeat, TrackRef};
use crate::playback::{Command, Player};

const SEEK_STEP_MS: i64 = 10_000;
const VOLUME_STEP: f32 = 0.05;
/// Room for the undo bar under a message.
const UNDO_BAR: f32 = 64.0;
/// The library writes a changed volume after a second without further changes.
const VOLUME_SAVED: Duration = Duration::from_millis(1100);

/// What the pages work with.
struct Core {
    library: Library,
    player: Player<AudioPlayer>,
    covers: CoverTextures,
    toasts: Toasts,
    requests: Vec<Request>,
}

impl Core {
    fn cx(&mut self) -> PageContext<'_> {
        PageContext {
            library: &mut self.library,
            player: &mut self.player,
            covers: &mut self.covers,
            toasts: &mut self.toasts,
            requests: &mut self.requests,
        }
    }
}

pub struct App {
    core: Core,
    pages: Pages,
    dialogs: Dialogs,
    lyrics: LyricsView,
    shell: Shell,
    now: NowPlaying,
    controls: Option<MediaControls>,
    commands: (Sender<Command>, Receiver<Command>),
    muted: bool,
    /// Source and path of the current track, to notice a change.
    track: Option<(String, String)>,
    /// Lyrics were asked for on a track that has none: their empty state shows until the track changes.
    empty_lyrics: bool,
    /// Album whose cover the system shows, and the image file.
    artwork: Option<(String, Option<PathBuf>)>,
    focused: bool,
    /// The last frame had a text cursor, a drag or something else that Escape ends first.
    escape_taken: bool,
    /// The size of the main window while the mini player is shown.
    mini: Option<Vec2>,
}

impl App {
    /// Restores the queue, paused.
    pub fn new(library: Library, player: Player<AudioPlayer>) -> Self {
        let mut core = Core {
            library,
            player,
            covers: CoverTextures::default(),
            toasts: Toasts::default(),
            requests: Vec::new(),
        };
        let volume = Command::SetVolume(core.library.settings().volume);
        core.player.command(volume, &mut core.library);
        core.player.restore(&mut core.library);
        Self {
            core,
            pages: Pages::default(),
            dialogs: Dialogs::default(),
            lyrics: LyricsView::default(),
            shell: Shell::default(),
            now: NowPlaying::default(),
            controls: None,
            commands: mpsc::channel(),
            muted: false,
            track: None,
            empty_lyrics: false,
            artwork: None,
            focused: true,
            escape_taken: false,
            mini: None,
        }
    }

    /// Connects the system's media controls. `hwnd` is the window, on Windows.
    pub fn connect_media_controls(&mut self, ctx: &Context, hwnd: Option<*mut std::ffi::c_void>) {
        let ctx = ctx.clone();
        let wake = move || ctx.request_repaint();
        self.controls = Some(MediaControls::new(hwnd, self.commands.0.clone(), wake));
    }

    pub fn library(&mut self) -> &mut Library {
        &mut self.core.library
    }

    pub fn player(&self) -> &Player<AudioPlayer> {
        &self.core.player
    }

    pub fn pages(&mut self) -> &mut Pages {
        &mut self.pages
    }

    /// The size of the main window while the mini player is open.
    pub fn mini(&self) -> Option<Vec2> {
        self.mini
    }

    pub fn open_mini(&mut self, ctx: &Context, main_window: Vec2) {
        // Its undo bar would not fit, and the page that explains it is gone.
        self.pages.finish_pending(&mut self.core.cx());
        self.mini = Some(main_window);
        ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(vec2(200.0, 320.0)));
        ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(shell::MINI_SIZE * 1.6));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(shell::MINI_SIZE));
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::AlwaysOnTop));
    }

    fn close_mini(&mut self, ctx: &Context) {
        if let Some(size) = self.mini.take() {
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::Normal));
            ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(Vec2::INFINITY));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(size.max(shell::MIN_SIZE)));
            ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(shell::MIN_SIZE));
        }
    }

    /// Saves the listening position and ends all work.
    pub fn shutdown(&mut self) {
        self.core.player.save_now(&mut self.core.library);
        self.core.library.shutdown();
    }

    // ---- without a window: also runs while it is hidden

    /// Takes in what happened since the last call and lets the player go on.
    pub fn update(&mut self, ctx: &Context) {
        for event in self.core.library.poll() {
            self.library_event(&event);
        }
        while let Ok(command) = self.commands.1.try_recv() {
            self.command(ctx, command);
        }
        let core = &mut self.core;
        core.player.tick(Instant::now(), &mut core.library);
        core.covers.update(ctx, &mut core.library);

        let focused = ctx.input(|input| input.viewport().focused.unwrap_or(true));
        if self.focused && !focused {
            core.player.save_now(&mut core.library);
        }
        self.focused = focused;
        self.refresh();
        self.schedule(ctx);
    }

    fn schedule(&self, ctx: &Context) {
        if let Some(wait) = self.core.player.next_tick_in(Instant::now()) {
            ctx.request_repaint_after(wait);
        }
    }

    fn library_event(&mut self, event: &LibraryEvent) {
        let (library, player) = (&mut self.core.library, &mut self.core.player);
        match event {
            LibraryEvent::ScanChanged | LibraryEvent::LibraryChanged => {
                player.scan_changed(library);
            }
            LibraryEvent::SourcesChanged => player.sources_changed(library),
            LibraryEvent::SourceAddressChanged(id) => player.source_address_changed(id, library),
            LibraryEvent::EncoderChanged(id) => player.encoder_changed(id, library),
            LibraryEvent::RetryMissingCovers => self.core.covers.forget_missing(),
            LibraryEvent::SettingsNotSaved => {
                (self.core.toasts).push(tr("The settings could not be saved"));
            }
            _ => {}
        }
        self.pages.event(event);
        self.lyrics.event(event);
        self.dialogs.event(event);
    }

    fn command(&mut self, ctx: &Context, command: Command) {
        if let Command::SetVolume(volume) = command {
            self.muted = false;
            self.core.library.set_volume(volume);
            ctx.request_repaint_after(VOLUME_SAVED);
        }
        (self.core.player).command(command, &mut self.core.library);
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        let volume = if self.muted {
            0.0
        } else {
            self.core.library.settings().volume
        };
        let command = Command::SetVolume(volume);
        (self.core.player).command(command, &mut self.core.library);
    }

    /// Fills in what the player shows, and tells the system.
    fn refresh(&mut self) {
        let track = self.core.player.current().cloned();
        let id = |track: &TrackRef| (track.source.clone(), track.path.clone());
        let id = track.as_ref().map(id);
        if id != self.track {
            self.track = id;
            self.empty_lyrics = false;
        }
        self.now = self.now_playing(track.as_ref());

        let settings = self.core.library.settings();
        self.shell.lyrics =
            self.empty_lyrics || (settings.now_playing_lyrics && self.lyrics.found());
        self.shell.page = self.pages.section();

        if let Some(controls) = &mut self.controls {
            let cover = self.artwork.as_ref().and_then(|(_, file)| file.as_deref());
            controls.update(&self.core.player, cover);
        }
    }

    fn now_playing(&mut self, track: Option<&TrackRef>) -> NowPlaying {
        let Core {
            library,
            player,
            covers,
            ..
        } = &mut self.core;
        let mut now = NowPlaying {
            volume: library.settings().volume,
            muted: self.muted,
            shuffle: player.shuffle(),
            repeat: player.repeat(),
            can_shuffle_all: library.track_count() > 0,
            library_status: if library.scanning() {
                tr("Scanning sources…").to_owned()
            } else if library.track_count() > 0 {
                library_status(library)
            } else {
                tr("No music yet").to_owned()
            },
            ..NowPlaying::default()
        };
        let (Some(track), Some(info)) = (track, player.now_playing()) else {
            self.artwork = None;
            return now;
        };
        now.has_track = true;
        if let Some(cover) = library.cover_for_track(&track.source, &track.path) {
            now.cover = covers.get(library, &cover);
            // The file exists once the picture was loaded.
            let known = self.artwork.as_ref();
            let known = known.is_some_and(|(key, file)| {
                *key == cover.album_key && (file.is_some() || now.cover.is_none())
            });
            if !known {
                let file = now.cover.and_then(|_| library.cover_file(&cover));
                self.artwork = Some((cover.album_key.clone(), file));
            }
        } else {
            self.artwork = None;
        }
        now.failed = player.playback_failed();
        now.title = if player.show_playback_error() {
            tr("Can't play this file").to_owned()
        } else {
            info.title.clone()
        };
        now.artist.clone_from(&info.artist_label);
        now.album.clone_from(&info.album_label);
        now.source.clone_from(&info.source_label);
        now.details = details(player);
        if let Some(progress) = player.buffering() {
            let percent = format!("{:.0}", progress * 100.0);
            now.buffering = tr_args("Buffering… %1 %", &[&percent]);
        }
        now.position_ms = player.position_ms();
        now.duration_ms = player.duration_ms();
        now.playing = player.playing();
        now.seekable = player.seekable();
        now.has_previous = player.has_previous();
        now.has_next = player.has_next();
        now.lyrics_found = self.lyrics.found();
        now.lyrics_source = self.lyrics.source_text();
        now
    }

    // ---- the window

    /// Draws everything into `ui` and does what the user asked for. Call [`Self::update`] first.
    pub fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let mut actions = Vec::new();
        let escape = self.shortcuts(&ctx, &mut actions);
        let bottom = if self.mini.is_some() {
            actions.extend(shell::show_mini(ui, &self.now));
            0.0
        } else {
            let mut content = WindowContent {
                pages: &mut self.pages,
                lyrics: &mut self.lyrics,
                cx: self.core.cx(),
            };
            actions.extend(self.shell.show(ui, &self.now, &mut content));
            if self.now.has_track {
                shell::PLAYER_BAR
            } else {
                0.0
            }
        };
        let mut cx = self.core.cx();
        self.pages.show_notices(&ctx, &mut cx, bottom);
        self.dialogs.show(&ctx, &mut cx);
        let undo = if self.pages.announcing() {
            UNDO_BAR
        } else {
            0.0
        };
        self.core.toasts.show(&ctx, bottom + undo);

        // The pages may have a use for Escape of their own.
        if escape && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.shell.now_playing {
                self.shell.now_playing = false;
            } else {
                self.pages.escape();
            }
            ctx.request_repaint();
        }
        for action in actions {
            self.action(&ctx, action);
            ctx.request_repaint();
        }
        for request in std::mem::take(&mut self.core.requests) {
            self.request(request);
            ctx.request_repaint();
        }
        self.escape_taken = ctx.text_edit_focused() || ctx.dragged_id().is_some();
        self.schedule(&ctx);
    }

    fn action(&mut self, ctx: &Context, action: Action) {
        match action {
            Action::Player(command) => self.command(ctx, command),
            Action::ToggleMute => self.toggle_mute(),
            Action::ShuffleAll => {
                let Core {
                    library, player, ..
                } = &mut self.core;
                player.play_shuffled(library.all_items(), library);
            }
            Action::MiniPlayer(true) => self.open_mini(ctx, ctx.content_rect().size()),
            Action::MiniPlayer(false) => self.close_mini(ctx),
            Action::Open(page) => self.pages.open(page),
            Action::ShowLyrics(show) => {
                // With lyrics this is a lasting choice.
                if self.lyrics.found() {
                    self.core.library.set_now_playing_lyrics(show);
                }
                self.empty_lyrics = show && !self.lyrics.found();
            }
        }
    }

    fn request(&mut self, request: Request) {
        let library = &self.core.library;
        match &request {
            Request::OpenPage(page) => self.pages.open(*page),
            Request::OpenArtist(artist) => self.pages.open_artist(artist, library),
            Request::OpenAlbum(key) => self.pages.open_album(key, library),
            Request::OpenPlaylist(id) => self.pages.open_playlist(*id, library),
            Request::Back => self.pages.back(),
            Request::AddToPlaylist(_)
            | Request::Download { .. }
            | Request::ShowDownload
            | Request::FindTabs { .. } => {
                return self.dialogs.open(&request, &mut self.core.cx());
            }
        }
        self.shell.now_playing = false;
    }

    /// True when Escape is free to lead back.
    fn shortcuts(&mut self, ctx: &Context, actions: &mut Vec<Action>) -> bool {
        const PAGES: [(Key, Page); 7] = [
            (Key::Num1, Page::Artists),
            (Key::Num2, Page::Albums),
            (Key::Num3, Page::Playlists),
            (Key::Num4, Page::Queue),
            (Key::Num5, Page::Sources),
            (Key::Num6, Page::Settings),
            (Key::Comma, Page::Settings),
        ];
        let in_front = ctx.memory(|memory| memory.top_modal_layer().is_some());
        if in_front || Popup::is_any_open(ctx) {
            return false;
        }
        let pressed = |modifiers, key| ctx.input_mut(|input| input.consume_key(modifiers, key));
        let main = self.mini.is_none();
        if main {
            for (key, page) in PAGES {
                if pressed(Modifiers::COMMAND, key) {
                    self.shell.now_playing = false;
                    actions.push(Action::Open(page));
                }
            }
            if pressed(Modifiers::COMMAND, Key::F) {
                self.shell.now_playing = false;
                self.pages.search();
            }
            let back =
                |input: &egui::InputState| input.pointer.button_pressed(PointerButton::Extra1);
            if ctx.input(back) || pressed(Modifiers::COMMAND, Key::OpenBracket) {
                self.back();
            }
        }
        if ctx.text_edit_focused() {
            return false;
        }

        if self.now.has_track {
            // Not the repeats of a key that is held down.
            let fresh = |event: &Event| {
                matches!(
                    event,
                    Event::Key {
                        key: Key::Space,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } if modifiers.is_none()
                )
            };
            let toggle = ctx.input(|input| input.events.iter().any(fresh));
            // Taken from a focused row or button as well: those also react to Enter.
            pressed(Modifiers::NONE, Key::Space);
            let player = |command| Action::Player(command);
            if toggle && !self.now.failed {
                actions.push(player(Command::Toggle));
            }
            if pressed(Modifiers::COMMAND, Key::ArrowRight) && self.now.has_next {
                actions.push(player(Command::Next));
            }
            if pressed(Modifiers::COMMAND, Key::ArrowLeft) && self.now.has_previous {
                actions.push(player(Command::Previous));
            }
            for (key, step) in [
                (Key::ArrowRight, SEEK_STEP_MS),
                (Key::ArrowLeft, -SEEK_STEP_MS),
            ] {
                if pressed(Modifiers::SHIFT, key) && self.now.seekable {
                    actions.push(player(Command::SeekBy(step)));
                }
            }
        }
        for (key, step) in [(Key::ArrowUp, VOLUME_STEP), (Key::ArrowDown, -VOLUME_STEP)] {
            if pressed(Modifiers::COMMAND, key) {
                let volume = (self.now.volume + step).clamp(0.0, 1.0);
                actions.push(Action::Player(Command::SetVolume(volume)));
            }
        }
        if main {
            if pressed(Modifiers::ALT, Key::ArrowLeft) {
                self.back();
            }
            if pressed(Modifiers::COMMAND, Key::A) {
                self.pages.select_all();
            }
        }
        main && !self.escape_taken
    }

    fn back(&mut self) {
        if self.shell.now_playing {
            self.shell.now_playing = false;
        } else {
            self.pages.back();
        }
    }
}

/// Such as "FLAC · 191 kbps · Shuffle · Repeat all".
fn details(player: &Player<AudioPlayer>) -> String {
    let mut parts = Vec::new();
    if let Some(info) = player.now_playing() {
        parts.push(match player.quality_label() {
            "" => info.format.clone(),
            label => label.to_owned(),
        });
        // Of the file in the library. The label of a Data saver stream names its own.
        let kbps = info.bitrate.saturating_add(500) / 1000;
        if player.transcode_kbps() == 0 && kbps > 0 {
            parts.push(tr_args("%1 kbps", &[&number(kbps)]));
        }
    }
    if player.shuffle() {
        parts.push(tr("Shuffle").to_owned());
    }
    match player.repeat() {
        Repeat::Off => {}
        Repeat::All => parts.push(tr("Repeat all").to_owned()),
        Repeat::One => parts.push(tr("Repeat one").to_owned()),
    }
    parts.retain(|part| !part.is_empty());
    parts.join(" · ")
}

struct WindowContent<'a> {
    pages: &'a mut Pages,
    lyrics: &'a mut LyricsView,
    cx: PageContext<'a>,
}

impl Content for WindowContent<'_> {
    fn page(&mut self, ui: &mut Ui, _: Page) {
        self.pages.show(ui, &mut self.cx);
    }

    fn lyrics(&mut self, ui: &mut Ui) {
        self.lyrics.show(ui, &mut self.cx);
    }

    /// Whether the track has lyrics decides what the panel shows, so they load behind the cover as well.
    fn hidden_lyrics(&mut self, ui: &mut Ui) {
        let builder = UiBuilder::new().max_rect(ui.max_rect()).invisible();
        let mut child = ui.new_child(builder);
        self.lyrics.show(&mut child, &mut self.cx);
    }

    fn track_menu(&mut self, ui: &mut Ui) {
        let Some(track) = self.cx.player.current().cloned() else {
            return;
        };
        let Some(info) = self.cx.player.now_playing().cloned() else {
            return;
        };
        download_entry(ui, &mut self.cx, &track);
        let tabs = self.cx.library.settings().online_tabs;
        if tabs && menu_item(ui, tr("Find guitar or bass tabs…")) {
            let query = [info.artist.trim(), info.title.trim()].join(" ");
            let query = query.trim().to_owned();
            self.cx.requests.push(Request::FindTabs { query });
        }
        if entry(ui, !info.album_key.is_empty(), tr("Go to album")) {
            self.cx.requests.push(Request::OpenAlbum(info.album_key));
        }
        if menu_item(ui, tr("Show queue")) {
            self.cx.requests.push(Request::OpenPage(Page::Queue));
        }
    }
}
