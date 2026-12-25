//! The egui application.

pub mod background;
pub mod context;
pub mod icons;
pub mod pages;
pub mod shell;
pub mod theme;
pub mod widgets;

use crate::settings;
use eframe::egui::{
    self, Color32, ColorImage, Id, Painter, Pos2, Rect, TextureHandle, TextureOptions, Ui, Vec2,
    ViewportBuilder, ViewportCommand, WindowLevel, pos2, vec2,
};
use shell::{Action, Content, NowPlaying, Page, Shell};

const ICON: &[u8] = include_bytes!("../../assets/icon.png");
/// Storage key: present while the mini player is open, with the size of the main window to go back to.
const MINI_KEY: &str = "mini";

/// Opens the window and runs until it is closed.
pub fn run() -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(ICON).expect("the bundled icon is a PNG");
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("Shellbeat")
            .with_app_id("io.github.jussirantala.shellbeat-desktop")
            .with_icon(icon)
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size(shell::MIN_SIZE),
        // Metal and Direct 3D 12, with a software fallback on Windows; OpenGL is deprecated on macOS and often
        // missing on Windows over Remote Desktop or in a virtual machine.
        renderer: eframe::Renderer::Wgpu,
        // eframe remembers the window's size and position in this file.
        persistence_path: settings::data_dir().ok().map(|dir| dir.join("window.ron")),
        ..Default::default()
    };
    eframe::run_native(
        "Shellbeat",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

/// The application icon, for the idle mini player.
fn paint_logo(painter: &Painter, rect: Rect) {
    let id = Id::unique("logo");
    let ctx = painter.ctx();
    let texture = ctx
        .data(|data| data.get_temp::<TextureHandle>(id))
        .unwrap_or_else(|| {
            let icon = image::load_from_memory(ICON).expect("the bundled icon is a PNG");
            let icon = icon.thumbnail(256, 256).into_rgba8();
            let image = ColorImage::from_rgba_unmultiplied([256, 256], &icon);
            let texture = ctx.load_texture("logo", image, TextureOptions::LINEAR);
            ctx.data_mut(|data| data.insert_temp(id, texture.clone()));
            texture
        });
    let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
    painter.image(texture.id(), rect, uv, Color32::WHITE);
}

struct App {
    shell: Shell,
    now: NowPlaying,
    /// The size of the main window while the mini player is shown.
    mini: Option<Vec2>,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        theme::apply(&cc.egui_ctx);
        let mini = cc
            .storage
            .and_then(|storage| eframe::get_value::<Option<[f32; 2]>>(storage, MINI_KEY))
            .flatten()
            .map(Vec2::from);
        if mini.is_some() {
            enter_mini(&cc.egui_ctx);
        }
        Self {
            shell: Shell::default(),
            now: NowPlaying::default(),
            mini,
        }
    }

    fn set_mini(&mut self, ctx: &egui::Context, on: bool) {
        if on {
            self.mini = Some(ctx.content_rect().size());
            enter_mini(ctx);
        } else if let Some(size) = self.mini.take() {
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::Normal));
            ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(Vec2::INFINITY));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(size.max(shell::MIN_SIZE)));
            ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(shell::MIN_SIZE));
        }
    }
}

fn enter_mini(ctx: &egui::Context) {
    ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
    ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(vec2(200.0, 320.0)));
    ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(shell::MINI_SIZE * 1.6));
    ctx.send_viewport_cmd(ViewportCommand::InnerSize(shell::MINI_SIZE));
    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::AlwaysOnTop));
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let actions = if self.mini.is_some() {
            shell::show_mini(ui, &self.now)
        } else {
            self.shell.show(ui, &self.now, &mut Placeholder)
        };
        for action in actions {
            if let Action::MiniPlayer(on) = action {
                self.set_mini(ui.ctx(), on);
            }
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let size = self.mini.map(|size| [size.x, size.y]);
        eframe::set_value(storage, MINI_KEY, &size);
    }

    fn persist_egui_memory(&self) -> bool {
        false
    }
}

/// Stands in for the pages until they exist.
struct Placeholder;

impl Content for Placeholder {
    fn page(&mut self, ui: &mut Ui, page: Page) {
        use crate::i18n::tr;
        widgets::page_header(ui, page.title(), "");
        let (text, hint) = match page {
            Page::Playlists => ("No playlists yet", ""),
            Page::Queue => (
                "The queue is empty",
                "Use Play next or Add to queue from a track, album or artist",
            ),
            Page::Settings => ("", ""),
            _ => ("No music sources yet", ""),
        };
        widgets::empty_state(ui, tr(text), tr(hint));
    }

    fn lyrics(&mut self, _ui: &mut Ui) {}

    fn track_menu(&mut self, _ui: &mut Ui) {}
}
