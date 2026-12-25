//! Colours, fonts and sizes of the phone app, scaled for a desktop screen.

use eframe::egui::{
    Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow,
    Stroke, TextStyle, Theme, Visuals, style, vec2,
};
use std::sync::Arc;

pub const PRIMARY: Color32 = Color32::WHITE;
pub const SECONDARY: Color32 = Color32::from_rgba_premultiplied(178, 178, 178, 178);
/// Outlines and icons that are present but not active.
pub const DIM: Color32 = Color32::from_rgba_premultiplied(150, 150, 150, 150);
pub const HIGHLIGHT: Color32 = Color32::from_rgb(0x8a, 0xff, 0xff);
pub const SECONDARY_HIGHLIGHT: Color32 = Color32::from_rgba_premultiplied(108, 200, 200, 200);
pub const STRIP: Color32 = Color32::from_rgb(0x00, 0xcc, 0xe5);
pub const ERROR: Color32 = Color32::from_rgb(0xff, 0x8a, 0x80);

/// Translucent teal of the source and format cards.
pub const CARD: Color32 = Color32::from_rgba_premultiplied(1, 39, 45, 74);
/// Placeholder behind the note of a missing cover.
pub const ART: Color32 = Color32::from_rgba_premultiplied(1, 32, 37, 61);
pub const SELECTED: Color32 = Color32::from_rgba_premultiplied(1, 53, 62, 102);
pub const HOVER: Color32 = Color32::from_rgba_premultiplied(14, 14, 14, 14);
pub const PRESSED: Color32 = Color32::from_rgba_premultiplied(1, 40, 47, 77);
/// Context menus and notices cover other content, so they are opaque.
pub const MENU: Color32 = Color32::from_rgb(0x0c, 0x5a, 0x70);
pub const DIALOG: Color32 = Color32::from_rgb(0x07, 0x22, 0x3a);
pub const PLAYER_BAR: Color32 = Color32::from_rgba_premultiplied(0x00, 0x29, 0x2f, 242);
pub const BUTTON: Color32 = Color32::from_rgba_premultiplied(52, 52, 52, 52);
pub const BUTTON_HOVER: Color32 = Color32::from_rgba_premultiplied(74, 74, 74, 74);

pub const TITLE_SIZE: f32 = 22.0;
pub const LARGE_SIZE: f32 = 21.0;
pub const BODY_SIZE: f32 = 17.0;
pub const SMALL_SIZE: f32 = 13.5;

pub const MARGIN: f32 = 18.0;
pub const GAP: f32 = 8.0;
pub const RADIUS: CornerRadius = CornerRadius::same(4);
/// Artist, album and playlist rows.
pub const MEDIA_ROW: f32 = 58.0;
pub const TRACK_ROW: f32 = 50.0;
/// Line thickness of tab underlines and progress lines.
pub const LINE: f32 = 2.0;

/// The light face, used for nearly all text.
pub fn light(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("regular".into()))
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

/// Installs the fonts and the style. Characters that Source Sans 3 lacks, such as CJK, come from the
/// system fonts through eframe's `system_fonts` feature.
pub fn apply(ctx: &Context) {
    ctx.set_fonts(fonts());
    ctx.set_theme(Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.visuals = visuals();
        style.text_styles = [
            (TextStyle::Heading, light(TITLE_SIZE)),
            (TextStyle::Body, light(BODY_SIZE)),
            (TextStyle::Button, light(BODY_SIZE)),
            (TextStyle::Small, light(SMALL_SIZE)),
            (TextStyle::Monospace, FontId::monospace(SMALL_SIZE)),
        ]
        .into();
        style.interaction.selectable_labels = false;
        let spacing = &mut style.spacing;
        spacing.item_spacing = vec2(GAP, 6.0);
        spacing.button_padding = vec2(16.0, 6.0);
        spacing.interact_size = vec2(36.0, 34.0);
        spacing.menu_margin = Margin::ZERO;
        spacing.window_margin = Margin::same(MARGIN as i8);
        spacing.scroll = style::ScrollStyle::floating();
        spacing.scroll.foreground_color = true;
        spacing.scroll.active_handle_opacity = 0.3;
    });
}

fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let fallback = fonts.families[&FontFamily::Proportional].clone();
    for (family, name, data) in [
        (
            FontFamily::Proportional,
            "Source Sans 3 Light",
            &include_bytes!("../../assets/fonts/SourceSans3-Light.ttf")[..],
        ),
        (
            FontFamily::Name("regular".into()),
            "Source Sans 3",
            &include_bytes!("../../assets/fonts/SourceSans3-Regular.ttf")[..],
        ),
        (
            FontFamily::Name("semibold".into()),
            "Source Sans 3 Semibold",
            &include_bytes!("../../assets/fonts/SourceSans3-Semibold.ttf")[..],
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_static(data)));
        let mut chain = vec![name.to_owned()];
        chain.extend(fallback.iter().cloned());
        fonts.families.insert(family, chain);
    }
    fonts
}

fn visuals() -> Visuals {
    let mut visuals = Visuals::dark();
    let focus = Stroke::new(1.5, HIGHLIGHT);
    let text = Stroke::new(1.0, PRIMARY);
    let widgets = &mut visuals.widgets;
    widgets.noninteractive.fg_stroke = text;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD);
    for (state, fill, stroke, text) in [
        (&mut widgets.inactive, BUTTON, Stroke::NONE, text),
        (&mut widgets.hovered, BUTTON_HOVER, Stroke::NONE, text),
        (
            &mut widgets.active,
            BUTTON_HOVER,
            focus,
            Stroke::new(1.0, HIGHLIGHT),
        ),
        (&mut widgets.open, BUTTON_HOVER, Stroke::NONE, text),
    ] {
        state.weak_bg_fill = fill;
        state.bg_fill = fill;
        state.bg_stroke = stroke;
        state.fg_stroke = text;
        state.corner_radius = RADIUS;
        state.expansion = 0.0;
    }
    visuals.weak_text_color = Some(SECONDARY);
    visuals.hyperlink_color = HIGHLIGHT;
    visuals.selection.bg_fill = Color32::from_rgb(0x04, 0x6f, 0x86);
    visuals.selection.stroke = Stroke::new(1.0, HIGHLIGHT);
    visuals.text_cursor.stroke = Stroke::new(1.5, HIGHLIGHT);
    visuals.error_fg_color = ERROR;
    visuals.panel_fill = Color32::TRANSPARENT;
    visuals.window_fill = DIALOG;
    visuals.window_stroke = Stroke::NONE;
    visuals.window_corner_radius = RADIUS;
    visuals.menu_corner_radius = RADIUS;
    visuals.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    visuals.disabled_alpha = 0.4;
    visuals
}
