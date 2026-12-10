//! Shared quality presets and translucent in-stream HUD overlay (`F3` / `Ctrl+Alt+O`).

use crate::renderer::WindowTelemetry;
use crate::theme::{
    self, ACCENT_HOVER, DANGER, SUCCESS, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, WARNING,
};
use oxideplay_proto::InputPermissions;

/// Returns a concise localized Russian label for a client's active input permissions.
pub fn permissions_label_ru(perms: InputPermissions) -> &'static str {
    match (perms.allow_keyboard, perms.allow_mouse, perms.allow_gamepad) {
        (false, false, false) => "Только просмотр",
        (true, true, false) => "Клав+Мышь",
        (true, true, true) => "Клав+Мышь+Пад",
        (true, false, _) => "Только клав.",
        (false, true, _) => "Только мышь",
        (false, false, true) => "Только геймпад",
    }
}

/// Built-in Host encoding presets tailored for weak client PCs up to Gigabit LAN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityPreset {
    WeakPc,
    Balanced,
    Crisp1080p,
    UltraLan,
    Custom,
}

/// Preset parameter descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresetSpec {
    pub kind: QualityPreset,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: u32,
    pub video_bitrate_bps: u32,
    pub audio_bitrate_bps: u32,
}

pub const QUALITY_PRESETS: [PresetSpec; 4] = [
    PresetSpec {
        kind: QualityPreset::WeakPc,
        title: "Слабый ПК",
        subtitle: "720p60 • 4 Мбит/с",
        width: Some(1280),
        height: Some(720),
        fps: 60,
        video_bitrate_bps: 4_000_000,
        audio_bitrate_bps: 64_000,
    },
    PresetSpec {
        kind: QualityPreset::Balanced,
        title: "Сбалансированный",
        subtitle: "720p60 • 8 Мбит/с",
        width: Some(1280),
        height: Some(720),
        fps: 60,
        video_bitrate_bps: 8_000_000,
        audio_bitrate_bps: 96_000,
    },
    PresetSpec {
        kind: QualityPreset::Crisp1080p,
        title: "Чёткий 1080p",
        subtitle: "1080p60 • 15 Мбит/с",
        width: Some(1920),
        height: Some(1080),
        fps: 60,
        video_bitrate_bps: 15_000_000,
        audio_bitrate_bps: 128_000,
    },
    PresetSpec {
        kind: QualityPreset::UltraLan,
        title: "Ультра LAN",
        subtitle: "Родное 60 • 25 Мбит/с",
        width: None,
        height: None,
        fps: 60,
        video_bitrate_bps: 25_000_000,
        audio_bitrate_bps: 160_000,
    },
];

/// Action requested by clicking buttons inside the HUD overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudAction {
    None,
    ToggleMouseLock,
    ToggleFullscreen,
    ForceKeyframe,
    Disconnect,
}

/// Visibility and expansion state of the in-stream HUD overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudState {
    pub visible: bool,
    pub expanded: bool,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            visible: true,
            expanded: false,
        }
    }
}

