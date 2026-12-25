//! Shared by the setup pages: native pickers, the removal and adding of sources, and the page layout.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread;

use eframe::egui::{
    self, Context, FocusDirection, Frame, Id, Margin, Rect, Response, RichText, ScrollArea, Sense,
    Ui, UiBuilder, Vec2, WidgetInfo, accesskit, vec2,
};

use crate::i18n::tr;
use crate::ui::icons::Icon;
use crate::ui::theme::{self, MARGIN};
use crate::ui::widgets::{self, IconButton};

pub struct PickRequest {
    pub title: String,
    /// Choose a folder, otherwise a file.
    pub folder: bool,
    /// Where the picker opens; the system decides when `None`.
    pub start: Option<PathBuf>,
}

/// Takes the chosen path, or `None` when the user cancelled. May be called from any thread.
pub type Answer = Box<dyn FnOnce(Option<PathBuf>) + Send>;
type Open = dyn Fn(PickRequest, Answer);

/// The system's folder or file picker. The window keeps running while it is open.
pub struct Picker {
    open: Arc<Open>,
    answer: Option<Receiver<Option<PathBuf>>>,
}

impl Default for Picker {
    fn default() -> Self {
        Self::new(native_picker)
    }
}

impl Picker {
    /// A picker that calls `open`; tests answer without a window.
    pub fn new(open: impl Fn(PickRequest, Answer) + 'static) -> Self {
        Self {
            open: Arc::new(open),
            answer: None,
        }
    }

    /// Another picker of the same kind, with its own answer.
    pub fn another(&self) -> Self {
        Self {
            open: self.open.clone(),
            answer: None,
        }
    }

    /// Call it on the UI thread. Does nothing while the picker is open.
    pub fn ask(&mut self, ctx: &Context, request: PickRequest) {
        if self.is_open() {
            return;
        }
        let (sender, receiver) = channel();
        let ctx = ctx.clone();
        self.answer = Some(receiver);
        (self.open)(
            request,
            Box::new(move |path| {
                let _ = sender.send(path);
                ctx.request_repaint();
            }),
        );
    }

    pub fn is_open(&self) -> bool {
        self.answer.is_some()
    }

    /// The path that the user chose, once.
    pub fn chosen(&mut self) -> Option<PathBuf> {
        let answer = self.answer.as_ref()?.try_recv();
        if answer != Err(TryRecvError::Empty) {
            self.answer = None;
        }
        answer.ok().flatten()
    }
}

fn native_picker(request: PickRequest, answer: Answer) {
    let mut dialog = rfd::AsyncFileDialog::new().set_title(request.title);
    if let Some(start) = request.start.filter(|start| start.is_dir()) {
        dialog = dialog.set_directory(start);
    }
    // macOS lets only the main thread open it, as a sheet of the window; Windows opens it on a thread of its own.
    // Neither waits here: another thread waits for the user.
    if request.folder {
        wait(dialog.pick_folder(), answer);
    } else {
        wait(dialog.pick_file(), answer);
    }
}

fn wait(picked: impl Future<Output = Option<rfd::FileHandle>> + Send + 'static, answer: Answer) {
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let file = runtime.ok().and_then(|runtime| runtime.block_on(picked));
        answer(file.map(|file| file.path().to_owned()));
    });
}

/// A source to remove when the countdown in the dialogs layer ends, wherever the user is by then.
#[derive(Debug, Clone, PartialEq)]
pub enum Removal {
    Folder(String),
    Server(String),
}

fn removal_id() -> Id {
    Id::unique("pending removal")
}

pub fn remove_later(ctx: &Context, removal: Removal) {
    ctx.data_mut(|data| data.insert_temp(removal_id(), Some(removal)));
    ctx.request_repaint();
}

pub(super) fn take_removal(ctx: &Context) -> Option<Removal> {
    ctx.data_mut(|data| data.remove_temp(removal_id()))
        .flatten()
}

fn folders_id() -> Id {
    Id::unique("folders to add")
}

