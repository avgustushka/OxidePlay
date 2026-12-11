//! Native `egui` + `wgpu` dark desktop Launcher (Host / Join / Settings) transitioning
//! seamlessly into the live hardware-accelerated NV12 video + HUD stream window.

use crate::renderer::{
    format_stream_window_title, EguiOverlayState, EguiRenderInput, GpuState, RenderOptions,
    StreamAction, StreamInteraction,
};
use crate::session::{
    ActiveClientStream, ClientControllerHandle, ClientOptions, HostControllerHandle, HostGuiState,
    HostOptions,
};
use crate::theme::{
    self, ACCENT_HOVER, ACCENT_PRIMARY, BG_CARD, DANGER, SUCCESS, TEXT_MUTED, TEXT_PRIMARY,
    TEXT_SECONDARY, WARNING,
};
use crate::ui::{render_hud_overlay, HudAction, QualityPreset, QUALITY_PRESETS};
use anyhow::{Context, Result};
use oxideplay_capture::{list_monitors, MonitorInfo};
use oxideplay_proto::InputEvent;
use oxideplay_proto::InputPermissions;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::error;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuiTab {
    Host,
    Join,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelaySelection {
    Default,
    LocalOnly,
    Custom,
}

struct LauncherState {
    active_tab: GuiTab,
    monitors: Vec<MonitorInfo>,
    selected_monitor: usize,
    preset: QualityPreset,
    custom_width: Option<u32>,
    custom_height: Option<u32>,
    fps: u32,
    video_bitrate_mbps: f32,
    audio_enabled: bool,
    audio_bitrate_bps: u32,
    default_perms: InputPermissions,
    auto_accept: bool,
    custom_pin: String,

    join_name: String,
    join_ticket: String,
    join_pin: String,
    join_audio: bool,
    join_gamepad: bool,
    join_abr: bool,
    join_error: Option<String>,

    relay_selection: RelaySelection,
    custom_relay_url: String,
    hud_default_visible: bool,
    low_power_gpu: bool,
    hide_hints: bool,
    copied_feedback: Option<(String, Instant)>,

    host_ctrl: Option<HostControllerHandle>,
    client_conn: Option<ClientControllerHandle>,
}

impl LauncherState {
    fn new(monitors: Vec<MonitorInfo>) -> Self {
        let balanced = QUALITY_PRESETS[1];
        Self {
            active_tab: GuiTab::Host,
            monitors,
            selected_monitor: 0,
            preset: balanced.kind,
            custom_width: balanced.width,
            custom_height: balanced.height,
            fps: balanced.fps,
            video_bitrate_mbps: balanced.video_bitrate_bps as f32 / 1_000_000.0,
            audio_enabled: true,
            audio_bitrate_bps: balanced.audio_bitrate_bps,
            default_perms: InputPermissions::all(),
            auto_accept: false,
            custom_pin: String::new(),

            join_name: "Игрок".to_string(),
            join_ticket: String::new(),
            join_pin: String::new(),
            join_audio: true,
            join_gamepad: true,
            join_abr: true,
            join_error: None,

            relay_selection: RelaySelection::Default,
            custom_relay_url: String::new(),
            hud_default_visible: true,
            low_power_gpu: false,
            hide_hints: false,
            copied_feedback: None,

            host_ctrl: None,
            client_conn: None,
        }
    }

    fn apply_preset(&mut self, kind: QualityPreset) {
        if let Some(spec) = QUALITY_PRESETS.iter().find(|p| p.kind == kind) {
            self.preset = spec.kind;
            self.custom_width = spec.width;
            self.custom_height = spec.height;
            self.fps = spec.fps;
            self.video_bitrate_mbps = spec.video_bitrate_bps as f32 / 1_000_000.0;
            self.audio_bitrate_bps = spec.audio_bitrate_bps;
        }
    }

    fn resolved_relay(&self) -> (Option<String>, bool) {
        match self.relay_selection {
            RelaySelection::Default => (None, false),
            RelaySelection::LocalOnly => (None, true),
            RelaySelection::Custom => {
                let trimmed = self.custom_relay_url.trim().to_string();
                if trimmed.is_empty() {
                    (None, false)
                } else {
                    (Some(trimmed), false)
                }
            }
        }
    }

    fn mark_copied(&mut self, what: &str) {
        self.copied_feedback = Some((what.to_string(), Instant::now()));
    }

    fn start_hosting(&mut self) {
        let (relay, local_only) = self.resolved_relay();
        let monitor_idx = self
            .monitors
            .get(self.selected_monitor)
            .map(|m| m.index)
            .unwrap_or(0);
        let view_only = !self.default_perms.allow_keyboard
            && !self.default_perms.allow_mouse
            && !self.default_perms.allow_gamepad;
        let pad_only = !self.default_perms.allow_keyboard
            && !self.default_perms.allow_mouse
            && self.default_perms.allow_gamepad;
        let pin = if self.custom_pin.trim().is_empty() {
            None
        } else {
            Some(self.custom_pin.trim().to_string())
        };

        let opts = HostOptions {
            fps: self.fps,
            bitrate: (self.video_bitrate_mbps * 1_000_000.0).round() as u32,
            width: self.custom_width,
            height: self.custom_height,
            monitor: monitor_idx,
            pin,
            relay,
            local_only,
            view_only,
            pad_only,
            auto_accept: self.auto_accept,
            audio_enabled: self.audio_enabled,
            audio_bitrate: self.audio_bitrate_bps,
        };
        self.host_ctrl = Some(HostControllerHandle::start(opts));
    }

    fn start_connecting(&mut self) {
        let ticket = self.join_ticket.trim().to_string();
        let pin = self.join_pin.trim().to_string();
        if ticket.is_empty() {
            self.join_error = Some("Сначала вставьте Room Ticket хоста.".to_string());
            return;
        }
        if pin.len() != 6 || !pin.chars().all(|c| c.is_ascii_digit()) {
            self.join_error = Some("PIN должен состоять ровно из 6 цифр.".to_string());
            return;
        }

        let (relay, local_only) = self.resolved_relay();
        self.join_error = None;
        let name = if self.join_name.trim().is_empty() {
            "Игрок".to_string()
        } else {
            self.join_name.trim().to_string()
        };

        self.client_conn = Some(ClientControllerHandle::start(ClientOptions {
            ticket,
            pin,
            name,
            relay,
            local_only,
            benchmark: None,
            audio_enabled: self.join_audio,
            gamepad_enabled: self.join_gamepad,
            abr_enabled: self.join_abr,
            low_power: self.low_power_gpu,
            hide_hints: self.hide_hints,
        }));
    }

    fn render_ui(&mut self, ctx: &egui::Context) {
        if let Some((_, at)) = &self.copied_feedback {
            if at.elapsed() > Duration::from_secs(2) {
                self.copied_feedback = None;
            }
        }

        let host_status = self.host_ctrl.as_ref().map(|h| h.status());

        egui::TopBottomPanel::top("oxideplay-top-bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_SURFACE)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(20, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("OXIDEPLAY")
                                    .color(ACCENT_HOVER)
                                    .strong()
                                    .size(20.0),
                            );
                            ui.label(
                                egui::RichText::new("P2P")
                                    .color(TEXT_MUTED)
                                    .strong()
                                    .size(13.0),
                            );
                        });
                        ui.label(
                            egui::RichText::new(
                                "Низкозадержечный P2P-стриминг H.264 + Opus поверх QUIC",
                            )
                            .color(TEXT_MUTED)
                            .size(11.5),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(ref st) = host_status {
                            match &st.state {
                                HostGuiState::Streaming { .. } => {
                                    theme::status_badge(ui, "СТРИМ ИДЁТ", SUCCESS);
                                }
                                HostGuiState::PendingApproval { .. } => {
                                    if theme::primary_button(ui, "НУЖНО ОДОБРЕНИЕ — открыть").clicked()
                                    {
                                        self.active_tab = GuiTab::Host;
                                    }
                                }
                                HostGuiState::WaitingForPeer | HostGuiState::Starting => {
                                    theme::status_badge(ui, "ХОСТ ГОТОВ", ACCENT_PRIMARY);
                                }
                                HostGuiState::Error(_) => {
                                    theme::status_badge(ui, "ОШИБКА ХОСТА", DANGER);
                                }
                                HostGuiState::Stopped => {}
                            }
                        }

                        nav_pill(ui, &mut self.active_tab, GuiTab::Settings, "Настройки");
                        nav_pill(ui, &mut self.active_tab, GuiTab::Join, "Подключиться");
                        nav_pill(ui, &mut self.active_tab, GuiTab::Host, "Хост");
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG_BASE).inner_margin(20))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.set_max_width(860.0);
                        match self.active_tab {
                            GuiTab::Host => self.render_host_tab(ui, ctx, host_status.as_ref()),
                            GuiTab::Join => self.render_join_tab(ui),
                            GuiTab::Settings => self.render_settings_tab(ui),
                        }
                    });
                });
            });
    }

    fn render_host_tab(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        host_status: Option<&crate::session::HostStatusSnapshot>,
    ) {
        let is_hosting = host_status
            .is_some_and(|st| !matches!(st.state, HostGuiState::Stopped | HostGuiState::Error(_)));

        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Настройки хоста")
                        .color(TEXT_PRIMARY)
                        .strong()
                        .size(16.0),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !is_hosting && theme::secondary_button(ui, "Обновить экраны").clicked()
                    {
                        self.monitors = list_monitors();
                        if self.selected_monitor >= self.monitors.len() {
                            self.selected_monitor = 0;
                        }
                    }
                });
            });
            ui.add_space(8.0);

            ui.add_enabled_ui(!is_hosting, |ui| {
                // Monitor Picker
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Монитор").color(TEXT_SECONDARY));
                    let current_label = self
                        .monitors
                        .get(self.selected_monitor)
                        .map(|m| format!("[{}] {} ({}x{})", m.index, m.name, m.width, m.height))
                        .unwrap_or_else(|| "Основной экран".to_string());
                    egui::ComboBox::from_id_salt("host-monitor-combo")
                        .selected_text(current_label)
                        .width(360.0)
                        .show_ui(ui, |ui| {
                            for (i, mon) in self.monitors.iter().enumerate() {
                                let label = format!(
                                    "[{}] {} ({}x{})",
                                    mon.index, mon.name, mon.width, mon.height
                                );
                                ui.selectable_value(&mut self.selected_monitor, i, label);
                            }
                        });
                });

                ui.add_space(10.0);
                ui.label(egui::RichText::new("Пресет качества").color(TEXT_SECONDARY));
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for spec in QUALITY_PRESETS {
                        if theme::preset_pill(
                            ui,
                            spec.title,
                            spec.subtitle,
                            self.preset == spec.kind,
                        ) {
                            self.apply_preset(spec.kind);
                        }
                    }
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Битрейт (Мбит/с)").color(TEXT_SECONDARY));
                    let before = self.video_bitrate_mbps;
                    ui.add(
                        egui::Slider::new(&mut self.video_bitrate_mbps, 1.0..=35.0)
                            .step_by(0.5)
                            .suffix(" Мбит/с"),
                    );
                    if (self.video_bitrate_mbps - before).abs() > 0.01 {
                        self.preset = QualityPreset::Custom;
                    }

                    ui.add_space(14.0);
                    ui.label(egui::RichText::new("FPS").color(TEXT_SECONDARY));
                    for candidate in [30u32, 60u32] {
                        if ui
                            .selectable_label(self.fps == candidate, format!("{candidate}"))
                            .clicked()
                        {
                            self.fps = candidate;
                            self.preset = QualityPreset::Custom;
                        }
                    }

                    ui.add_space(14.0);
                    ui.label(egui::RichText::new("Разрешение").color(TEXT_SECONDARY));
                    for (label, dims) in [
                        ("720p", Some((1280u32, 720u32))),
                        ("1080p", Some((1920u32, 1080u32))),
                        ("Родное", None),
                    ] {
                        let selected = match dims {
                            Some((w, h)) => {
                                self.custom_width == Some(w) && self.custom_height == Some(h)
                            }
                            None => self.custom_width.is_none() && self.custom_height.is_none(),
                        };
                        if ui.selectable_label(selected, label).clicked() {
                            match dims {
                                Some((w, h)) => {
                                    self.custom_width = Some(w);
                                    self.custom_height = Some(h);
                                }
                                None => {
                                    self.custom_width = None;
                                    self.custom_height = None;
                                }
                            }
                            self.preset = QualityPreset::Custom;
                        }
                    }
                });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.audio_enabled, "Транслировать звук системы (Opus)");
                    ui.checkbox(&mut self.auto_accept, "Авто-приём по PIN");
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("Ввод по умолчанию:").color(TEXT_SECONDARY));
                    for (label, perms) in [
                        ("Клав+Мышь+Пад", InputPermissions::all()),
                        ("Клав+Мышь", InputPermissions::keyboard_mouse()),
                        (
                            "Только геймпад",
                            InputPermissions {
                                allow_keyboard: false,
                                allow_mouse: false,
                                allow_gamepad: true,
                            },
                        ),
                        ("Только просмотр", InputPermissions::view_only()),
                    ] {
                        if ui
                            .selectable_label(self.default_perms == perms, label)
                            .clicked()
                        {
                            self.default_perms = perms;
                        }
                    }
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Свой PIN (опционально, 6 цифр)")
                            .color(TEXT_SECONDARY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.custom_pin)
                            .hint_text("Случайный")
                            .char_limit(6)
                            .desired_width(120.0),
                    );
                });
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if is_hosting {
                    if theme::danger_button(ui, "Остановить хост").clicked() {
                        if let Some(ref mut ctrl) = self.host_ctrl {
                            ctrl.stop();
                        }
                        self.host_ctrl = None;
                    }
                } else if theme::primary_button(ui, "Запустить хост").clicked() {
                    self.start_hosting();
                }

                if let Some((ref label, _)) = self.copied_feedback {
                    theme::status_badge(ui, label, SUCCESS);
                }
            });
        });

        if let Some(st) = host_status {
            ui.add_space(14.0);
            theme::card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Данные комнаты и клиент")
                            .color(TEXT_PRIMARY)
                            .strong()
                            .size(16.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        match &st.state {
                            HostGuiState::Starting => {
                                ui.spinner();
                                ui.label(egui::RichText::new("Запуск...").color(TEXT_MUTED));
                            }
                            HostGuiState::WaitingForPeer => {
                                theme::status_badge(ui, "Ожидание клиента", ACCENT_PRIMARY);
                            }
                            HostGuiState::PendingApproval { client_name } => {
                                theme::status_badge(
                                    ui,
                                    &format!("Ожидает одобрения: {client_name}"),
                                    WARNING,
                                );
                            }
                            HostGuiState::Streaming { client_name, .. } => {
                                theme::status_badge(
                                    ui,
                                    &format!("Стрим для {client_name}"),
                                    SUCCESS,
                                );
                            }
                            HostGuiState::Error(err) => {
                                theme::status_badge(ui, err, DANGER);
                            }
                            HostGuiState::Stopped => {
                                theme::status_badge(ui, "Остановлен", TEXT_MUTED);
                            }
                        }
                    });
                });

                if !st.pin.is_empty() && !st.ticket.is_empty() {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("PIN:").color(TEXT_SECONDARY));
                        ui.label(
                            egui::RichText::new(&st.pin)
                                .color(ACCENT_HOVER)
                                .monospace()
                                .strong()
                                .size(20.0),
                        );
                        if theme::secondary_button(ui, "Копировать PIN").clicked() {
                            ctx.copy_text(st.pin.clone());
                            self.mark_copied("PIN скопирован");
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Тикет:").color(TEXT_SECONDARY));
                        let mut ro_ticket = st.ticket.clone();
                        ui.add_enabled(
                            false,
                            egui::TextEdit::singleline(&mut ro_ticket).desired_width(540.0),
                        );
                        if theme::secondary_button(ui, "Копировать тикет").clicked() {
                            ctx.copy_text(st.ticket.clone());
                            self.mark_copied("Тикет скопирован");
                        }
                    });

                    if let Some(ref net) = st.net_info {
                        ui.add_space(6.0);
                        if net.relay_url.is_some() {
                            theme::status_badge(ui, "Доступ: Интернет (Relay + P2P)", SUCCESS);
                        } else if net.has_public_ip {
                            theme::status_badge(ui, "Доступ: Прямой внешний IP (UPnP/NAT)", SUCCESS);
                        } else {
                            egui::Frame::new()
                                .fill(egui::Color32::from_rgba_unmultiplied(245, 158, 11, 22))
                                .stroke(egui::Stroke::new(1.0_f32, WARNING))
                                .corner_radius(egui::CornerRadius::same(8))
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    let ips = if net.direct_ips.is_empty() {
                                        "нет".to_string()
                                    } else {
                                        net.direct_ips.join(", ")
                                    };
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "Публичный Relay недоступен (возможно, заблокирован провайдером). Тикет содержит только локальные/VPN адреса: {ips}"
                                        ))
                                        .color(WARNING)
                                        .size(12.0),
                                    );
                                    ui.label(
                                        egui::RichText::new(
                                            "Для подключения через интернет подключите обоим ПК общую сеть Radmin VPN / ZeroTier или укажите свой Relay URL в Настройках.",
                                        )
                                        .color(TEXT_SECONDARY)
                                        .size(11.5),
                                    );
                                });
                        }
                    }
                }

                if let HostGuiState::PendingApproval { ref client_name } = st.state {
                    ui.add_space(12.0);
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgba_unmultiplied(245, 158, 11, 25))
                        .stroke(egui::Stroke::new(1.0_f32, WARNING))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(12)
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Клиент \"{client_name}\" ввёл верный PIN. Разрешить подключение?"
                                ))
                                .color(TEXT_PRIMARY)
                                .strong(),
                            );
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                if let Some(ref ctrl) = self.host_ctrl {
                                    if theme::primary_button(ui, "Принять (Клав+Мышь+Пад)")
                                        .clicked()
                                    {
                                        ctrl.respond_approval(Some(InputPermissions::all()));
                                    }
                                    if theme::secondary_button(ui, "Клав+Мышь").clicked() {
                                        ctrl.respond_approval(Some(
                                            InputPermissions::keyboard_mouse(),
                                        ));
                                    }
                                    if theme::secondary_button(ui, "Только геймпад").clicked() {
                                        ctrl.respond_approval(Some(InputPermissions {
                                            allow_keyboard: false,
                                            allow_mouse: false,
                                            allow_gamepad: true,
                                        }));
                                    }
                                    if theme::secondary_button(ui, "Только просмотр").clicked()
                                    {
                                        ctrl.respond_approval(Some(InputPermissions::view_only()));
                                    }
                                    if theme::danger_button(ui, "Отклонить").clicked() {
                                        ctrl.respond_approval(None);
                                    }
                                }
                            });
                        });
                }

                if let HostGuiState::Streaming {
                    permissions,
                    ref encoder_label,
                    ..
                } = st.state
                {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(format!("Энкодер: {encoder_label}"))
                            .color(TEXT_MUTED)
                            .size(12.5),
                    );
                    ui.add_space(6.0);
                    let mut updated = permissions;
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Права ввода (на лету):")
                                .color(TEXT_SECONDARY),
                        );
                        let k_chg = ui.checkbox(&mut updated.allow_keyboard, "Клавиатура").changed();
                        let m_chg = ui.checkbox(&mut updated.allow_mouse, "Мышь").changed();
                        let g_chg = ui.checkbox(&mut updated.allow_gamepad, "Геймпад").changed();
                        if (k_chg || m_chg || g_chg) && self.host_ctrl.is_some() {
                            if let Some(ref ctrl) = self.host_ctrl {
                                ctrl.update_permissions(updated);
                            }
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::danger_button(ui, "Отключить клиента").clicked() {
                                if let Some(ref ctrl) = self.host_ctrl {
                                    ctrl.kick_peer();
                                }
                            }
                        });
                    });
                }
            });
        }
    }

    fn render_join_tab(&mut self, ui: &mut egui::Ui) {
        let is_connecting = self.client_conn.is_some();

        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Подключиться к хосту")
                    .color(TEXT_PRIMARY)
                    .strong()
                    .size(16.0),
            );
            ui.label(
                egui::RichText::new("Вставьте Room Ticket и 6-значный PIN, полученные от хоста.")
                    .color(TEXT_MUTED)
                    .size(12.5),
            );
            ui.add_space(12.0);

            ui.add_enabled_ui(!is_connecting, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Ваше имя").color(TEXT_SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.join_name).desired_width(240.0),
                    );
                    ui.add_space(16.0);
                    ui.label(egui::RichText::new("PIN").color(TEXT_SECONDARY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.join_pin)
                            .hint_text("123456")
                            .char_limit(6)
                            .desired_width(110.0),
                    );
                });

                ui.add_space(8.0);
                ui.label(egui::RichText::new("Room Ticket").color(TEXT_SECONDARY));
                ui.add(
                    egui::TextEdit::multiline(&mut self.join_ticket)
                        .hint_text("oxideplay1:...")
                        .desired_rows(3)
                        .desired_width(ui.available_width()),
                );

                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.join_audio, "Воспроизводить звук (Opus)");
                    ui.checkbox(&mut self.join_gamepad, "Проброс физического геймпада");
                    ui.checkbox(&mut self.join_abr, "Адаптивный битрейт (ABR)");
                });
            });

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if is_connecting {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(
                            "Установка P2P QUIC-соединения и ожидание одобрения хоста...",
                        )
                        .color(ACCENT_HOVER),
                    );
                    if theme::danger_button(ui, "Отмена").clicked() {
                        if let Some(ref mut conn) = self.client_conn {
                            conn.cancel();
                        }
                        self.client_conn = None;
                    }
                } else if theme::primary_button(ui, "Подключиться").clicked() {
                    self.start_connecting();
                }
            });

            if let Some(ref err) = self.join_error {
                ui.add_space(10.0);
                egui::Frame::new()
                    .fill(egui::Color32::from_rgba_unmultiplied(239, 68, 68, 25))
                    .stroke(egui::Stroke::new(1.0_f32, DANGER))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(err).color(DANGER));
                    });
            }
        });
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Сеть и Relay")
                    .color(TEXT_PRIMARY)
                    .strong()
                    .size(16.0),
            );
            ui.add_space(8.0);
            ui.radio_value(
                &mut self.relay_selection,
                RelaySelection::Default,
                "Стандартный P2P (пробитие NAT + резервный relay n0)",
            );
            ui.radio_value(
                &mut self.relay_selection,
                RelaySelection::LocalOnly,
                "Только локальная сеть LAN (прямой IP, без relay)",
            );
            ui.radio_value(
                &mut self.relay_selection,
                RelaySelection::Custom,
                "Свой Relay URL:",
            );
            if self.relay_selection == RelaySelection::Custom {
                ui.add(
                    egui::TextEdit::singleline(&mut self.custom_relay_url)
                        .hint_text("https://relay.example.com")
                        .desired_width(420.0),
                );
            }
        });

        ui.add_space(12.0);
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Звук, GPU и HUD-оверлей")
                    .color(TEXT_PRIMARY)
                    .strong()
                    .size(16.0),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Битрейт Opus на хосте:").color(TEXT_SECONDARY));
                for kbps in [64_000u32, 96_000, 128_000, 160_000] {
                    if ui
                        .selectable_label(
                            self.audio_bitrate_bps == kbps,
                            format!("{} кбит/с", kbps / 1000),
                        )
                        .clicked()
                    {
                        self.audio_bitrate_bps = kbps;
                    }
                }
            });
            ui.add_space(6.0);
            ui.checkbox(
                &mut self.hud_default_visible,
                "Показывать полупрозрачный HUD-оверлей в окне стрима по умолчанию",
            );
            ui.checkbox(
                &mut self.low_power_gpu,
                "Энергосберегающий режим для слабых ПК (встройка iGPU + VSync, нужен перезапуск окна)",
            );
            ui.checkbox(
                &mut self.hide_hints,
                "Скрыть подсказки клавиш в интерфейсе, HUD и заголовке окна",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let log_dir = crate::log_dir_path();
                ui.label(
                    egui::RichText::new(format!("Логи сессии: {}", log_dir.display()))
                        .color(TEXT_MUTED)
                        .size(11.5),
                );
                if theme::secondary_button(ui, "Открыть папку логов").clicked() {
                    open_log_directory(&log_dir);
                }
            });
        });

        if !self.hide_hints {
            ui.add_space(12.0);
            theme::card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new("Горячие клавиши и защита")
                        .color(TEXT_PRIMARY)
                        .strong()
                        .size(16.0),
                );
                ui.add_space(8.0);
                egui::Grid::new("oxideplay-hotkeys-grid")
                    .num_columns(2)
                    .spacing([24.0, 6.0])
                    .show(ui, |ui| {
                        for (key, desc) in [
                            ("F11 или Alt + Enter", "Полноэкранный режим без рамки (вкл / выкл)"),
                            ("F3 или Ctrl+Alt+O", "Развернуть / свернуть телеметрию и кнопки HUD"),
                            ("Shift + F3", "Скрыть / показать оверлей HUD"),
                            ("Ctrl + Alt + G", "Вкл / выкл 3D захват мыши (для FPS/3D-игр)"),
                            ("Esc (без захвата)", "Отключиться и вернуться в главное меню"),
                            ("Ctrl+Alt+Shift+Esc", "Экстренный kill-switch хоста (мгновенный разрыв + сброс ввода)"),
                        ] {
                            ui.label(egui::RichText::new(key).color(ACCENT_HOVER).monospace());
                            ui.label(egui::RichText::new(desc).color(TEXT_SECONDARY));
                            ui.end_row();
                        }
                    });
            });
        }
    }
}

