//! The egui application.

pub mod app;
pub mod background;
pub mod context;
pub mod icons;
pub mod pages;
pub mod shell;
pub mod theme;
pub mod widgets;

use crate::audio::AudioPlayer;
use crate::library::{Library, LibraryConfig};
use crate::playback::Player;
use crate::settings::{self, KeyringSecrets};
use app::App;
use eframe::egui::{
    self, Color32, ColorImage, Id, Painter, Pos2, Rect, TextureHandle, TextureOptions, Ui,
    ViewportBuilder, pos2,
};
use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
use std::error::Error;
use std::ffi::c_void;
use std::sync::Arc;

const ICON: &[u8] = include_bytes!("../../assets/icon.png");
/// Storage key: present while the mini player is open, with the size of the main window to go back to.
const MINI_KEY: &str = "mini";
const GRID_KEY: &str = "album grid";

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
        Box::new(|cc| Ok(Box::new(Window::new(cc)?))),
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

struct Window(App);

impl Window {
    fn new(cc: &eframe::CreationContext) -> Result<Self, Box<dyn Error + Send + Sync>> {
        theme::apply(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let library = Library::open(LibraryConfig {
            data_dir: settings::data_dir()?,
            cache_dir: settings::cache_dir()?,
            secrets: Arc::new(KeyringSecrets),
            wake: Arc::new(move || ctx.request_repaint()),
        })?;
        let mut app = App::new(library, Player::new(AudioPlayer::default()));
        app.connect_media_controls(&cc.egui_ctx, window_handle(cc));
        if let Some(storage) = cc.storage {
            app.pages().grid = eframe::get_value(storage, GRID_KEY).unwrap_or_default();
            let mini = eframe::get_value::<Option<[f32; 2]>>(storage, MINI_KEY).flatten();
            if let Some(size) = mini {
                app.open_mini(&cc.egui_ctx, size.into());
            }
        }
        Ok(Self(app))
    }
}

fn window_handle(cc: &eframe::CreationContext) -> Option<*mut c_void> {
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as *mut c_void),
        _ => None,
    }
}

impl eframe::App for Window {
    /// Also called while the window is hidden, so the music goes on.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.0.update(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.0.show(ui);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let size = self.0.mini().map(|size| [size.x, size.y]);
        eframe::set_value(storage, MINI_KEY, &size);
        eframe::set_value(storage, GRID_KEY, &self.0.pages().grid);
    }

    fn on_exit(&mut self) {
        self.0.shutdown();
    }

    fn persist_egui_memory(&self) -> bool {
        false
    }
}
