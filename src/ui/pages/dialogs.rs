//! What lies over every page: the dialogs, folders dropped on the window, and the countdown of a removal.

use std::collections::VecDeque;
use std::path::PathBuf;

use directories::UserDirs;
use eframe::egui::{self, Align2, Button, Context, Id, LayerId, Order, ProgressBar, RichText, Ui};

use super::server_form::bar_height;
use super::setup::{self, PickRequest, Picker, Removal};
use crate::i18n::{tr, tr_args, tr_n};
use crate::library::{DownloadState, LibraryEvent, download_name, unique_items};
use crate::model::TrackRef;
use crate::online::songsterr_url;
use crate::ui::context::{PageContext, Request};
use crate::ui::icons::Icon;
use crate::ui::shell::Page;
use crate::ui::theme::{self, HIGHLIGHT, MEDIA_ROW, SECONDARY, SECONDARY_HIGHLIGHT};
use crate::ui::widgets::{self, Art, Countdown, RowState, UndoBar};

/// The track to download, and whether as an MP3 that the server makes.
struct Wanted {
    source: String,
    path: String,
    mp3: bool,
}

#[derive(Default)]
enum Open {
    #[default]
    Nothing,
    AddToPlaylist {
        items: Vec<TrackRef>,
        failed: bool,
    },
    /// A new playlist for `items`.
    NewPlaylist {
        items: Vec<TrackRef>,
        name: NameDialog,
    },
    /// The original or an MP3, for a track that the server can perhaps convert.
    ChooseFormat(Wanted),
    /// The download could not be started.
    NotStarted {
        track: Wanted,
        error: String,
    },
    /// The running or last download; `track` allows another try.
    Download {
        track: Option<Wanted>,
        cancelling: bool,
    },
    FindTabs {
        query: String,
        instrument: usize,
    },
}

#[derive(Default)]
pub struct Dialogs {
    /// The picker of the download folder.
    pub picker: Picker,
    open: Open,
    /// The track that waits for a folder, and whether the picker still has to open.
    download: Option<Wanted>,
    ask_folder: bool,
    folders: VecDeque<PathBuf>,
    removing: Option<(Removal, UndoBar)>,
}

impl Dialogs {
    /// Everything shown is read from the library in each frame.
    pub fn event(&mut self, _event: &LibraryEvent) {}

    /// Takes the requests that a dialog answers and ignores the others.
    pub fn open(&mut self, request: &Request, cx: &mut PageContext) {
        match request {
            Request::AddToPlaylist(items) => {
                self.open = Open::AddToPlaylist {
                    items: unique_items(items.clone()),
                    failed: false,
                };
            }
            Request::Download { source, path } => {
                if cx.library.downloading() {
                    cx.toasts.push(tr("Another track is already downloading."));
                } else if !cx.library.can_download(source, path) {
                    cx.toasts.push(tr("This track is no longer available."));
                } else {
                    let track = Wanted {
                        source: source.clone(),
                        path: path.clone(),
                        mp3: false,
                    };
                    cx.library.check_mp3_encoder(source, path);
                    let formats = cx.library.download_formats(source, path);
                    if formats.checking || formats.mp3.is_some() {
                        self.open = Open::ChooseFormat(track);
                    } else {
                        self.choose_folder(track);
                    }
                }
            }
            Request::ShowDownload if cx.library.download().is_some() => {
                self.open = Open::Download {
                    track: None,
                    cancelling: false,
                };
            }
            Request::FindTabs { query } => {
                self.open = Open::FindTabs {
                    query: query.clone(),
                    instrument: 0,
                };
            }
            _ => {}
        }
    }

    /// Call it in every frame, after the page.
    pub fn show(&mut self, ctx: &Context, cx: &mut PageContext) {
        self.add_folders(ctx, cx);
        self.remove(ctx, cx);
        self.download_folder(ctx, cx);
        self.open = match std::mem::take(&mut self.open) {
            Open::Nothing => {
                quality_question(ctx, cx);
                Open::Nothing
            }
            Open::AddToPlaylist { items, failed } => add_to_playlist(ctx, cx, items, failed),
            Open::NewPlaylist { items, name } => new_playlist(ctx, cx, items, name),
            Open::ChooseFormat(track) => self.choose_format(ctx, cx, track),
            Open::NotStarted { track, error } => self.not_started(ctx, track, error),
            Open::Download { track, cancelling } => {
                self.download_status(ctx, cx, track, cancelling)
            }
            Open::FindTabs { query, instrument } => find_tabs(ctx, query, instrument),
        };
    }