fn open_log_directory(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(dir).spawn();
}

fn nav_pill(ui: &mut egui::Ui, current: &mut GuiTab, target: GuiTab, label: &str) {
    let selected = *current == target;
    let fill = if selected {
        ACCENT_PRIMARY
    } else {
        BG_CARD
    };
    let text_color = if selected {
        egui::Color32::WHITE
    } else {
        TEXT_SECONDARY
    };
    let btn = egui::Button::new(egui::RichText::new(label).color(text_color).strong())
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(8));
    if ui.add(btn).clicked() {
        *current = target;
    }
}

enum AppMode {
    Launcher,
    Streaming(ActiveClientStream),
}

struct GuiWindowApp {
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    render_opts: RenderOptions,
    egui_state: Option<EguiOverlayState>,
    launcher: LauncherState,
    mode: AppMode,
    interaction: StreamInteraction,
    window_focused: bool,
    window_minimized: bool,
    last_redraw: Instant,
    last_title_update: Instant,
}

impl GuiWindowApp {
    fn exit_stream_to_launcher(&mut self) {
        if let AppMode::Streaming(mut stream) = std::mem::replace(&mut self.mode, AppMode::Launcher)
        {
            self.interaction.set_mouse_lock(
                self.window.as_deref(),
                &stream.telemetry,
                Some(&stream.input_tx),
                false,
            );
            stream.disconnect();
        }
        if self.interaction.fullscreen {
            self.interaction.fullscreen = false;
            if let Some(ref win) = self.window {
                win.set_fullscreen(None);
            }
        }
        if let Some(ref win) = self.window {
            win.set_title("OxidePlay — P2P-стриминг игр с низкой задержкой");
        }
    }
}

