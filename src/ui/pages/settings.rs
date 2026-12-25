//! The Settings page: playback quality, what Now playing shows, online features, the language and about.

use std::sync::LazyLock;

use eframe::egui::{Label, RichText, Sense, Ui};

use super::setup;
use crate::i18n::{Language, tr, tr_args};
use crate::library::{EncoderState, LibraryEvent, ServerRow};
use crate::settings::QualityMode;
use crate::ui::context::PageContext;
use crate::ui::theme::{self, HIGHLIGHT, SECONDARY};
use crate::ui::widgets;

const PRESETS: [&str; 5] = [
    "Low · 64 kbps · about 29 MB/h",
    "Balanced · 96 kbps · about 43 MB/h",
    "High · 128 kbps · about 58 MB/h",
    "Very high · 256 kbps · about 115 MB/h",
    "Maximum · 320 kbps · about 144 MB/h",
];

/// Wrapped once, so that every row of the long list has the same height.
static NOTICES: LazyLock<Vec<String>> = LazyLock::new(|| {
    include_str!("../../../THIRD-PARTY-NOTICES.md")
        .lines()
        .filter(|line| !line.starts_with("```"))
        .flat_map(wrapped)
        .collect()
});

/// Lines that fit in the narrowest window. A word that is longer stays whole.
fn wrapped(line: &str) -> Vec<String> {
    const WIDTH: usize = 80;
    let indent = &line[..line.len() - line.trim_start().len()];
    let mut lines = vec![indent.to_owned()];
    for word in line.split_whitespace() {
        let last = lines.last_mut().expect("starts with one line");
        let first = last.len() == indent.len();
        if !first && last.chars().count() + word.chars().count() >= WIDTH {
            lines.push(format!("{indent}{word}"));
        } else {
            if !first {
                last.push(' ');
            }
            last.push_str(word);
        }
    }
    lines
}

#[derive(Default)]
pub struct SettingsPage {
    /// Shows the licences of the libraries and fonts instead of the settings.
    notices: bool,
}

impl SettingsPage {
    /// Everything shown is read from the library in each frame.
    pub fn event(&mut self, _event: &LibraryEvent) {}

    pub fn show(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        if self.notices {
            self.notices = !notices(ui);
            return;
        }
        setup::scroll_page(ui, "settings", |ui| {
            widgets::page_header(ui, tr("Playback preferences"), "");
            streaming(ui, cx);
            encoders(ui, cx);
            library_and_online(ui, cx);
            self.language_and_about(ui, cx);
        });
    }

    fn language_and_about(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        widgets::section_header(ui, tr("Language"));
        // A language is named in itself, so that its speakers find it.
        let names = [tr("System language"), "English", "Suomi"];
        let languages = [Language::System, Language::English, Language::Finnish];
        let current = cx.library.settings().language;
        let mut chosen = languages.iter().position(|l| *l == current).unwrap_or(0);
        if widgets::combo(ui, tr("Language"), &names, &mut chosen).changed() {
            cx.library.set_language(languages[chosen]);
        }

        widgets::section_header(ui, tr("About"));
        setup::padded(ui, |ui| {
            ui.label("Shellbeat Desktop");
            let version = tr_args("Version %1", &[env!("CARGO_PKG_VERSION")]);
            ui.label(setup::note(&version).small());
            let license = tr_args("License: %1", &["PolyForm Noncommercial 1.0.0"]);
            ui.label(setup::note(&license).small());
            let address = env!("CARGO_PKG_REPOSITORY");
            ui.hyperlink_to(address.trim_start_matches("https://"), address);
            ui.add_space(4.0);
            if ui.button(tr("Third-party notices")).clicked() {
                self.notices = true;
            }
        });
    }
}

fn streaming(ui: &mut Ui, cx: &mut PageContext) {
    widgets::section_header(ui, tr("Streaming quality"));
    let mut mode = usize::from(cx.library.settings().quality_mode == QualityMode::DataSaver);
    let modes = [tr("Original"), tr("Data saver")];
    if widgets::combo(ui, tr("Quality"), &modes, &mut mode).changed() {
        cx.library.set_quality_mode(if mode == 1 {
            QualityMode::DataSaver
        } else {
            QualityMode::Original
        });
    }
    ui.add_enabled_ui(mode == 1, |ui| {
        let mut preset = usize::from(cx.library.settings().quality_preset);
        let label = tr("Data saver sound quality");
        if widgets::combo(ui, label, &PRESETS.map(tr), &mut preset).changed() {
            cx.library.set_quality_preset(preset as u8);
        }
    });
    let about = "A smaller audio stream for SFTP tracks. Nothing is saved on the server. Needs ffmpeg on the server.";
    setup::padded(ui, |ui| ui.label(setup::note(tr(about))));
}