    // ---- sources

    fn add_folders(&mut self, ctx: &Context, cx: &mut PageContext) {
        let dropped = ctx.input(|input| {
            let files = input.raw.dropped_files.iter();
            files.map(|file| file.path().to_owned()).collect::<Vec<_>>()
        });
        if !dropped.is_empty() {
            cx.requests.push(Request::OpenPage(Page::Sources));
            self.folders.extend(dropped);
        }
        self.folders.extend(setup::take_folders(ctx));
        if !cx.library.scanning()
            && let Some(folder) = self.folders.pop_front()
            && !cx.library.add_folder(&folder)
        {
            cx.toasts.push(tr("This folder could not be added."));
            ctx.request_repaint();
        }
        if ctx.input(|input| !input.raw.hovered_files.is_empty()) {
            let layer = LayerId::new(Order::Foreground, Id::unique("drop folders"));
            let painter = ctx.layer_painter(layer);
            let window = ctx.content_rect();
            painter.rect_filled(window, 0.0, egui::Color32::from_black_alpha(170));
            let text = tr("Drop folders here to add them");
            let font = theme::light(theme::TITLE_SIZE);
            let align = Align2::CENTER_CENTER;
            painter.text(window.center(), align, text, font, HIGHLIGHT);
        }
    }

    fn remove(&mut self, ctx: &Context, cx: &mut PageContext) {
        if let Some(removal) = setup::take_removal(ctx) {
            // The next removal confirms the one before.
            if let Some((earlier, _)) = self.removing.take()
                && earlier != removal
            {
                carry_out(cx, earlier);
            }
            let text = match &removal {
                Removal::Folder(path) => {
                    let name = PathBuf::from(path);
                    let name = name.file_name().unwrap_or(name.as_os_str());
                    format!("{} · {}", tr("Removing"), name.to_string_lossy())
                }
                Removal::Server(_) => tr("Removing server").to_owned(),
            };
            self.removing = Some((removal, UndoBar::new(text)));
        }
        let Some((_, bar)) = &mut self.removing else {
            return;
        };
        if let Some(end) = bar.show(ctx, bar_height(cx))
            && let Some((removal, _)) = self.removing.take()
            && end == Countdown::Finished
        {
            carry_out(cx, removal);
        }
    }

    // ---- download

    fn choose_format(&mut self, ctx: &Context, cx: &mut PageContext, mut track: Wanted) -> Open {
        let formats = cx.library.download_formats(&track.source, &track.path);
        track.mp3 &= formats.mp3.is_some();
        let (accept, cancel) = (tr("Choose folder…"), tr("Cancel"));
        let answer = widgets::dialog(ctx, tr("Download"), accept, cancel, |ui| {
            ui.label(download_name(&track.source, &track.path, track.mp3));
            let mut chosen = usize::from(track.mp3);
            let mut options = vec![formats.original.as_str()];
            options.extend(formats.mp3.as_deref());
            setup::without_margin(ui, |ui| {
                widgets::combo(ui, tr("Format"), &options, &mut chosen)
            });
            track.mp3 = chosen == 1;
            let text = if formats.checking {
                "Checking whether the server can convert to MP3…"
            } else if formats.mp3.is_some() {
                "The server converts the track to MP3. The original stays unchanged."
            } else {
                "This server cannot convert this track to MP3."
            };
            ui.label(RichText::new(tr(text)).small().color(SECONDARY));
            true
        });
        match answer {
            None => return Open::ChooseFormat(track),
            Some(true) => self.choose_folder(track),
            Some(false) => {}
        }
        Open::Nothing
    }

    fn choose_folder(&mut self, track: Wanted) {
        self.download = Some(track);
        self.ask_folder = true;
    }

    fn download_folder(&mut self, ctx: &Context, cx: &mut PageContext) {
        if std::mem::take(&mut self.ask_folder) {
            let start = UserDirs::new().and_then(|dirs| {
                let folder = dirs.download_dir().or(dirs.audio_dir())?;
                Some(folder.to_owned())
            });
            let request = PickRequest {
                title: tr("Choose download folder").to_owned(),
                folder: true,
                start,
            };
            self.picker.ask(ctx, request);
        }
        if let Some(folder) = self.picker.chosen()
            && let Some(track) = self.download.take()
        {
            self.open =
                match cx
                    .library
                    .download_track(&track.source, &track.path, &folder, track.mp3)
                {
                    Ok(()) => Open::Download {
                        track: Some(track),
                        cancelling: false,
                    },
                    Err(error) => Open::NotStarted { track, error },
                };
        }
    }