impl ApplicationHandler for GuiWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("OxidePlay — P2P-стриминг игр с низкой задержкой")
            .with_inner_size(LogicalSize::new(1100.0, 740.0));

        match event_loop.create_window(attrs) {
            Ok(win) => {
                let win = Arc::new(win);
                match GpuState::new(win.clone(), 1280, 720, self.render_opts) {
                    Ok(gpu) => {
                        let egui_state = EguiOverlayState::new(&win, gpu.max_texture_side());
                        self.gpu = Some(gpu);
                        self.egui_state = Some(egui_state);
                        self.window = Some(win);
                    }
                    Err(err) => {
                        error!(error = %err, "Failed to initialize wgpu/egui state");
                        event_loop.exit();
                    }
                }
            }
            Err(err) => {
                error!(error = %err, "Failed to create GUI window");
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(win) = self.window.clone() else {
            return;
        };

        if let WindowEvent::CloseRequested = &event {
            self.exit_stream_to_launcher();
            if let Some(ref mut conn) = self.launcher.client_conn {
                conn.cancel();
            }
            self.launcher.client_conn = None;
            if let Some(ref mut host) = self.launcher.host_ctrl {
                host.stop();
            }
            self.launcher.host_ctrl = None;
            event_loop.exit();
            return;
        }

        if let WindowEvent::Focused(focused) = &event {
            self.window_focused = *focused;
        }

        if let WindowEvent::Resized(new_size) = &event {
            self.window_minimized = new_size.width == 0 || new_size.height == 0;
            if let Some(gpu) = &mut self.gpu {
                gpu.resize(new_size.width, new_size.height);
            }
        }

        if let WindowEvent::RedrawRequested = &event {
            // Check async client connect progress when in Launcher mode.
            if matches!(self.mode, AppMode::Launcher) {
                if let Some(ref mut conn) = self.launcher.client_conn {
                    if let Some(result) = conn.poll() {
                        self.launcher.client_conn = None;
                        match result {
                            Ok(stream) => {
                                if let Some(gpu) = &mut self.gpu {
                                    gpu.set_video_dimensions(
                                        stream.video_width,
                                        stream.video_height,
                                    );
                                }
                                self.interaction = StreamInteraction::new(
                                    self.launcher.hud_default_visible,
                                    self.launcher.hide_hints,
                                );
                                self.mode = AppMode::Streaming(stream);
                            }
                            Err(err) => {
                                self.launcher.join_error = Some(format!("{err:#}"));
                            }
                        }
                    }
                }
            }

            let mut leave_stream = false;
            self.last_redraw = Instant::now();
            match &mut self.mode {
                AppMode::Launcher => {
                    let minimized = self.window_minimized || win.is_minimized().unwrap_or(false);
                    if !minimized {
                        if let (Some(gpu), Some(egui_st)) = (&mut self.gpu, &mut self.egui_state) {
                            let launcher = &mut self.launcher;
                            let full_out = egui_st.run(&win, |ctx| {
                                launcher.render_ui(ctx);
                            });
                            let ppp = full_out.pixels_per_point;
                            let paint_jobs = egui_st.ctx.tessellate(full_out.shapes, ppp);
                            let egui_in = EguiRenderInput {
                                paint_jobs: &paint_jobs,
                                textures_delta: &full_out.textures_delta,
                                pixels_per_point: ppp,
                            };
                            if let Err(err) = gpu.render_frame(false, Some(egui_in)) {
                                error!(error = %err, "Launcher render error");
                            }
                        }
                    }
                }
                AppMode::Streaming(stream) => {
                    if !stream.running.load(Ordering::Acquire) {
                        leave_stream = true;
                    } else if let (Some(gpu), Some(egui_st)) =
                        (&mut self.gpu, &mut self.egui_state)
                    {
                        if let Some(frame) = stream.render_mailbox.try_recv() {
                            if let Err(err) = gpu.upload_nv12(&frame) {
                                error!(error = %err, "Stream NV12 upload error");
                            }
                        }
                        let tel_snapshot =
                            stream.telemetry.lock().map(|g| g.clone()).unwrap_or_default();
                        let locked = self.interaction.mouse_locked;
                        let fs = self.interaction.fullscreen;
                        let hide_hints = self.interaction.hide_hints;
                        let hud = &mut self.interaction.hud;
                        let mut hud_action = HudAction::None;
                        let full_out = egui_st.run(&win, |ctx| {
                            hud_action = render_hud_overlay(ctx, &tel_snapshot, locked, fs, hide_hints, hud);
                        });
                        let ppp = full_out.pixels_per_point;
                        let paint_jobs = egui_st.ctx.tessellate(full_out.shapes, ppp);
                        let egui_in = EguiRenderInput {
                            paint_jobs: &paint_jobs,
                            textures_delta: &full_out.textures_delta,
                            pixels_per_point: ppp,
                        };
                        if let Err(err) = gpu.render_frame(true, Some(egui_in)) {
                            error!(error = %err, "Stream render error");
                        }

                        match hud_action {
                            HudAction::None => {}
                            HudAction::ToggleMouseLock => {
                                let next = !self.interaction.mouse_locked;
                                self.interaction.set_mouse_lock(
                                    Some(&win),
                                    &stream.telemetry,
                                    Some(&stream.input_tx),
                                    next,
                                );
                            }
                            HudAction::ToggleFullscreen => {
                                self.interaction.toggle_fullscreen(Some(&win));
                            }
                            HudAction::ForceKeyframe => {
                                let _ = stream.action_tx.try_send(StreamAction::ForceKeyframe);
                            }
                            HudAction::Disconnect => {
                                leave_stream = true;
                            }
                        }

                        if self.last_title_update.elapsed() >= Duration::from_millis(250) {
                            self.last_title_update = Instant::now();
                            if let Ok(tel) = stream.telemetry.lock() {
                                win.set_title(&format_stream_window_title(
                                    &tel,
                                    self.interaction.mouse_locked,
                                    self.interaction.hide_hints,
                                ));
                            }
                        }
                    }
                }
            }

            if leave_stream {
                self.exit_stream_to_launcher();
            }
            return;
        }

        // Route window events depending on Launcher vs Streaming mode.
        let mut disconnect_now = false;
        match &mut self.mode {
            AppMode::Launcher => {
                if let Some(egui_st) = &mut self.egui_state {
                    let _ = egui_st.on_window_event(&win, &event);
                }
            }
            AppMode::Streaming(stream) => {
                let (egui_consumed, egui_wants_kb, egui_wants_ptr) =
                    if !self.interaction.mouse_locked {
                        if let Some(egui_st) = &mut self.egui_state {
                            let resp = egui_st.on_window_event(&win, &event);
                            (
                                resp.consumed,
                                egui_st.ctx.wants_keyboard_input(),
                                egui_st.ctx.wants_pointer_input(),
                            )
                        } else {
                            (false, false, false)
                        }
                    } else {
                        (false, false, false)
                    };

                if let Some(gpu) = &self.gpu {
                    if self.interaction.handle_stream_input(
                        Some(&win),
                        gpu,
                        &stream.telemetry,
                        Some(&stream.input_tx),
                        &event,
                        egui_consumed,
                        egui_wants_kb,
                        egui_wants_ptr,
                    ) {
                        let _ = stream.input_tx.try_send(InputEvent::ReleaseAll);
                        disconnect_now = true;
                    }
                }
            }
        }
        if disconnect_now {
            self.exit_stream_to_launcher();
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let AppMode::Streaming(ref stream) = self.mode {
            self.interaction
                .handle_device_event(&event, Some(&stream.input_tx));
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(win) = &self.window else {
            return;
        };
        match &self.mode {
            AppMode::Launcher => {
                let minimized = self.window_minimized || win.is_minimized().unwrap_or(false);
                let interval = if minimized || !self.window_focused {
                    Duration::from_millis(250)
                } else {
                    Duration::from_millis(33)
                };
                event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + interval));
                if !minimized
                    && (self.last_redraw.elapsed() >= interval
                        || self.launcher.client_conn.is_some())
                {
                    win.request_redraw();
                }
            }
            AppMode::Streaming(stream) => {
                event_loop.set_control_flow(ControlFlow::WaitUntil(
                    Instant::now() + Duration::from_millis(8),
                ));
                if stream.render_mailbox.has_pending()
                    || self.last_redraw.elapsed() >= Duration::from_millis(33)
                {
                    win.request_redraw();
                }
            }
        }
    }
}