/// Renders the compact HUD pill (and expandable telemetry/controls card when `hud.expanded`).
pub fn render_hud_overlay(
    ctx: &egui::Context,
    tel: &WindowTelemetry,
    mouse_locked: bool,
    fullscreen: bool,
    hide_hints: bool,
    hud: &mut HudState,
) -> HudAction {
    if !hud.visible {
        return HudAction::None;
    }

    let mut action = HudAction::None;
    let health_color = match tel.rtt_ms {
        _ if tel.pli_requests > 5 && tel.stats.fps < 30.0 => DANGER,
        Some(rtt) if rtt >= 80.0 => DANGER,
        Some(rtt) if rtt >= 30.0 => WARNING,
        _ => SUCCESS,
    };

    egui::Area::new(egui::Id::new("oxideplay-hud-overlay"))
        .anchor(egui::Align2::LEFT_TOP, egui::vec2(14.0, 14.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            theme::hud_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(dot_rect.center(), 4.5, health_color);

                    ui.label(
                        egui::RichText::new("OXIDEPLAY")
                            .color(TEXT_PRIMARY)
                            .strong()
                            .size(12.5),
                    );
                    ui.label(
                        egui::RichText::new(format!("{:.0} FPS", tel.stats.fps))
                            .color(SUCCESS)
                            .monospace()
                            .size(12.5),
                    );
                    if let Some(rtt) = tel.rtt_ms {
                        ui.label(
                            egui::RichText::new(format!("{:.0} мс", rtt))
                                .color(health_color)
                                .monospace()
                                .size(12.5),
                        );
                    }
                    ui.label(
                        egui::RichText::new(format!("{:.1} Мбит/с", tel.stats.bitrate_kbps / 1000.0))
                            .color(TEXT_SECONDARY)
                            .monospace()
                            .size(12.5),
                    );
                    if tel.audio_enabled {
                        ui.label(
                            egui::RichText::new(format!("Opus {:.0}к", tel.audio_bitrate_kbps))
                                .color(TEXT_MUTED)
                                .monospace()
                                .size(12.0),
                        );
                    }
                    ui.label(
                        egui::RichText::new(format!("[{}]", permissions_label_ru(tel.permissions)))
                            .color(ACCENT_HOVER)
                            .size(12.0),
                    );
                    if mouse_locked {
                        ui.label(
                            egui::RichText::new("3D ЗАХВАТ")
                                .color(WARNING)
                                .strong()
                                .size(12.0),
                        );
                    }
                    let toggle_lbl = match (hide_hints, hud.expanded) {
                        (true, true) => "[-]",
                        (true, false) => "[+]",
                        (false, true) => "F3 [-]",
                        (false, false) => "F3 [+]",
                    };
                    if !mouse_locked
                        && ui
                            .small_button(egui::RichText::new(toggle_lbl).color(TEXT_SECONDARY))
                            .clicked()
                    {
                        hud.expanded = !hud.expanded;
                    } else if mouse_locked {
                        ui.label(egui::RichText::new(toggle_lbl).color(TEXT_MUTED).size(11.5));
                    }
                });

                if hud.expanded {
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);

                    egui::Grid::new("oxideplay-hud-grid")
                        .num_columns(2)
                        .spacing([18.0, 4.0])
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("Режим").color(TEXT_MUTED).size(12.0));
                            ui.label(
                                egui::RichText::new(&tel.mode_label)
                                    .color(TEXT_PRIMARY)
                                    .size(12.5),
                            );
                            ui.end_row();

                            ui.label(egui::RichText::new("Видео").color(TEXT_MUTED).size(12.0));
                            ui.label(
                                egui::RichText::new(format!(
                                    "{}x{} | {}",
                                    tel.video_width, tel.video_height, tel.codec_label
                                ))
                                .color(TEXT_PRIMARY)
                                .monospace()
                                .size(12.0),
                            );
                            ui.end_row();

                            ui.label(egui::RichText::new("Декод").color(TEXT_MUTED).size(12.0));
                            ui.label(
                                egui::RichText::new(format!(
                                    "ср. {:.2} мс | p95 {:.2} мс | PLI {}",
                                    tel.stats.decode.avg, tel.stats.decode.p95, tel.pli_requests
                                ))
                                .color(TEXT_PRIMARY)
                                .monospace()
                                .size(12.0),
                            );
                            ui.end_row();

                            if tel.audio_enabled {
                                ui.label(egui::RichText::new("Аудио").color(TEXT_MUTED).size(12.0));
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{:.1} кбит/с | PLC {} | Потери буфера {}",
                                        tel.audio_bitrate_kbps, tel.audio_plc, tel.audio_underruns
                                    ))
                                    .color(TEXT_PRIMARY)
                                    .monospace()
                                    .size(12.0),
                                );
                                ui.end_row();
                            }

                            if let Some(target_bps) = tel.abr_target_bps {
                                ui.label(egui::RichText::new("ABR").color(TEXT_MUTED).size(12.0));
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{:.1} Мбит/с (вниз {}, вверх {})",
                                        target_bps as f64 / 1_000_000.0,
                                        tel.abr_decreases,
                                        tel.abr_increases
                                    ))
                                    .color(TEXT_PRIMARY)
                                    .monospace()
                                    .size(12.0),
                                );
                                ui.end_row();
                            }
                        });

                    if !mouse_locked {
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            let lock_btn = if hide_hints {
                                "3D захват"
                            } else {
                                "3D захват (Ctrl+Alt+G)"
                            };
                            if tel.permissions.allow_mouse
                                && theme::secondary_button(ui, lock_btn).clicked()
                            {
                                action = HudAction::ToggleMouseLock;
                            }
                            let fs_btn = match (fullscreen, hide_hints) {
                                (true, true) => "Окно",
                                (true, false) => "Окно (F11)",
                                (false, true) => "Полный экран",
                                (false, false) => "Полный экран (F11)",
                            };
                            if theme::secondary_button(ui, fs_btn).clicked() {
                                action = HudAction::ToggleFullscreen;
                            }
                            if tel.rtt_ms.is_some()
                                && theme::secondary_button(ui, "Ключевой кадр").clicked()
                            {
                                action = HudAction::ForceKeyframe;
                            }
                            if theme::danger_button(ui, "Отключиться").clicked() {
                                action = HudAction::Disconnect;
                            }
                        });
                    } else if !hide_hints {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("Нажмите Ctrl+Alt+G, чтобы освободить курсор для кнопок HUD")
                                .color(WARNING)
                                .size(11.5),
                        );
                    }
                }
            });
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideplay_proto::{
        InputPermissions, StatsSnapshot, VIDEO_MAX_BITRATE_BPS, VIDEO_MIN_BITRATE_BPS,
    };

    fn validate_preset(spec: &PresetSpec) -> bool {
        let dims_ok = match (spec.width, spec.height) {
            (Some(w), Some(h)) => w >= 2 && h >= 2 && w.is_multiple_of(2) && h.is_multiple_of(2),
            (None, None) => true,
            _ => false,
        };
        dims_ok
            && spec.fps > 0
            && (VIDEO_MIN_BITRATE_BPS..=VIDEO_MAX_BITRATE_BPS).contains(&spec.video_bitrate_bps)
            && spec.audio_bitrate_bps >= 24_000
    }

    #[test]
    fn quality_presets_have_valid_even_dimensions_and_bounds() {
        for spec in QUALITY_PRESETS {
            assert!(validate_preset(&spec), "invalid preset: {}", spec.title);
        }
    }

    #[test]
    fn egui_hud_overlay_renders_compact_and_expanded_without_panic() {
        let ctx = egui::Context::default();
        theme::apply_oxideplay_theme(&ctx);

        let tel = WindowTelemetry {
            mode_label: "P2P Клиент".to_string(),
            codec_label: "Microsoft H264 Video Decoder MFT".to_string(),
            stats: StatsSnapshot {
                fps: 60.0,
                bitrate_kbps: 8_100.0,
                ..Default::default()
            },
            rtt_ms: Some(12.4),
            pli_requests: 1,
            permissions: InputPermissions::all(),
            video_width: 1280,
            video_height: 720,
            audio_enabled: true,
            audio_bitrate_kbps: 96.0,
            audio_underruns: 0,
            audio_plc: 0,
            abr_target_bps: Some(8_000_000),
            abr_decreases: 0,
            abr_increases: 0,
        };

        let mut hud = HudState::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let act = render_hud_overlay(ctx, &tel, false, false, false, &mut hud);
            assert_eq!(act, HudAction::None);
        });

        hud.expanded = true;
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            let act = render_hud_overlay(ctx, &tel, false, true, true, &mut hud);
            assert_eq!(act, HudAction::None);
        });
        assert!(!out.shapes.is_empty());
    }
}
