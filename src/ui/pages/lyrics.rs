//! The lyrics of the current track, in the place of the cover.

use std::time::Duration;

use eframe::egui::text::LayoutJob;
use eframe::egui::{
    Align, EventFilter, Key, Label, Modifiers, Rect, RichText, ScrollArea, Sense, Ui, UiBuilder,
    Vec2, WidgetInfo, accesskit, vec2,
};

use crate::i18n::{tr, tr_args};
use crate::library::LibraryEvent;
use crate::lyrics::{Lyrics, LyricsOrigin, LyricsResult};
use crate::ui::context::PageContext;
use crate::ui::theme::{self, HIGHLIGHT, PRIMARY, SECONDARY};
use crate::ui::widgets;

#[derive(Debug, Clone, PartialEq, Hash)]
struct Asked {
    source: String,
    path: String,
    /// The setting at the time of the question; changing it asks again.
    online: bool,
}

#[derive(Default)]
pub struct LyricsView {
    asked: Option<Asked>,
    /// `None` while the answer is awaited.
    result: Option<LyricsResult>,
    /// The line and the size of the view when it was last centred.
    centred: Option<(usize, Vec2)>,
    clicked: bool,
}

impl LyricsView {
    pub fn event(&mut self, event: &LibraryEvent) {
        match event {
            LibraryEvent::LyricsReady {
                source,
                path,
                result,
            } => {
                let current = self.asked.as_ref().is_some_and(|asked| {
                    // An answer from before online lyrics were switched off is not shown.
                    let allowed = asked.online || result.origin != LyricsOrigin::Online;
                    (&asked.source, &asked.path) == (source, path) && allowed
                });
                if current {
                    self.result = Some(result.clone());
                    self.centred = None;
                }
            }
            // The track may not have been known when the lyrics were asked for.
            LibraryEvent::LibraryChanged if !self.found() => self.asked = None,
            _ => {}
        }
    }

    pub fn found(&self) -> bool {
        self.lyrics().is_some()
    }

    pub fn loading(&self) -> bool {
        self.asked.is_some() && self.result.is_none()
    }

    /// "Source: …" of the lyrics, empty when there are none.
    pub fn source_text(&self) -> String {
        let origin = self.result.as_ref().filter(|_| self.found());
        let origin = match origin.map(|result| result.origin) {
            Some(LyricsOrigin::Embedded) => tr("File tags").to_owned(),
            Some(LyricsOrigin::Sidecar(extension)) => {
                tr_args("%1 file next to the track", &[extension])
            }
            Some(LyricsOrigin::Online) => "LRCLIB".to_owned(),
            Some(LyricsOrigin::None) | None => return String::new(),
        };
        tr_args("Source: %1", &[&origin])
    }

    /// The lyrics were clicked in this frame: show the cover again.
    pub fn clicked(&self) -> bool {
        self.clicked
    }

    fn lyrics(&self) -> Option<&Lyrics> {
        let lyrics = self.result.as_ref()?.lyrics.as_ref()?;
        (!lyrics.is_empty()).then_some(lyrics)
    }

    /// Asks for the lyrics when the track or the online setting changed. [`Self::show`] does it too; call it while
    /// the cover is shown to learn whether there are lyrics.
    pub fn update(&mut self, cx: &mut PageContext) {
        let online = cx.library.settings().online_lyrics;
        let wanted = cx.player.current().map(|track| Asked {
            source: track.source.clone(),
            path: track.path.clone(),
            online,
        });
        if wanted == self.asked {
            return;
        }
        self.asked = wanted;
        self.result = None;
        self.centred = None;
        if let Some(asked) = &self.asked {
            cx.library.request_lyrics(&asked.source, &asked.path);
        }
    }