/// Launches the native obsidian dark `egui` desktop application (Host / Join / Settings + Live Stream).
pub fn run_gui(render_opts: RenderOptions) -> Result<()> {
    let monitors = list_monitors();
    let event_loop = EventLoop::new().context("create GUI EventLoop")?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(33),
    ));

    let mut launcher = LauncherState::new(monitors);
    launcher.low_power_gpu = render_opts.low_power;
    launcher.hide_hints = render_opts.hide_hints;

    let mut app = GuiWindowApp {
        window: None,
        gpu: None,
        render_opts,
        egui_state: None,
        launcher,
        mode: AppMode::Launcher,
        interaction: StreamInteraction::new(true, render_opts.hide_hints),
        window_focused: true,
        window_minimized: false,
        last_redraw: Instant::now(),
        last_title_update: Instant::now(),
    };

    event_loop.run_app(&mut app).context("run GUI EventLoop")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_launcher_all_tabs_render_without_panic() {
        let ctx = egui::Context::default();
        theme::apply_oxideplay_theme(&ctx);

        let mut launcher = LauncherState::new(vec![MonitorInfo {
            index: 0,
            name: "Test Monitor".to_string(),
            width: 1920,
            height: 1080,
        }]);

        for tab in [GuiTab::Host, GuiTab::Join, GuiTab::Settings] {
            launcher.active_tab = tab;
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                launcher.render_ui(ctx);
            });
            assert!(!out.shapes.is_empty(), "empty shapes for tab {tab:?}");
        }
    }
}
