//! Dark obsidian-slate design tokens and reusable styled `egui` UI primitives.

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, Stroke,
    TextStyle, Visuals,
};
use std::path::PathBuf;
use std::sync::Arc;

pub const BG_BASE: Color32 = Color32::from_rgb(13, 16, 23);
pub const BG_SURFACE: Color32 = Color32::from_rgb(20, 25, 36);
pub const BG_CARD: Color32 = Color32::from_rgb(27, 33, 48);
pub const BG_HOVER: Color32 = Color32::from_rgb(36, 44, 64);
pub const ACCENT_PRIMARY: Color32 = Color32::from_rgb(99, 102, 241);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(129, 140, 248);
pub const SUCCESS: Color32 = Color32::from_rgb(34, 197, 94);
pub const WARNING: Color32 = Color32::from_rgb(245, 158, 11);
pub const DANGER: Color32 = Color32::from_rgb(239, 68, 68);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(148, 163, 184);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(100, 116, 139);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(45, 55, 76);

/// Loads OS system TrueType/TTC fonts with Cyrillic glyph support (`Segoe UI`/`Consolas` on Windows, San Francisco/`Arial`/`Menlo` on macOS).
pub fn install_cyrillic_fonts(ctx: &egui::Context) -> bool {
    let mut fonts = FontDefinitions::default();
    let mut loaded_proportional = false;

    #[cfg(windows)]
    let (ui_candidates, mono_candidates): (Vec<PathBuf>, Vec<PathBuf>) = {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let dir = windir.join("Fonts");
        (
            vec![dir.join("segoeui.ttf"), dir.join("arial.ttf"), dir.join("tahoma.ttf")],
            vec![dir.join("consola.ttf"), dir.join("cour.ttf")],
        )
    };

    #[cfg(target_os = "macos")]
    let (ui_candidates, mono_candidates): (Vec<PathBuf>, Vec<PathBuf>) = (
        vec![
            PathBuf::from("/System/Library/Fonts/Supplemental/Arial.ttf"),
            PathBuf::from("/System/Library/Fonts/SFNS.ttf"),
            PathBuf::from("/System/Library/Fonts/HelveticaNeue.ttc"),
            PathBuf::from("/Library/Fonts/Arial.ttf"),
        ],
        vec![
            PathBuf::from("/System/Library/Fonts/Supplemental/Courier New.ttf"),
            PathBuf::from("/System/Library/Fonts/Menlo.ttc"),
        ],
    );

    #[cfg(not(any(windows, target_os = "macos")))]
    let (ui_candidates, mono_candidates): (Vec<PathBuf>, Vec<PathBuf>) = (Vec::new(), Vec::new());

    for path in ui_candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            fonts
                .font_data
                .insert("os_ui".to_string(), Arc::new(FontData::from_owned(bytes)));
            if let Some(list) = fonts.families.get_mut(&FontFamily::Proportional) {
                list.insert(0, "os_ui".to_string());
            }
            loaded_proportional = true;
            break;
        }
    }

    for path in mono_candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            fonts
                .font_data
                .insert("os_mono".to_string(), Arc::new(FontData::from_owned(bytes)));
            if let Some(list) = fonts.families.get_mut(&FontFamily::Monospace) {
                list.insert(0, "os_mono".to_string());
            }
            break;
        }
    }

    ctx.set_fonts(fonts);
    loaded_proportional
}

