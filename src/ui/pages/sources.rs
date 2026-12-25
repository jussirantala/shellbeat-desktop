//! The Sources page: servers and local folders with their switches and scan results.

use directories::UserDirs;
use eframe::egui::{Align, Label, Layout, RichText, Ui, WidgetInfo, accesskit, vec2};

use super::server_form::ServerForm;
use super::setup::{self, PickRequest, Picker, Removal};
use crate::i18n::{tr, tr_args, tr_n};
use crate::library::{FolderRow, LibraryEvent, ServerRow};
use crate::ui::context::PageContext;
use crate::ui::icons::Icon;
use crate::ui::theme::{self, HIGHLIGHT, SECONDARY, SECONDARY_HIGHLIGHT};
use crate::ui::widgets::{self, IconButton};

#[derive(Default)]
pub struct SourcesPage {
    /// The folder picker; the server form gets one of the same kind for key files.
    pub picker: Picker,
    form: Option<ServerForm>,
}

impl SourcesPage {
    pub fn event(&mut self, event: &LibraryEvent) {
        if let Some(form) = &mut self.form {
            form.event(event);
        }
    }

    pub fn show(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        setup::add_folders(ui.ctx(), self.picker.chosen());
        if let Some(form) = &mut self.form {
            if form.show(ui, cx) {
                self.form = None;
                ui.ctx().request_repaint();
            }
            return;
        }
        setup::scroll_page(ui, "sources", |ui| self.list(ui, cx));
    }

    fn list(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        let updating = cx.library.indexing_scan();
        let state = if updating { "Updating library…" } else { "" };
        widgets::page_header(ui, tr("Sources"), tr(state));
        let idle = !cx.library.scanning();
        let mut edit = None;
        setup::padded(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let button = |ui: &mut Ui, enabled, text| {
                    let button = eframe::egui::Button::new(tr(text));
                    ui.add_enabled(enabled, button).clicked()
                };
                if button(ui, idle, "Add SFTP server") {
                    edit = Some(String::new());
                }
                if button(ui, idle && !self.picker.is_open(), "Add local folder") {
                    let music = UserDirs::new().and_then(|dirs| Some(dirs.audio_dir()?.to_owned()));
                    let request = PickRequest {
                        title: tr("Choose a folder with music.").to_owned(),
                        folder: true,
                        start: music,
                    };
                    self.picker.ask(ui.ctx(), request);
                }
                let any = cx.library.active_source_count() > 0;
                if button(ui, idle && any, "Scan all sources") {
                    cx.library.rescan();
                }
            });
        });

        widgets::section_header(ui, tr("SFTP servers"));
        let servers = cx.library.servers();
        setup::padded(ui, |ui| {
            if servers.is_empty() {
                let text = tr("No servers yet. Choose Add SFTP server to add one.");
                ui.label(setup::note(text));
            }
            for server in servers.iter() {
                if server_card(ui, cx, server) {
                    edit = Some(server.id.clone());
                }
            }
        });
        widgets::section_header(ui, tr("Local folders"));
        let folders = cx.library.local_folders();
        setup::padded(ui, |ui| {
            if folders.is_empty() {
                ui.label(setup::note(tr("No local folders yet.")));
                ui.label(setup::note(tr("Subfolders are included when scanning.")).small());
            }
            for folder in folders.iter() {
                folder_card(ui, cx, folder);
            }
        });
        if let Some(id) = edit {
            self.form = Some(ServerForm::open(cx.library, &id, self.picker.another()));
            ui.ctx().request_repaint();
        }
    }
}

/// The texts of a card at the left and `controls` at the right, in the middle of its height.
fn columns(ui: &mut Ui, width: f32, texts: impl FnOnce(&mut Ui), controls: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let text_width = (ui.available_width() - width).max(0.0);
        let height = ui
            .vertical(|ui| {
                ui.set_width(text_width);
                texts(ui);
            })
            .response
            .rect
            .height();
        let layout = Layout::right_to_left(Align::Center);
        ui.allocate_ui_with_layout(vec2(ui.available_width(), height), layout, controls);
    });
}

