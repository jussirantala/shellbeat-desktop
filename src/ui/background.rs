//! The navy backdrop with soft glows, and the teal one of the mini player.

use super::theme;
use eframe::egui::{
    Color32, ColorImage, Context, Id, Mesh, Painter, Pos2, Rect, TextureHandle, TextureOptions,
    Vec2, lerp, pos2, vec2,
};

const STRIP_HEIGHT: f32 = 4.0;
const SIZE: [usize; 2] = [96, 64];

/// Vertical base colours: position, then red, green and blue.
const BASE: [(f32, [f32; 3]); 7] = [
    (0.0, [2.0, 11.0, 36.0]),
    (0.17, [5.0, 20.0, 45.0]),
    (0.33, [7.0, 26.0, 50.0]),
    (0.55, [6.0, 18.0, 34.0]),
    (0.7, [4.0, 9.0, 13.0]),
    (0.85, [4.0, 22.0, 34.0]),
    (1.0, [3.0, 14.0, 24.0]),
];

/// Centre, radii, colour and strength.
type Glow = ([f32; 2], [f32; 2], [f32; 3], f32);

const GLOWS: [Glow; 6] = [
    ([0.90, 0.42], [0.22, 0.10], [34.0, 44.0, 48.0], 0.75), // warm grey, right
    ([0.22, 0.49], [0.32, 0.13], [58.0, 74.0, 90.0], 0.95), // slate, centre left
    ([0.38, 0.57], [0.17, 0.07], [32.0, 35.0, 66.0], 0.75), // violet
    ([0.95, 0.60], [0.24, 0.10], [2.0, 33.0, 64.0], 0.85),  // blue, right
    ([0.52, 0.69], [0.26, 0.09], [3.0, 6.0, 8.0], 0.85),    // shadow, centre
    ([0.52, 0.83], [0.30, 0.08], [4.0, 46.0, 60.0], 0.80),  // teal, low centre
];

/// `stretch` keeps the glows round in windows wider than the phone's screen.
fn color_at(x: f32, y: f32, stretch: Vec2) -> Color32 {
    let next = BASE.iter().position(|(at, _)| *at >= y).unwrap_or(0).max(1);
    let ((from, above), (to, below)) = (BASE[next - 1], BASE[next]);
    let t = (y - from) / (to - from);
    let mut color: [f32; 3] = std::array::from_fn(|i| lerp(above[i]..=below[i], t));
    for (center, radius, glow, strength) in GLOWS {
        let dx = (x - center[0]) / (radius[0] * stretch.x);
        let dy = (y - center[1]) / (radius[1] * stretch.y);
        let weight = strength * (-(dx * dx + dy * dy)).exp();
        for (channel, glow) in color.iter_mut().zip(glow) {
            *channel = lerp(*channel..=glow, weight);
        }
    }
    let [r, g, b] = color.map(|c| c.round() as u8);
    Color32::from_rgb(r, g, b)
}

fn texture(ctx: &Context, size: Vec2) -> TextureHandle {
    let id = Id::unique("backdrop");
    // Tenths, so that resizing the window does not redraw it every frame.
    let aspect = (size.x / size.y.max(1.0) * 10.0).round() as u32;
    let cached = ctx.data(|data| data.get_temp::<(u32, TextureHandle)>(id));
    if let Some((_, texture)) = cached.filter(|(cached, _)| *cached == aspect) {
        return texture;
    }
    let ratio = aspect as f32 / 10.0;
    let stretch = vec2((1.0 / ratio.max(0.1)).min(1.0), ratio.clamp(1.0, 1.5));
    let [width, height] = SIZE;
    let pixels = (0..width * height)
        .map(|i| {
            let x = (i % width) as f32 / (width - 1) as f32;
            let y = (i / width) as f32 / (height - 1) as f32;
            color_at(x, y, stretch)
        })
        .collect();
    let image = ColorImage::new(SIZE, pixels);
    let texture = ctx.load_texture("backdrop", image, TextureOptions::LINEAR);
    ctx.data_mut(|data| data.insert_temp(id, (aspect, texture.clone())));
    texture
}

/// One small texture stretched over `rect`.
pub fn paint(painter: &Painter, rect: Rect) {
    let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
    let texture = texture(painter.ctx(), rect.size());
    painter.image(texture.id(), rect, uv, Color32::WHITE);
}

/// The cyan strip along the top edge.
pub fn paint_strip(painter: &Painter, rect: Rect) {
    let strip = Rect::from_min_size(rect.min, vec2(rect.width(), STRIP_HEIGHT));
    painter.rect_filled(strip, 0.0, theme::STRIP);
}

pub fn paint_mini(painter: &Painter, rect: Rect) {
    const COLORS: [[u32; 3]; 3] = [
        [0x085065, 0x07597a, 0x14687e],
        [0x044f60, 0x055a7b, 0x025f86],
        [0x044b58, 0x035a78, 0x04607f],
    ];
    let mut mesh = Mesh::default();
    for (row, colors) in COLORS.iter().enumerate() {
        for (column, color) in colors.iter().enumerate() {
            let position = rect.min + rect.size() * vec2(column as f32 / 2.0, row as f32 / 2.0);
            let [_, r, g, b] = color.to_be_bytes();
            mesh.colored_vertex(position, Color32::from_rgb(r, g, b));
        }
    }
    for corner in [0, 1, 3, 4] {
        mesh.add_triangle(corner, corner + 1, corner + 3);
        mesh.add_triangle(corner + 1, corner + 3, corner + 4);
    }
    painter.add(mesh);
}