    fn not_started(&mut self, ctx: &Context, track: Wanted, error: String) -> Open {
        let mut again = false;
        let answer = widgets::dialog(ctx, tr("Download"), tr("Close"), "", |ui| {
            ui.label(download_name(&track.source, &track.path, track.mp3));
            ui.colored_label(SECONDARY_HIGHLIGHT, &error);
            again = ui.button(tr("Choose another folder")).clicked();
            true
        });
        if again {
            self.choose_folder(track);
            return Open::Nothing;
        }
        match answer {
            Some(_) => Open::Nothing,
            None => Open::NotStarted { track, error },
        }
    }

    /// Closing it leaves the download running.
    fn download_status(
        &mut self,
        ctx: &Context,
        cx: &mut PageContext,
        track: Option<Wanted>,
        mut cancelling: bool,
    ) -> Open {
        let Some(download) = cx.library.download() else {
            return Open::Nothing;
        };
        let running = matches!(download.state, DownloadState::Running(_));
        let (mut cancel, mut again) = (false, false);
        let close = if running { "Hide" } else { "Done" };
        let answer = widgets::dialog(ctx, tr("Download"), tr(close), "", |ui| {
            ui.label(&download.file_name);
            match &download.state {
                DownloadState::Running(done) => {
                    let text = if cancelling {
                        "Canceling…"
                    } else if download.mp3 {
                        "Downloading MP3…"
                    } else {
                        "Downloading original…"
                    };
                    ui.colored_label(SECONDARY, tr(text));
                    progress(ui, *done);
                    let button = Button::new(tr("Cancel download"));
                    cancel = ui.add_enabled(!cancelling, button).clicked();
                }
                DownloadState::Saved => {
                    let text = if download.mp3 {
                        "MP3 saved."
                    } else {
                        "Original track saved."
                    };
                    ui.colored_label(HIGHLIGHT, tr(text));
                }
                DownloadState::Failed(error) => {
                    ui.colored_label(SECONDARY_HIGHLIGHT, error);
                    if track.is_some() {
                        again = ui.button(tr("Choose another folder")).clicked();
                    }
                }
            }
            true
        });
        if cancel {
            cancelling = true;
            cx.library.cancel_download();
        }
        match (track, answer) {
            (Some(track), _) if again => {
                self.choose_folder(track);
                Open::Nothing
            }
            (_, Some(_)) => Open::Nothing,
            (track, None) => Open::Download { track, cancelling },
        }
    }
}

fn carry_out(cx: &mut PageContext, removal: Removal) {
    match removal {
        Removal::Folder(path) => cx.library.remove_folder(&path),
        Removal::Server(id) => cx.library.remove_source(&id),
    }
}

/// `None` while the size is unknown.
fn progress(ui: &mut Ui, done: Option<f64>) {
    ui.horizontal(|ui| {
        let Some(done) = done else {
            widgets::spinner(ui, 22.0);
            return;
        };
        let bar = ProgressBar::new(done as f32)
            .desired_width(ui.available_width() - 60.0)
            .desired_height(4.0)
            .fill(HIGHLIGHT);
        ui.add(bar);
        let percent = ((done * 100.0) as u32).to_string();
        ui.label(tr_args("%1%", &[&percent]));
    });
}

// ---- playlists

/// Asks for the name of a new playlist or for a new name; `name` holds the text.
#[derive(Default)]
pub struct NameDialog {
    pub name: String,
    shown: bool,
}

impl NameDialog {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            shown: false,
        }
    }

    /// The trimmed name when it was accepted, `Some(None)` when the user cancelled.
    pub fn show(&mut self, ctx: &Context, heading: &str) -> Option<Option<String>> {
        let answer = widgets::dialog(ctx, heading, tr("Save"), tr("Cancel"), |ui| {
            let hint = tr("Playlist name");
            let field = widgets::text_field(ui, tr("Name"), &mut self.name, hint, false);
            if !std::mem::replace(&mut self.shown, true) {
                field.request_focus();
            }
            !self.name.trim().is_empty()
        });
        answer.map(|accepted| accepted.then(|| self.name.trim().to_owned()))
    }
}