fn server_status(server: &ServerRow) -> String {
    if !server.enabled {
        tr("Switched off").to_owned()
    } else if !server.progress.is_empty() {
        server.progress.clone()
    } else if server.scanning {
        tr("Waiting to scan…").to_owned()
    } else if !server.mode_label.is_empty() {
        let tracks = tr_n("%n track(s)", server.tracks);
        joined(&[&server.mode_label, &tracks, &server.last_scan])
    } else {
        tr("Not scanned yet").to_owned()
    }
}

fn folder_status(folder: &FolderRow) -> String {
    if !folder.enabled {
        tr("Switched off").to_owned()
    } else if !folder.available {
        tr("Unavailable").to_owned()
    } else if folder.last_scan.is_empty() {
        tr("Local").to_owned()
    } else {
        let tracks = tr_n("%n track(s)", folder.tracks);
        joined(&[tr("Local"), &tracks, &folder.last_scan])
    }
}

fn joined(parts: &[&str]) -> String {
    let parts: Vec<_> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    parts.join(" · ")
}

/// True when the user wants to edit the server.
fn server_card(ui: &mut Ui, cx: &mut PageContext, server: &ServerRow) -> bool {
    let status = server_status(server);
    let small = |text: &str, color| RichText::new(text).small().color(color);
    let label = [server.name.as_str(), &status].join(", ");
    let card = setup::clickable(ui, &server.id, &label, true, |ui| {
        let texts = |ui: &mut Ui| {
            if !server.enabled {
                ui.set_opacity(0.6);
            }
            ui.add(Label::new(&server.name).truncate());
            let ServerRow {
                user, host, port, ..
            } = server;
            let address = format!("{user}@{host}:{port} · {}", server.root);
            ui.add(Label::new(small(&address, SECONDARY)).truncate());
            ui.label(small(&status, HIGHLIGHT));
            if server.enabled && !server.error.is_empty() && server.progress.is_empty() {
                let error = tr_args("Error: %1", &[&server.error]);
                ui.label(small(&error, SECONDARY_HIGHLIGHT));
            }
            if server.enabled && !server.warning.is_empty() {
                ui.label(small(&server.warning, SECONDARY_HIGHLIGHT));
            }
        };
        columns(ui, 60.0, texts, |ui| {
            let mut on = server.enabled;
            if widgets::switch_dot(ui, &mut on, &server.name).changed() {
                cx.library.set_source_enabled(&server.id, on);
            }
        });
    });
    let mut edit = card.clicked();
    widgets::context_menu(&card, |ui| {
        edit |= widgets::menu_item(ui, tr("Edit SFTP server"));
        if widgets::menu_item(ui, tr("Remove server")) {
            setup::remove_later(ui.ctx(), Removal::Server(server.id.clone()));
        }
    });
    edit
}

fn folder_card(ui: &mut Ui, cx: &mut PageContext, folder: &FolderRow) {
    let status = folder_status(folder);
    let remove = |ui: &mut Ui| {
        if widgets::menu_item(ui, tr("Remove")) {
            setup::remove_later(ui.ctx(), Removal::Folder(folder.path.clone()));
        }
    };
    let label = [folder.path.as_str(), &status].join(", ");
    let card = setup::clickable(ui, &folder.path, &label, true, |ui| {
        let texts = |ui: &mut Ui| {
            if !folder.enabled {
                ui.set_opacity(0.6);
            }
            ui.add(Label::new(&folder.path).truncate());
            ui.label(RichText::new(&status).small().color(theme::SECONDARY));
        };
        columns(ui, 100.0, texts, |ui| {
            let mut on = folder.enabled;
            if widgets::switch_dot(ui, &mut on, &folder.path).changed() {
                cx.library.set_folder_enabled(&folder.path, on);
            }
            let more = tr_args("Menu of %1", &[&folder.path]);
            widgets::menu_button(ui, IconButton::new(Icon::More, &more), remove);
        });
    });
    // Unlike a server, a folder has nothing to open.
    card.widget_info(|| WidgetInfo::labeled(accesskit::Role::ListItem, true, &label));
    widgets::context_menu(&card, remove);
}