/// Hands folders to the dialogs layer, which adds them one after the other: the library takes none during a scan.
pub fn add_folders(ctx: &Context, folders: impl IntoIterator<Item = PathBuf>) {
    ctx.data_mut(|data| {
        let waiting: &mut Vec<PathBuf> = data.get_temp_mut_or_default(folders_id());
        waiting.extend(folders);
    });
}

pub(super) fn take_folders(ctx: &Context) -> Vec<PathBuf> {
    let waiting = ctx.data_mut(|data| data.remove_temp(folders_id()));
    waiting.unwrap_or_default()
}

/// The content of a page that scrolls as a whole and follows the keyboard focus.
pub(super) fn scroll_page(ui: &mut Ui, id: &str, add_contents: impl FnOnce(&mut Ui)) {
    ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(theme::GAP, 6.0);
            add_contents(ui);
            ui.add_space(MARGIN);
            let focused = ui.memory(|memory| memory.focused());
            let focused = focused.and_then(|id| ui.ctx().read_response(id));
            if let Some(response) = focused
                && response.gained_focus()
                && response.layer_id == ui.layer_id()
                && response
                    .focused_via()
                    .is_some_and(|via| via != FocusDirection::None)
            {
                ui.scroll_to_rect(response.rect.expand(MARGIN), None);
            }
        });
}

/// A page header with a back button at the left; true when it was pressed.
pub(super) fn header_with_back(ui: &mut Ui, title: &str) -> bool {
    let header = widgets::page_header(ui, title, "").rect;
    let place = Rect::from_min_size(header.min + vec2(MARGIN - 8.0, 13.0), Vec2::splat(36.0));
    let clicked = ui
        .scope_builder(UiBuilder::new().max_rect(place), |ui| {
            ui.add(IconButton::new(Icon::Back, tr("Back"))).clicked()
        })
        .inner;
    // Escape first leaves the focused field or an open menu.
    let idle =
        ui.memory(|memory| memory.focused().is_none()) && !egui::Popup::is_any_open(ui.ctx());
    clicked || (idle && ui.input(|input| input.key_pressed(egui::Key::Escape)))
}

/// Content between the margins of the page.
pub(super) fn padded<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .inner_margin(Margin::symmetric(MARGIN as i8, 0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui)
        })
        .inner
}

/// Takes back the page margin that rows and choices have, for use in a dialog with a margin of its own.
pub(super) fn without_margin<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let margin = Margin::symmetric(-(MARGIN as i8), 0);
    let frame = Frame::new().outer_margin(margin);
    frame.show(ui, add_contents).inner
}

pub(super) fn note(text: &str) -> RichText {
    RichText::new(text).color(theme::SECONDARY)
}

/// A block that can be clicked anywhere except on the widgets inside it. `card` gives it the teal fill.
pub(super) fn clickable(
    ui: &mut Ui,
    id: &str,
    label: &str,
    card: bool,
    add_contents: impl FnOnce(&mut Ui),
) -> Response {
    let builder = UiBuilder::new().id_salt(id).sense(Sense::click());
    let response = ui
        .scope_builder(builder, |ui| {
            let own = ui.response();
            let fill = if own.is_pointer_button_down_on() {
                theme::PRESSED
            } else if card {
                theme::CARD
            } else {
                egui::Color32::TRANSPARENT
            };
            let hover = if own.hovered() || own.context_menu_opened() {
                theme::HOVER
            } else {
                egui::Color32::TRANSPARENT
            };
            let margin = Margin::symmetric(if card { 10 } else { MARGIN as i8 }, 9);
            let outer = Frame::new().fill(fill).corner_radius(theme::RADIUS);
            outer.show(ui, |ui| {
                let inner = Frame::new().fill(hover).corner_radius(theme::RADIUS);
                inner.inner_margin(margin).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;
                    add_contents(ui);
                });
            });
        })
        .response;
    response.widget_info(|| WidgetInfo::labeled(accesskit::Role::Button, true, label));
    widgets::focus_ring(ui, &response, response.rect);
    response
}
