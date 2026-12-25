//! What every page can reach, and the requests it hands back to the application.

use std::collections::HashMap;
use std::sync::Arc;

use eframe::egui::load::SizedTexture;
use eframe::egui::{ColorImage, Context, TextureHandle, TextureOptions, vec2};

use super::shell::Page;
use super::widgets::Toasts;
use crate::audio::AudioPlayer;
use crate::covers::CoverRequest;
use crate::library::Library;
use crate::model::TrackRef;
use crate::playback::Player;

/// Something a page asks for that another page or a dialog carries out.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    OpenPage(Page),
    /// Row id or name of the artist.
    OpenArtist(String),
    OpenAlbum(String),
    OpenPlaylist(i64),
    Back,
    AddToPlaylist(Vec<TrackRef>),
    Download {
        source: String,
        path: String,
    },
    ShowDownload,
    FindTabs {
        query: String,
    },
}

pub struct PageContext<'a> {
    pub library: &'a mut Library,
    pub player: &'a mut Player<AudioPlayer>,
    pub covers: &'a mut CoverTextures,
    pub toasts: &'a mut Toasts,
    pub requests: &'a mut Vec<Request>,
}

/// Uploaded album covers. A missing cover is remembered too, so it is asked for once.
#[derive(Default)]
pub struct CoverTextures {
    textures: HashMap<String, Option<TextureHandle>>,
    used: HashMap<String, u64>,
    frame: u64,
}

/// About 250 MB at 512 px. Covers in view are kept beyond this, or they would be loaded again and again.
const MAX_COVERS: usize = 240;

impl CoverTextures {
    /// The texture, or None while it loads and when there is no cover.
    pub fn get(&mut self, library: &Library, request: &Arc<CoverRequest>) -> Option<SizedTexture> {
        self.used.insert(request.album_key.clone(), self.frame);
        match self.textures.get(&request.album_key) {
            Some(texture) => texture
                .as_ref()
                .map(|t| SizedTexture::new(t.id(), t.resolution_vec2().max(vec2(1.0, 1.0)))),
            None => {
                library.request_cover(request);
                None
            }
        }
    }

    /// Takes the loaded covers from the library; call once per frame before the pages are drawn.
    pub fn update(&mut self, ctx: &Context, library: &mut Library) {
        self.frame += 1;
        for (request, image) in library.take_covers() {
            let texture = image.map(|image| {
                let size = [image.width() as usize, image.height() as usize];
                let pixels = ColorImage::from_rgb(size, image.as_raw());
                ctx.load_texture(&request.album_key, pixels, TextureOptions::LINEAR)
            });
            self.textures.insert(request.album_key.clone(), texture);
        }
        let loaded = self.textures.values().flatten().count();
        if loaded > MAX_COVERS {
            let mut ages: Vec<_> = self
                .textures
                .iter()
                .filter(|(_, texture)| texture.is_some())
                .map(|(key, _)| (self.used.get(key).copied().unwrap_or(0), key.clone()))
                .filter(|(used, _)| used + 1 < self.frame)
                .collect();
            ages.sort();
            for (_, key) in ages.into_iter().take(loaded - MAX_COVERS) {
                self.textures.remove(&key);
                self.used.remove(&key);
            }
        }
    }

    pub fn forget_missing(&mut self) {
        self.textures.retain(|_, texture| texture.is_some());
    }
}
