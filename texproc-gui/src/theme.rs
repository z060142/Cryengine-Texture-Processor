//! Dark workbench theme (redesign R2, after docs/ux-demos/r2-demo3a-selection-batch.html).
//!
//! One place for the palette so panels use named colours instead of literals.

use eframe::egui::{self, Color32, CornerRadius, Stroke};

pub const BG: Color32 = Color32::from_rgb(0x15, 0x18, 0x1d);
pub const PANEL: Color32 = Color32::from_rgb(0x1e, 0x22, 0x2a);
pub const PANEL2: Color32 = Color32::from_rgb(0x25, 0x2a, 0x33);
pub const PANEL3: Color32 = Color32::from_rgb(0x2c, 0x32, 0x3d);
pub const BORDER: Color32 = Color32::from_rgb(0x33, 0x3a, 0x45);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x43, 0x4b, 0x58);
pub const INK: Color32 = Color32::from_rgb(0xe5, 0xe8, 0xee);
pub const INK_SOFT: Color32 = Color32::from_rgb(0xc6, 0xcd, 0xd8);
pub const MUTED: Color32 = Color32::from_rgb(0x9a, 0xa3, 0xb2);
pub const MUTED2: Color32 = Color32::from_rgb(0x6a, 0x72, 0x7f);
pub const ACCENT: Color32 = Color32::from_rgb(0x4f, 0x8c, 0xff);
pub const ACCENT_WEAK: Color32 = Color32::from_rgb(0x1c, 0x2c, 0x46);
pub const ACCENT_LINE: Color32 = Color32::from_rgb(0x2f, 0x5a, 0xa8);
pub const ACCENT_INK: Color32 = Color32::from_rgb(0xa9, 0xc6, 0xff);
pub const OK: Color32 = Color32::from_rgb(0x43, 0xc0, 0x7a);
pub const WARN: Color32 = Color32::from_rgb(0xe0, 0xa3, 0x3a);
pub const WARN_WEAK: Color32 = Color32::from_rgb(0x33, 0x2a, 0x12);
pub const WARN_LINE: Color32 = Color32::from_rgb(0x7a, 0x5c, 0x1e);
pub const HAZARD: Color32 = Color32::from_rgb(0xe5, 0x57, 0x4c);
/// Empty slot square in the groups table.
pub const SLOT_EMPTY: Color32 = PANEL3;

pub fn apply(context: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(INK_SOFT);
    visuals.panel_fill = PANEL;
    visuals.window_fill = PANEL;
    visuals.window_stroke = Stroke::new(1.0, BORDER_STRONG);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.extreme_bg_color = BG;
    visuals.faint_bg_color = PANEL2;
    visuals.code_bg_color = PANEL2;
    visuals.hyperlink_color = ACCENT_INK;
    visuals.warn_fg_color = WARN;
    visuals.error_fg_color = HAZARD;
    visuals.selection.bg_fill = ACCENT_WEAK;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_INK);

    let radius = CornerRadius::same(6);
    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_fill = PANEL;
    widgets.noninteractive.weak_bg_fill = PANEL;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    widgets.noninteractive.fg_stroke = Stroke::new(1.0, INK_SOFT);
    widgets.noninteractive.corner_radius = radius;
    for (state, fill, stroke) in [
        (&mut widgets.inactive, PANEL3, BORDER_STRONG),
        (&mut widgets.hovered, Color32::from_rgb(0x33, 0x3a, 0x46), Color32::from_rgb(0x52, 0x5b, 0x69)),
        (&mut widgets.active, Color32::from_rgb(0x2a, 0x30, 0x3a), ACCENT_LINE),
        (&mut widgets.open, PANEL3, ACCENT_LINE),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, stroke);
        state.corner_radius = radius;
        state.expansion = 0.0;
    }
    widgets.inactive.fg_stroke = Stroke::new(1.0, INK_SOFT);
    widgets.hovered.fg_stroke = Stroke::new(1.0, INK);
    widgets.active.fg_stroke = Stroke::new(1.0, INK);
    widgets.open.fg_stroke = Stroke::new(1.0, INK);

    // Force dark regardless of the OS light/dark setting.
    context.set_theme(egui::ThemePreference::Dark);
    context.set_visuals_of(egui::Theme::Dark, visuals);
    context.style_mut_of(egui::Theme::Dark, |style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(9.0, 4.0);
        style.spacing.interact_size.y = 24.0;
    });
}

/// Small uppercase section label (inspector / navigator headings).
pub fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text.to_uppercase()).size(11.0).strong().color(MUTED));
}

/// A primary (accent-filled) button.
pub fn primary_button(text: &str, height: f32) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text.to_owned()).strong().size(14.0).color(Color32::WHITE))
        .fill(ACCENT)
        .stroke(Stroke::new(1.0, ACCENT))
        .min_size(egui::vec2(0.0, height))
}
