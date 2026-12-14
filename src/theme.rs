//! The app's look: colours taken from the logo, rounder widgets, and a few
//! small building blocks (cards, pills, the primary button).

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Theme, Ui, Vec2};

pub const GREEN: Color32 = Color32::from_rgb(74, 200, 120);
pub const RED: Color32 = Color32::from_rgb(232, 92, 80);
pub const AMBER: Color32 = Color32::from_rgb(230, 170, 50);
/// Teal from the logo.
pub const ACCENT: Color32 = Color32::from_rgb(20, 184, 166);
const ACCENT_DEEP: Color32 = Color32::from_rgb(13, 128, 118);

pub const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

pub fn icon() -> Option<egui::IconData> {
    eframe::icon_data::from_png_bytes(ICON_PNG).ok()
}

pub fn logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let d = icon()?;
    let img = egui::ColorImage::from_rgba_unmultiplied([d.width as usize, d.height as usize], &d.rgba);
    Some(ctx.load_texture("logo", img, egui::TextureOptions::LINEAR))
}

pub fn apply(ctx: &egui::Context) {
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(10.0, 5.0);
        s.spacing.interact_size.y = 26.0;
        s.spacing.menu_margin = Margin::same(8);
        let v = &mut s.visuals;
        let w = &mut v.widgets;
        for wv in [&mut w.noninteractive, &mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            wv.corner_radius = CornerRadius::same(7);
        }
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(9);
        v.hyperlink_color = ACCENT;
    });
    ctx.style_mut_of(Theme::Dark, |s| {
        let v = &mut s.visuals;
        v.panel_fill = Color32::from_rgb(24, 26, 31);
        v.window_fill = Color32::from_rgb(32, 35, 42);
        v.extreme_bg_color = Color32::from_rgb(15, 17, 21);
        v.faint_bg_color = Color32::from_rgb(30, 33, 39);
        v.window_stroke = Stroke::new(1.0, Color32::from_rgb(52, 57, 66));
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(44, 48, 56));
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(44, 48, 57);
        v.widgets.inactive.bg_fill = Color32::from_rgb(44, 48, 57);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(64, 70, 82));
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(56, 62, 73);
        v.widgets.hovered.bg_fill = Color32::from_rgb(56, 62, 73);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT.gamma_multiply(0.6));
        v.widgets.active.weak_bg_fill = Color32::from_rgb(64, 71, 83);
        v.widgets.active.bg_fill = Color32::from_rgb(64, 71, 83);
        v.selection.bg_fill = ACCENT_DEEP;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    });
    ctx.style_mut_of(Theme::Light, |s| {
        let v = &mut s.visuals;
        v.panel_fill = Color32::from_rgb(250, 250, 252);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
        v.selection.bg_fill = Color32::from_rgb(153, 233, 222);
        v.selection.stroke = Stroke::new(1.0, Color32::from_rgb(10, 80, 74));
    });
}

pub fn sidebar_fill(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(19, 21, 25) } else { Color32::from_rgb(238, 240, 243) }
}

pub fn card_fill(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(32, 35, 42) } else { Color32::WHITE }
}

pub fn card_stroke(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(46, 51, 60) } else { Color32::from_rgb(222, 225, 230) }
}

/// A rounded panel for a group of related things.
pub fn card(ui: &Ui) -> egui::Frame {
    egui::Frame::new()
        .fill(card_fill(ui))
        .stroke(Stroke::new(1.0, card_stroke(ui)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
}

/// The one action a screen is about.
pub fn primary(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE).strong()).fill(ACCENT_DEEP)
}

/// A small coloured label on a tinted background.
pub fn pill(ui: &mut Ui, color: Color32, text: &str) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.16))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(9, 2))
        .show(ui, |ui| ui.label(RichText::new(text).color(color)))
        .response
}

/// A filled status dot.
pub fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

/// A banner: coloured outline, message, buttons.
pub fn banner(color: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.08))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.7)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 10))
}
