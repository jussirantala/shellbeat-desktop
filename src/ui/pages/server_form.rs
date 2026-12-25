//! Adding and editing an SFTP server: its fields, the connection test and the review of host keys.

use std::path::PathBuf;

use directories::UserDirs;
use eframe::egui::{Button, Key, Label, Response, RichText, Ui, vec2};

use super::setup::{self, PickRequest, Picker, Removal};
use crate::i18n::{tr, tr_args};
use crate::library::{AlternativeResult, Library, LibraryEvent, SourceDraft, TestResult};
use crate::model::ScanMode;
use crate::ui::context::PageContext;
use crate::ui::shell::PLAYER_BAR;
use crate::ui::theme::{self, GAP, HIGHLIGHT, SECONDARY, SECONDARY_HIGHLIGHT};
use crate::ui::widgets::{self, Countdown, UndoBar};

pub struct ServerForm {
    draft: SourceDraft,
    has_key: bool,
    key_message: String,
    picker: Picker,
    /// This form started the running test, not one that was closed since.
    testing: bool,
    result: Option<TestResult>,
    /// What is wrong with the fields, from the last test or save.
    test_error: String,
    save_error: String,
    replacing: Option<Replacing>,
}

/// The countdown before another key becomes the trusted one of a server.
struct Replacing {
    bar: UndoBar,
    host: String,
    port: u16,
    fingerprint: String,
}

impl ServerForm {
    /// The form of the server `id`, or an empty one when it is unknown.
    pub fn open(library: &Library, id: &str, picker: Picker) -> Self {
        let draft = library.source_draft(id);
        Self {
            has_key: library.has_key(&draft.id),
            draft,
            key_message: String::new(),
            picker,
            testing: false,
            result: None,
            test_error: String::new(),
            save_error: String::new(),
            replacing: None,
        }
    }

    pub fn event(&mut self, event: &LibraryEvent) {
        if let LibraryEvent::TestFinished(result) = event
            && std::mem::take(&mut self.testing)
        {
            self.result = Some((**result).clone());
        }
    }

    /// True when the form is done and can be closed.
    pub fn show(&mut self, ui: &mut Ui, cx: &mut PageContext) -> bool {
        self.import_key(cx.library);
        self.finish_replacing(ui, cx);
        let mut close = false;
        setup::scroll_page(ui, &format!("server {}", self.draft.id), |ui| {
            let title = if self.draft.existing {
                "Edit SFTP server"
            } else {
                "Add SFTP server"
            };
            close = setup::header_with_back(ui, tr(title));
            ui.spacing_mut().item_spacing.y = 10.0;
            self.fields(ui);
            setup::padded(ui, |ui| {
                self.test_section(ui, cx);
                ui.add_space(GAP);
                close |= self.end_section(ui, cx);
            });
        });
        close
    }

    // ---- fields