    /// Fills `ui`.
    pub fn show(&mut self, ui: &mut Ui, cx: &mut PageContext) {
        self.update(cx);
        let area = ui.max_rect();
        // Under the text, so that the scroll bar stays usable.
        let response = ui.interact(area, ui.unique_id().with("lyrics"), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(accesskit::Role::Document, true, tr("Lyrics")));
        self.clicked = response.clicked();
        let mut scroll = 0.0;
        if response.has_focus() {
            let filter = EventFilter {
                vertical_arrows: true,
                ..Default::default()
            };
            ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, filter));
            scroll = scroll_keys(ui, area.height());
        }

        if self.loading() {
            let place = Rect::from_center_size(area.center(), Vec2::splat(48.0));
            ui.scope_builder(UiBuilder::new().max_rect(place), |ui| {
                widgets::spinner(ui, 48.0);
            });
        } else if self.found() {
            let salt = ("lyrics text", &self.asked);
            let text = ScrollArea::vertical().id_salt(salt).auto_shrink(false);
            text.show(ui, |ui| {
                if scroll != 0.0 {
                    ui.scroll_with_delta(vec2(0.0, scroll));
                }
                self.text(ui, area.size(), cx);
            });
        } else {
            nothing(ui, area, cx.library.settings().online_lyrics);
        }
        widgets::focus_ring(ui, &response, area);
    }

    fn text(&mut self, ui: &mut Ui, size: Vec2, cx: &PageContext) {
        let Some(lyrics) = self.lyrics() else {
            return;
        };
        ui.set_width(size.x);
        if !lyrics.synced {
            let mut job = LayoutJob::simple(
                lyrics.plain.clone(),
                theme::light(theme::BODY_SIZE),
                PRIMARY,
                size.x,
            );
            job.halign = Align::Center;
            let text = ui.painter().layout_job(job);
            ui.vertical_centered(|ui| {
                ui.add_space(((size.y - text.size().y) / 2.0).max(0.0));
                ui.add(Label::new(text));
            });
            return;
        }
        let position = cx.player.position_ms();
        let active = lyrics.line_at(position);
        let mut centred = self.centred;
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            // The first and the last line can reach the middle too.
            ui.add_space(size.y / 2.0);
            for (i, line) in lyrics.lines.iter().enumerate() {
                let color = if active == Some(i) {
                    HIGHLIGHT
                } else {
                    SECONDARY
                };
                let text = if line.text.is_empty() {
                    " "
                } else {
                    &line.text
                };
                let label = ui.add(Label::new(RichText::new(text).color(color)).wrap());
                // Only a new line moves the text, so the user can look around in between.
                if active == Some(i) && centred != Some((i, size)) {
                    label.scroll_to_me(Some(Align::Center));
                    centred = Some((i, size));
                }
            }
            ui.add_space(size.y / 2.0);
        });
        if cx.player.playing() {
            let next = lyrics.lines.get(active.map_or(0, |line| line + 1));
            if let Some(line) = next {
                let wait = line.time_ms.saturating_sub(position);
                ui.ctx().request_repaint_after(Duration::from_millis(wait));
            }
        }
        self.centred = centred;
    }
}

/// How far the pressed keys move the text.
fn scroll_keys(ui: &Ui, page: f32) -> f32 {
    ui.input_mut(|input| {
        let mut delta = 0.0;
        for (key, step) in [
            (Key::ArrowUp, 40.0),
            (Key::ArrowDown, -40.0),
            (Key::PageUp, page * 0.9),
            (Key::PageDown, page * -0.9),
        ] {
            delta += step * input.count_and_consume_key(Modifiers::NONE, key) as f32;
        }
        delta
    })
}

fn nothing(ui: &mut Ui, area: Rect, online: bool) {
    let hint = if online {
        "Nothing embedded, no .lrc or .txt next to the file, and nothing online"
    } else {
        "Looked in the file tags and next to the file. Online lookup is off in Settings."
    };
    ui.scope_builder(UiBuilder::new().max_rect(area), |ui| {
        widgets::empty_state(ui, tr("No lyrics found"), tr(hint));
    });
}