/// Applies OxidePlay's obsidian-slate dark theme, spacing, and typography hierarchy to `ctx`.
pub fn apply_oxideplay_theme(ctx: &egui::Context) {
    install_cyrillic_fonts(ctx);
    let mut style = (*ctx.style()).clone();

    style.text_styles.insert(TextStyle::Heading, FontId::proportional(21.0));
    style.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
    style.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
    style.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.0));
    style.text_styles.insert(TextStyle::Small, FontId::proportional(11.5));

    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(14.0, 8.0);
    style.spacing.window_margin = Margin::same(16);

    let mut v = Visuals::dark();
    v.window_fill = BG_SURFACE;
    v.panel_fill = BG_BASE;
    v.faint_bg_color = BG_CARD;
    v.extreme_bg_color = Color32::from_rgb(9, 12, 18);
    v.window_corner_radius = CornerRadius::same(12);
    v.window_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);

    v.selection.bg_fill = ACCENT_PRIMARY;
    v.selection.stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);

    v.widgets.noninteractive.bg_fill = BG_CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_SECONDARY);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    v.widgets.inactive.bg_fill = BG_CARD;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.corner_radius = CornerRadius::same(8);

    v.widgets.hovered.bg_fill = BG_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_HOVER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, TEXT_PRIMARY);
    v.widgets.hovered.corner_radius = CornerRadius::same(8);

    v.widgets.active.bg_fill = ACCENT_PRIMARY;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_HOVER);
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.active.corner_radius = CornerRadius::same(8);

    style.visuals = v;
    ctx.set_style(style);
}

/// Elevated glass card frame for Launcher sections.
pub fn card_frame() -> Frame {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(16))
}

/// Translucent dark-glass frame for in-stream HUD overlays.
pub fn hud_frame() -> Frame {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(13, 16, 23, 218))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(99, 102, 241, 110)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
}

/// Renders a colored dot + subtle pill badge.
pub fn status_badge(ui: &mut egui::Ui, label: &str, color: Color32) {
    let frame = Frame::new()
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 28))
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 120),
        ))
        .corner_radius(CornerRadius::same(20))
        .inner_margin(Margin::symmetric(10, 4));
    frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 4.0, color);
            ui.label(egui::RichText::new(label).color(color).strong().size(12.5));
        });
    });
}

/// Primary indigo CTA button.
pub fn primary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(egui::RichText::new(label).color(Color32::WHITE).strong())
        .fill(ACCENT_PRIMARY)
        .stroke(Stroke::new(1.0_f32, ACCENT_HOVER))
        .corner_radius(CornerRadius::same(8));
    ui.add(btn)
}

/// Subtle secondary outline button.
pub fn secondary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(egui::RichText::new(label).color(TEXT_PRIMARY))
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8));
    ui.add(btn)
}

/// Crimson danger button for disconnect / reject / stop actions.
pub fn danger_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(egui::RichText::new(label).color(Color32::WHITE).strong())
        .fill(Color32::from_rgb(185, 28, 28))
        .stroke(Stroke::new(1.0_f32, DANGER))
        .corner_radius(CornerRadius::same(8));
    ui.add(btn)
}

/// Clickable card-style quality preset pill.
pub fn preset_pill(ui: &mut egui::Ui, title: &str, subtitle: &str, selected: bool) -> bool {
    let fill = if selected {
        Color32::from_rgba_unmultiplied(99, 102, 241, 45)
    } else {
        BG_SURFACE
    };
    let stroke = if selected {
        Stroke::new(1.5_f32, ACCENT_PRIMARY)
    } else {
        Stroke::new(1.0_f32, BORDER_SUBTLE)
    };
    let title_color = if selected { TEXT_PRIMARY } else { TEXT_SECONDARY };
    let resp = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(title).color(title_color).strong().size(13.5));
                ui.label(egui::RichText::new(subtitle).color(TEXT_MUTED).size(11.5));
            });
        });
    resp.response.interact(egui::Sense::click()).clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cyrillic_fonts_install_and_render_russian_text() {
        let ctx = egui::Context::default();
        let loaded = install_cyrillic_fonts(&ctx);
        if cfg!(windows) {
            assert!(loaded, "expected Windows Cyrillic UI font to load");
        }
        apply_oxideplay_theme(&ctx);
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.label("Привет, OxidePlay! Настройки хоста и подключения.");
            });
        });
        assert!(!out.shapes.is_empty());
    }
}