    fn fields(&mut self, ui: &mut Ui) {
        let mut next = false;
        let draft = &mut self.draft;
        setup::padded(ui, |ui| {
            field(ui, "Name", &mut draft.name, "", false, &mut next);
            ui.horizontal_top(|ui| {
                let port_width = 110.0;
                let host_width = ui.available_width() - port_width - 2.0 * GAP;
                ui.vertical(|ui| {
                    ui.set_width(host_width);
                    field(ui, "Host", &mut draft.host, "", false, &mut next);
                });
                ui.add_space(GAP);
                ui.vertical(|ui| {
                    ui.set_width(port_width);
                    field(ui, "Port", &mut draft.port, "", false, &mut next);
                });
            });
            let alternative = &mut draft.alternative;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                field(ui, "Alternative address", alternative, "", false, &mut next);
                small(
                    ui,
                    tr("Used when the main address can't be reached, for example over a VPN."),
                );
            });
            field(ui, "User name", &mut draft.user, "", false, &mut next);
            let root = &mut draft.root;
            field(ui, "Remote music folder", root, "", false, &mut next);
        });

        let mut login = usize::from(draft.use_key);
        let logins = [tr("Password"), tr("Private key")];
        widgets::combo(ui, tr("Sign in with"), &logins, &mut login);
        draft.use_key = login == 1;
        if draft.use_key {
            self.key_fields(ui, &mut next);
        } else {
            let hint = saved_hint(draft.has_password);
            setup::padded(ui, |ui| {
                field(ui, "Password", &mut draft.password, hint, true, &mut next);
            });
        }

        let mut mode = usize::from(self.draft.scan_mode == ScanMode::SftpOnly);
        let modes = [tr("Automatic"), tr("SFTP only")];
        ui.spacing_mut().item_spacing.y = 0.0;
        widgets::combo(ui, tr("Scan mode"), &modes, &mut mode);
        let (mode, description) = if mode == 0 {
            let text = "Use ffprobe on the server when available, otherwise read tags over SFTP.";
            (ScanMode::Auto, text)
        } else {
            let text = "Never run commands on the server; read tags over SFTP.";
            (ScanMode::SftpOnly, text)
        };
        self.draft.scan_mode = mode;
        setup::padded(ui, |ui| small(ui, tr(description)));
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.add_space(GAP);
    }

    fn key_fields(&mut self, ui: &mut Ui, next: &mut bool) {
        setup::padded(ui, |ui| {
            let text = if self.has_key {
                "Replace private key…"
            } else {
                "Import private key…"
            };
            let button = Button::new(tr(text));
            if ui.add_enabled(!self.picker.is_open(), button).clicked() {
                let request = PickRequest {
                    title: tr("Choose private key").to_owned(),
                    folder: false,
                    start: key_folder(),
                };
                self.picker.ask(ui.ctx(), request);
            }
            let status = if !self.key_message.is_empty() {
                &self.key_message
            } else if self.has_key {
                tr("A key is stored privately in the app.")
            } else {
                tr("Pick a key file. It is copied into the app's private storage.")
            };
            small(ui, status);
            let draft = &mut self.draft;
            let hint = saved_hint(draft.has_passphrase && !draft.clear_passphrase);
            let passphrase = &mut draft.passphrase;
            let label = "Key passphrase (optional)";
            field(ui, label, passphrase, hint, true, next);
        });
        if self.draft.has_passphrase {
            let text = tr("Remove the saved passphrase");
            widgets::switch(ui, &mut self.draft.clear_passphrase, text, "");
        }
    }

    fn import_key(&mut self, library: &Library) {
        let Some(path) = self.picker.chosen() else {
            return;
        };
        self.key_message = match library.import_key(&self.draft.id, &path) {
            Ok(()) => {
                self.has_key = true;
                tr("Key imported into private storage.").to_owned()
            }
            Err(error) => error,
        };
    }

    // ---- connection test and host keys

    fn test(&mut self, library: &mut Library) {
        self.result = None;
        self.test_error.clear();
        match library.test_connection(&self.draft) {
            Ok(()) => self.testing = true,
            Err(error) => self.test_error = error,
        }
    }

    /// The fields still name the server that was tested: only then its key can be trusted.
    fn is_tested(&self, host: &str, port: u16) -> bool {
        self.draft.host.trim() == host && self.draft.port.trim().parse() == Ok(port)
    }

    fn test_section(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        let testing = cx.library.testing();
        ui.horizontal(|ui| {
            let text = if testing {
                "Testing…"
            } else {
                "Test connection"
            };
            let button = Button::new(tr(text)).min_size(vec2(154.0, 36.0));
            if ui.add_enabled(!testing, button).clicked() {
                self.test(cx.library);
            }
            if testing {
                widgets::spinner(ui, 22.0);
            }
        });
        let draft = &self.draft;
        let (typed, saved, texts) = if draft.use_key {
            let texts = [
                "Tests with the passphrase typed above",
                "Tests with the saved passphrase",
            ];
            (&draft.passphrase, draft.has_passphrase, texts)
        } else {
            let texts = [
                "Tests with the password typed above",
                "Tests with the saved password",
            ];
            (&draft.password, draft.has_password, texts)
        };
        if !typed.is_empty() {
            small(ui, tr(texts[0]));
        } else if saved {
            small(ui, tr(texts[1]));
        }
        if !self.test_error.is_empty() {
            ui.colored_label(SECONDARY_HIGHLIGHT, &self.test_error);
        }
        let Some(result) = self.result.clone() else {
            return;
        };
        let message = match result.message.as_str() {
            "" => tr("cannot connect to the server").to_owned(),
            message => message.to_owned(),
        };
        let message = match result.alternative {
            Some(_) => tr_args("Main address: %1", &[&message]),
            None => message,
        };
        outcome(ui, &message, result.ok, result.changed_key);
        if let Some(alternative) = &result.alternative {
            alternative_result(ui, alternative);
        }
        let can_trust = self.is_tested(&result.host, result.port) && !testing;
        if result.needs_trust {
            fingerprints(ui, &[("Host key fingerprint:", &result.fingerprint)]);
            let button = Button::new(tr("Trust this host key"));
            if ui.add_enabled(can_trust, button).clicked() {
                self.trust(cx.library, &result.host, result.port, &result.fingerprint);
            }
        }
        if result.changed_key {
            fingerprints(
                ui,
                &[
                    ("Trusted key:", &result.trusted_key),
                    ("Key the server presents now:", &result.fingerprint),
                ],
            );
            let advice = "Replace the trusted key only if you know why it changed, for example the server was reinstalled. Check the new fingerprint with the server's owner first.";
            ui.label(RichText::new(tr(advice)).small().color(SECONDARY_HIGHLIGHT));
            let button = Button::new(tr("Replace trusted key"));
            let enabled = can_trust && self.replacing.is_none();
            if ui.add_enabled(enabled, button).clicked() {
                self.replacing = Some(Replacing {
                    bar: UndoBar::new(tr("Replacing trusted key")),
                    host: result.host,
                    port: result.port,
                    fingerprint: result.fingerprint,
                });
            }
        }
    }

    fn trust(&mut self, library: &mut Library, host: &str, port: u16, fingerprint: &str) {
        library.trust_host(host, port, fingerprint);
        self.test(library);
    }

    fn finish_replacing(&mut self, ui: &Ui, cx: &mut PageContext) {
        let bottom = bar_height(cx);
        let Some(replacing) = &mut self.replacing else {
            return;
        };
        let Some(end) = replacing.bar.show(ui.ctx(), bottom) else {
            return;
        };
        let Some(key) = self.replacing.take() else {
            return;
        };
        // Only the key that the user saw, for the server that the form still names.
        let still_shown = self.result.as_ref().is_some_and(|result| {
            result.changed_key
                && (&result.host, result.port, &result.fingerprint)
                    == (&key.host, key.port, &key.fingerprint)
        });
        if end == Countdown::Finished
            && still_shown
            && self.is_tested(&key.host, key.port)
            && !cx.library.testing()
        {
            self.trust(cx.library, &key.host, key.port, &key.fingerprint);
        }
    }

    // ---- save and remove

    fn end_section(&mut self, ui: &mut Ui, cx: &mut PageContext) -> bool {
        let (mut close, mut failed) = (false, false);
        ui.horizontal(|ui| {
            let save = RichText::new(tr("Save")).font(theme::semibold(theme::BODY_SIZE));
            if ui
                .add(Button::new(save).min_size(vec2(154.0, 36.0)))
                .clicked()
            {
                match cx.library.save_source(&self.draft) {
                    Ok(()) => close = true,
                    Err(error) => (self.save_error, failed) = (error, true),
                }
            }
            if self.draft.existing && ui.button(tr("Remove server")).clicked() {
                setup::remove_later(ui.ctx(), Removal::Server(self.draft.id.clone()));
                close = true;
            }
        });
        if !self.save_error.is_empty() {
            let error = ui.colored_label(SECONDARY_HIGHLIGHT, &self.save_error);
            if failed {
                error.scroll_to_me(None);
            }
        }
        close
    }
}