fn encoders(ui: &mut Ui, cx: &mut PageContext) {
    widgets::section_header(ui, tr("Data saver per server"));
    let servers = cx.library.servers();
    if servers.is_empty() {
        setup::padded(ui, |ui| {
            ui.label(setup::note(tr("No SFTP servers yet.")));
        });
    }
    for server in servers.iter() {
        let status = encoder_status(server);
        let label = [server.name.as_str(), &status].join(", ");
        let row = setup::clickable(ui, &server.id, &label, false, |ui| {
            ui.add(Label::new(&server.name).truncate());
            let color = match server.encoder {
                EncoderState::Available if server.enabled => HIGHLIGHT,
                _ => SECONDARY,
            };
            ui.label(RichText::new(&status).small().color(color));
        });
        if row.clicked() {
            cx.library.check_encoder(&server.id); // does nothing during a check
        }
    }
}

fn encoder_status(server: &ServerRow) -> String {
    match &server.encoder {
        _ if !server.enabled => tr("Switched off").to_owned(),
        EncoderState::Unknown => tr("Not checked yet · click to check").to_owned(),
        EncoderState::Checking => tr("Checking…").to_owned(),
        EncoderState::Available => tr("Data saver available").to_owned(),
        EncoderState::Missing(why) => tr_args("Not available (%1)", &[why]),
        EncoderState::Failed(why) => tr_args("Could not check (%1)", &[why]),
    }
}

fn library_and_online(ui: &mut Ui, cx: &mut PageContext) {
    let settings = cx.library.settings();
    let mut hide = settings.hide_duplicates;
    let mut covers = settings.online_covers;
    let mut lyrics = settings.online_lyrics;
    let mut tabs = settings.online_tabs;
    let mut shown = usize::from(settings.now_playing_lyrics);

    let choices = [tr("Cover art"), tr("Lyrics")];
    if widgets::combo(ui, tr("Now playing shows"), &choices, &mut shown).changed() {
        cx.library.set_now_playing_lyrics(shown == 1);
    }
    let switch = |ui: &mut Ui, on: &mut bool, title, description| {
        widgets::switch(ui, on, tr(title), tr(description)).changed()
    };
    let text = "Local copies always win over SFTP copies. Otherwise, prefer lossless audio, then higher bitrate, then higher sample rate.";
    if switch(ui, &mut hide, "Hide duplicates", text) {
        cx.library.set_hide_duplicates(hide);
    }
    widgets::section_header(ui, tr("Online features"));
    let text = "All off by default. Your music files and sources are never uploaded; only the text named below is sent, and only when you use the feature.";
    setup::padded(ui, |ui| ui.label(setup::note(tr(text)).small()));
    let text = "Sends artist and album names to MusicBrainz and the Cover Art Archive for albums without a cover.";
    if switch(ui, &mut covers, "Cover art lookup", text) {
        cx.library.set_online_covers(covers);
    }
    let text = "Sends title, artist, album and length to LRCLIB when a track has no embedded or sidecar lyrics.";
    if switch(ui, &mut lyrics, "Online lyrics", text) {
        cx.library.set_online_lyrics(lyrics);
    }
    let text = "Shows “Find guitar or bass tabs” on Now playing. It opens Songsterr in the browser with the artist and title.";
    if switch(ui, &mut tabs, "Tab search", text) {
        cx.library.set_online_tabs(tabs);
    }
}

/// True when the user goes back.
fn notices(ui: &mut Ui) -> bool {
    let back = setup::header_with_back(ui, tr("Third-party notices"));
    let height = ui.text_style_height(&eframe::egui::TextStyle::Small) + 2.0;
    widgets::virtual_list(ui, "notices", NOTICES.len(), height, None, |ui, i| {
        ui.horizontal(|ui| {
            ui.add_space(theme::MARGIN);
            // Rows that take the focus let the arrow and page keys scroll the list.
            let text = setup::note(&NOTICES[i]).small();
            ui.add(Label::new(text).truncate().sense(Sense::click()))
        })
        .inner
    });
    back
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_are_wrapped() {
        assert_eq!(wrapped(""), [""]);
        assert_eq!(wrapped("  a  b"), ["  a b"]);
        let line = format!("  {} {}", "x".repeat(50), "é".repeat(50));
        let parts = ["x".repeat(50), "é".repeat(50)].map(|word| format!("  {word}"));
        assert_eq!(wrapped(&line), parts);
        assert!(
            NOTICES
                .iter()
                .any(|line| line.contains("SIL OPEN FONT LICENSE"))
        );
    }
}