fn add_to_playlist(
    ctx: &Context,
    cx: &mut PageContext,
    items: Vec<TrackRef>,
    failed: bool,
) -> Open {
    let playlists = cx.library.playlists();
    let mut chosen = None;
    let mut new = false;
    let answer = widgets::dialog(ctx, tr("Add to playlist"), tr("Cancel"), "", |ui| {
        if failed {
            let text = tr("Could not add the tracks. Try again.");
            ui.colored_label(SECONDARY_HIGHLIGHT, text);
        } else {
            ui.colored_label(SECONDARY, tr_n("%n track(s)", items.len()));
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let highlighted = RowState {
            current: true,
            ..Default::default()
        };
        let art = Art::Icon(Icon::Add);
        new = setup::without_margin(ui, |ui| {
            widgets::media_row(ui, art, tr("New playlist…"), "", highlighted).clicked()
        });
        if playlists.is_empty() {
            ui.add_space(MEDIA_ROW / 3.0);
            ui.vertical_centered(|ui| {
                ui.colored_label(SECONDARY_HIGHLIGHT, tr("No playlists yet"));
                ui.colored_label(theme::DIM, tr("Create the first one above"));
            });
        }
        for playlist in playlists.iter() {
            let count = tr_n("%n track(s)", playlist.count);
            let art = Art::Icon(Icon::Playlist);
            let state = RowState::default();
            let row = setup::without_margin(ui, |ui| {
                widgets::media_row(ui, art, &playlist.name, &count, state)
            });
            if row.clicked() {
                chosen = Some(playlist.id);
            }
        }
        true
    });
    if new {
        let name = NameDialog::default();
        return Open::NewPlaylist { items, name };
    }
    if let Some(id) = chosen {
        return added(cx, id, items);
    }
    match answer {
        Some(_) => Open::Nothing,
        None => Open::AddToPlaylist { items, failed },
    }
}

/// The dialog stays open when the playlist could not be written, so nothing is lost silently.
fn added(cx: &mut PageContext, id: i64, items: Vec<TrackRef>) -> Open {
    if cx.library.add_to_playlist(id, &items) {
        return Open::Nothing;
    }
    Open::AddToPlaylist {
        items,
        failed: true,
    }
}

fn new_playlist(
    ctx: &Context,
    cx: &mut PageContext,
    items: Vec<TrackRef>,
    mut name: NameDialog,
) -> Open {
    match name.show(ctx, tr("New playlist")) {
        None => Open::NewPlaylist { items, name },
        Some(None) => Open::AddToPlaylist {
            items,
            failed: false,
        },
        Some(Some(name)) => match cx.library.create_playlist(&name) {
            Some(id) => added(cx, id, items),
            None => Open::AddToPlaylist {
                items,
                failed: true,
            },
        },
    }
}

// ---- questions

/// Nothing is sent before the user accepts.
fn find_tabs(ctx: &Context, mut query: String, mut instrument: usize) -> Open {
    let answer = widgets::dialog(ctx, tr("Find tabs"), tr("Open"), tr("Cancel"), |ui| {
        let instruments = [tr("Guitar"), tr("Bass")];
        setup::without_margin(ui, |ui| {
            widgets::combo(ui, tr("Instrument"), &instruments, &mut instrument)
        });
        widgets::text_field(ui, tr("Search for"), &mut query, "", false);
        let sent = [query.trim(), ["guitar", "bass"][instrument]].join(" ");
        let text = tr_args(
            "This opens %1 in the browser and sends it the text “%2”. Nothing else leaves the computer.",
            &["Songsterr", sent.trim()],
        );
        ui.label(RichText::new(text).small().color(SECONDARY));
        true
    });
    match answer {
        None => Open::FindTabs { query, instrument },
        Some(accepted) => {
            if accepted {
                let url = songsterr_url(query.trim(), instrument == 1);
                ctx.open_url(egui::OpenUrl::new_tab(url));
            }
            Open::Nothing
        }
    }
}

/// Data saver is on but the server cannot provide a smaller stream: the original is only played if the user agrees.
fn quality_question(ctx: &Context, cx: &mut PageContext) {
    let Some(question) = cx.player.quality_question() else {
        return;
    };
    let title = tr_args(
        "Data saver is not available on %1",
        &[&question.source_name],
    );
    let answer = widgets::dialog(ctx, &title, tr("Play original"), tr("Cancel"), |ui| {
        ui.colored_label(SECONDARY_HIGHLIGHT, &question.reason);
        ui.add_space(4.0);
        let text = "Play the original file instead? It uses more data. Shellbeat will not ask again for this server until it is restarted.";
        ui.colored_label(SECONDARY, tr(text));
        true
    });
    if let Some(original) = answer {
        cx.player.answer_quality_question(original, cx.library);
    }
}