/// The space at the bottom of the window that notices keep free.
pub(super) fn bar_height(cx: &PageContext) -> f32 {
    if cx.player.has_track() {
        PLAYER_BAR
    } else {
        0.0
    }
}

fn saved_hint(saved: bool) -> &'static str {
    if saved {
        "Saved (leave empty to keep)"
    } else {
        ""
    }
}

/// Where OpenSSH keeps the keys of the user.
fn key_folder() -> Option<PathBuf> {
    let folder = UserDirs::new()?.home_dir().join(".ssh");
    folder.is_dir().then_some(folder)
}

/// A text field; Enter in it moves on to the next one through `next`.
fn field(
    ui: &mut Ui,
    label: &str,
    text: &mut String,
    hint: &str,
    password: bool,
    next: &mut bool,
) -> Response {
    let response = widgets::text_field(ui, tr(label), text, tr(hint), password);
    if std::mem::take(next) {
        response.request_focus();
        response.scroll_to_me(None);
    }
    *next = response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
    response
}

fn small(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).small().color(SECONDARY));
}

fn outcome(ui: &mut Ui, message: &str, ok: bool, warning: bool) {
    let color = if ok || warning {
        HIGHLIGHT
    } else {
        SECONDARY_HIGHLIGHT
    };
    let mut text = RichText::new(message).color(color);
    if warning {
        text = text.font(theme::semibold(theme::BODY_SIZE));
    }
    ui.label(text);
}

/// Titles with a key under each; the keys can be selected and copied.
fn fingerprints(ui: &mut Ui, keys: &[(&str, &str)]) {
    for (title, key) in keys {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(RichText::new(tr(title)).small());
            let key = RichText::new(*key).font(theme::regular(theme::SMALL_SIZE));
            ui.add(Label::new(key).wrap().selectable(true));
        });
    }
}

fn alternative_result(ui: &mut Ui, result: &AlternativeResult) {
    let message = tr_args("Alternative address: %1", &[&result.message]);
    outcome(ui, &message, result.ok, result.mismatch);
    if result.mismatch {
        fingerprints(
            ui,
            &[
                ("Trusted key of the main address:", &result.main_key),
                ("Key the alternative address presents:", &result.fingerprint),
            ],
        );
        let advice = "The alternative address is only used when it presents the same key as the main address. If this is the same server, fix the key on the main address first; otherwise check the address.";
        ui.label(RichText::new(tr(advice)).small().color(SECONDARY_HIGHLIGHT));
    }
}
