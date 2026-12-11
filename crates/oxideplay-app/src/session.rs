//! OxidePlay P2P Host, Client, GUI Runtime Controllers, and End-to-End Benchmark orchestration.

use crate::renderer::{self, RenderOptions, StreamAction, WindowTelemetry};
use anyhow::{Context, Result};
use oxideplay_audio::{
    generate_sine_frame, AudioJitterBuffer, AudioPlayerHandle, JitterConfig, JitterPop,
    JitterStats, OpusAudioDecoder, OpusAudioEncoder, WasapiLoopbackCapturer,
};
use oxideplay_capture::{
    BufferRecycler, CaptureConfig, CapturedFrame, FrameMailbox, ScreenCapturer,
};
use oxideplay_codec::color::bgra_to_nv12;
use oxideplay_codec::{
    Nv12Frame, PlatformH264Decoder, PlatformH264Encoder, VideoDecoder, VideoEncoder,
};
use oxideplay_input::{
    monitor_rect_by_index, ClientGamepadReader, EmergencyHotkeyGuard, InputInjector, MonitorRect,
    PlatformInputBackend,
};
use oxideplay_net::{
    format_pin, generate_pin, parse_pin, ApprovalPolicy, ClientEndpoint, HostEndpoint,
    IncomingDatagram, NetConfig, NetRelayMode, PeerTransport, TicketNetInfo,
};
use oxideplay_proto::{
    AbrConfig, AbrController, AbrStats, AudioCodec, AudioConfig, AudioPacketHeader, ControlMsg,
    FrameReassembler, ImpairmentConfig, InputEvent, InputPermissions, NetImpairment,
    NetworkSample, PipelineStats, ReassembledFrame, ReassemblyStats, StageTimings, StatsSnapshot,
    VideoConfig, AUDIO_DEFAULT_BITRATE_BPS, AUDIO_MAX_BITRATE_BPS, AUDIO_MIN_BITRATE_BPS,
    AUDIO_PACKET_HEADER_SIZE, VIDEO_MAX_BITRATE_BPS, VIDEO_MIN_BITRATE_BPS,
};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

const DEADMAN_TIMEOUT: Duration = Duration::from_millis(500);
const CLIENT_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(200);

/// Options for hosting a P2P stream.
pub struct HostOptions {
    pub fps: u32,
    pub bitrate: u32,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub monitor: usize,
    pub pin: Option<String>,
    pub relay: Option<String>,
    pub local_only: bool,
    pub view_only: bool,
    pub pad_only: bool,
    pub auto_accept: bool,
    pub audio_enabled: bool,
    pub audio_bitrate: u32,
}

/// Options for connecting as a P2P client.
pub struct ClientOptions {
    pub ticket: String,
    pub pin: String,
    pub name: String,
    pub relay: Option<String>,
    pub local_only: bool,
    pub benchmark: Option<u64>,
    pub audio_enabled: bool,
    pub gamepad_enabled: bool,
    pub abr_enabled: bool,
    pub low_power: bool,
    pub hide_hints: bool,
}

/// Options for the local end-to-end P2P benchmark.
pub struct P2pBenchmarkOptions {
    pub seconds: u64,
    pub fps: u32,
    pub bitrate: u32,
    pub width: u32,
    pub height: u32,
    pub monitor: usize,
    pub audio_enabled: bool,
    pub sim_loss_percent: f32,
}

struct EncodedOutPacket {
    frame_id: u32,
    pts_us: u64,
    is_keyframe: bool,
    data: Vec<u8>,
}

struct EncodedAudioOut {
    header: AudioPacketHeader,
    data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostAudioSource {
    Disabled,
    WasapiLoopback,
    SyntheticSine,
}

#[derive(Debug, Default, Clone, Copy)]
struct AudioSummary {
    enabled: bool,
    bitrate_kbps: f32,
    stats: JitterStats,
}

#[derive(Debug, Default, Clone, Copy)]
struct RttAccumulator {
    last_rtt_ms: Option<f32>,
    sum_rtt_ms: f64,
    samples: u64,
}

impl RttAccumulator {
    fn record(&mut self, rtt_ms: f32) {
        self.last_rtt_ms = Some(rtt_ms);
        self.sum_rtt_ms += f64::from(rtt_ms);
        self.samples += 1;
    }

    fn avg_ms(&self) -> f32 {
        if self.samples == 0 {
            0.0
        } else {
            (self.sum_rtt_ms / self.samples as f64) as f32
        }
    }
}

#[derive(Debug, Default, Clone)]
struct ClientSummary {
    decoder_name: String,
    decoder_hw: bool,
    stats: StatsSnapshot,
    reassembly: ReassemblyStats,
    audio: AudioSummary,
    abr: Option<AbrStats>,
    avg_rtt_ms: f32,
    last_rtt_ms: Option<f32>,
    sim_dropped_datagrams: u64,
}

fn build_audio_config(enabled: bool, bitrate_bps: u32) -> AudioConfig {
    if !enabled {
        return AudioConfig::disabled();
    }
    AudioConfig {
        bitrate_bps: bitrate_bps.clamp(AUDIO_MIN_BITRATE_BPS, AUDIO_MAX_BITRATE_BPS),
        ..AudioConfig::default()
    }
}

pub fn build_net_config(relay: Option<String>, local_only: bool) -> NetConfig {
    let relay_mode = if local_only {
        NetRelayMode::Disabled
    } else if let Some(url) = relay {
        NetRelayMode::Custom(url)
    } else {
        NetRelayMode::Default
    };
    NetConfig { relay_mode }
}

fn prompt_host_approval(
    client_name: &str,
    default_perms: InputPermissions,
    view_only_cap: bool,
) -> Option<InputPermissions> {
    println!("\n[OxidePlay] Клиент \"{client_name}\" прошёл проверку PIN.");
    if view_only_cap {
        print!("Принять подключение? [v = Только просмотр (по умолч.), n = Отклонить]: ");
    } else if default_perms == pad_only_permissions() {
        print!("Принять подключение? [p = Только геймпад (по умолч.), y = Клав+Мышь+Пад, v = Просмотр, n = Отклонить]: ");
    } else {
        print!("Принять подключение? [y = Клав+Мышь+Пад (по умолч.), k = Клав+Мышь, p = Только геймпад, v = Просмотр, n = Отклонить]: ");
    }
    let _ = io::stdout().flush();

    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return None;
    }
    let choice = line.trim().to_lowercase();
    match choice.as_str() {
        "" => Some(if view_only_cap {
            InputPermissions::view_only()
        } else {
            default_perms
        }),
        "y" | "yes" | "д" | "да" => Some(if view_only_cap {
            InputPermissions::view_only()
        } else {
            InputPermissions::all()
        }),
        "k" | "km" | "к" => Some(if view_only_cap {
            InputPermissions::view_only()
        } else {
            InputPermissions::keyboard_mouse()
        }),
        "p" | "pad" | "п" => Some(if view_only_cap {
            InputPermissions::view_only()
        } else {
            pad_only_permissions()
        }),
        "v" | "view" | "м" => Some(InputPermissions::view_only()),
        _ => None,
    }
}

const fn pad_only_permissions() -> InputPermissions {
    InputPermissions {
        allow_keyboard: false,
        allow_mouse: false,
        allow_gamepad: true,
    }
}

/// Runs the P2P host until Ctrl+C is pressed.
pub fn run_host(opts: HostOptions) -> Result<()> {
    let pin = match opts.pin {
        Some(ref s) => parse_pin(s).context("parse --pin")?,
        None => generate_pin(),
    };

    let monitor_rect = monitor_rect_by_index(opts.monitor);
    let capturer = ScreenCapturer::start(CaptureConfig {
        monitor_index: opts.monitor,
        target_fps: opts.fps,
        capture_cursor: true,
    })
    .context("start screen capture")?;

    let enc_w = (opts.width.unwrap_or(capturer.width()) & !1).max(2);
    let enc_h = (opts.height.unwrap_or(capturer.height()) & !1).max(2);
    let video_cfg = VideoConfig {
        width: enc_w,
        height: enc_h,
        fps: opts.fps,
        bitrate_bps: opts.bitrate,
        keyframe_interval_frames: opts.fps.saturating_mul(2).max(30),
    };

    let emergency_guard = Arc::new(
        EmergencyHotkeyGuard::start().context("start emergency kill-switch hotkey guard")?,
    );

    let net_cfg = build_net_config(opts.relay, opts.local_only);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create tokio runtime")?;

    let host = rt
        .block_on(HostEndpoint::bind(net_cfg))
        .context("bind host endpoint")?;
    let ticket = host.ticket().context("encode host ticket")?;

    let default_perms = if opts.view_only {
        InputPermissions::view_only()
    } else if opts.pad_only {
        pad_only_permissions()
    } else {
        InputPermissions::all()
    };
    let net_info = host.net_info();
    let audio_cfg = build_audio_config(opts.audio_enabled, opts.audio_bitrate);

    println!("\n=== OxidePlay Хост готов ===");
    println!(
        "Доступ   : {}",
        if net_info.relay_url.is_some() {
            "Интернет (Relay + P2P)".to_string()
        } else if net_info.has_public_ip {
            "Прямой внешний IP (UPnP/NAT)".to_string()
        } else {
            format!("Только LAN/VPN (IP: {})", net_info.direct_ips.join(", "))
        }
    );
    println!(
        "Поток    : {}x{} @ {} FPS ({:.2} Мбит/с)",
        enc_w,
        enc_h,
        opts.fps,
        opts.bitrate as f64 / 1_000_000.0
    );
    if audio_cfg.enabled {
        println!(
            "Аудио    : Opus {} Гц {} кан. ({:.0} кбит/с, {} мс)",
            audio_cfg.sample_rate,
            audio_cfg.channels,
            audio_cfg.bitrate_bps as f64 / 1000.0,
            audio_cfg.frame_ms
        );
    } else {
        println!("Аудио    : Отключено");
    }
    println!(
        "Ввод     : {} (авто-приём={})",
        crate::ui::permissions_label_ru(default_perms),
        opts.auto_accept
    );
    println!("KillKey  : Ctrl+Alt+Shift+Esc (мгновенный разрыв + сброс ввода)");
    println!("PIN      : {}", format_pin(&pin));
    println!("Тикет    : {ticket}");
    println!("Нажмите Ctrl+C, чтобы остановить хост.\n");

    let running = Arc::new(AtomicBool::new(true));
    let capture_mailbox = capturer.mailbox();
    let capture_recycler = capturer.recycler();

    let ctrl_running = Arc::clone(&running);
    let ctrl_mb = capture_mailbox.clone();
    rt.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("Ctrl+C received, shutting down host...");
            ctrl_running.store(false, Ordering::Release);
            ctrl_mb.close();
        }
    });

    rt.block_on(async {
        while running.load(Ordering::Acquire) {
            let _ = emergency_guard.take_triggered();
            info!("Waiting for client connection...");
            let approval = if opts.auto_accept {
                ApprovalPolicy::AutoAllow(default_perms)
            } else {
                let view_cap = opts.view_only;
                ApprovalPolicy::Prompt(Box::new(move |name| {
                    prompt_host_approval(name, default_perms, view_cap)
                }))
            };

            let session = tokio::select! {
                res = host.accept_peer(pin, video_cfg, audio_cfg, approval) => match res {
                    Ok(s) => s,
                    Err(err) => {
                        warn!(error = %err, "Peer handshake failed");
                        continue;
                    }
                },
                _ = wait_until_stopped(&running) => break,
            };

            info!(
                client = %session.client_name,
                perms = session.permissions.short_label(),
                audio_enabled = session.audio_config.enabled,
                "Streaming to peer"
            );
            let audio_source = if session.audio_config.enabled {
                HostAudioSource::WasapiLoopback
            } else {
                HostAudioSource::Disabled
            };
            if let Err(err) = serve_host_session(
                video_cfg,
                session.audio_config,
                audio_source,
                monitor_rect,
                session.permissions,
                capture_mailbox.clone(),
                Some(capture_recycler.clone()),
                session.transport,
                Arc::clone(&running),
                Some(Arc::clone(&emergency_guard)),
                None,
                None,
                None,
            )
            .await
            {
                warn!(error = %err, "Host session ended");
            }
        }
    });

    running.store(false, Ordering::Release);
    capture_mailbox.close();
    capturer.stop();
    rt.block_on(host.close());
    Ok(())
}

/// Connects as a P2P client and renders the live stream (or runs a headless benchmark).
pub fn run_client(opts: ClientOptions) -> Result<()> {
    let pin = parse_pin(&opts.pin).context("parse --pin")?;
    let net_cfg = build_net_config(opts.relay, opts.local_only);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create tokio runtime")?;

    let client = rt
        .block_on(ClientEndpoint::bind_for_ticket(net_cfg, &opts.ticket))
        .context("bind client endpoint")?;
    let session = rt
        .block_on(client.connect(&opts.ticket, pin, opts.name))
        .context("connect to host")?;

    let video_cfg = session.video_config;
    let audio_cfg = if opts.audio_enabled && session.audio_config.enabled {
        session.audio_config
    } else {
        AudioConfig::disabled()
    };
    let permissions = session.permissions;
    let render_mailbox: FrameMailbox<Nv12Frame> = FrameMailbox::new();
    let telemetry = Arc::new(Mutex::new(WindowTelemetry {
        mode_label: "P2P Клиент".to_string(),
        codec_label: "Подключение...".to_string(),
        stats: StatsSnapshot::default(),
        rtt_ms: Some(0.0),
        pli_requests: 0,
        permissions,
        video_width: video_cfg.width,
        video_height: video_cfg.height,
        audio_enabled: audio_cfg.enabled,
        audio_bitrate_kbps: 0.0,
        audio_underruns: 0,
        audio_plc: 0,
        abr_target_bps: opts.abr_enabled.then_some(video_cfg.bitrate_bps),
        abr_decreases: 0,
        abr_increases: 0,
    }));
    let running = Arc::new(AtomicBool::new(true));
    let headless = opts.benchmark.is_some();

    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);
    let (action_tx, action_rx) = mpsc::channel::<StreamAction>(16);
    let _gamepad_guard = if !headless && opts.gamepad_enabled && permissions.allow_gamepad {
        match ClientGamepadReader::start(input_tx.clone()) {
            Ok(reader) => Some(reader),
            Err(err) => {
                warn!(error = %err, "Gamepad polling unavailable; continuing with KB/Mouse only");
                None
            }
        }
    } else {
        None
    };

    let (summary_tx, summary_rx) = std::sync::mpsc::channel::<ClientSummary>();
    let net_thread_running = Arc::clone(&running);
    let net_render_mb = render_mailbox.clone();
    let net_telemetry = Arc::clone(&telemetry);
    let transport = session.transport.clone();
    let abr_enabled = opts.abr_enabled;

    let net_thread = thread::Builder::new()
        .name("oxideplay-client-net".to_string())
        .spawn(move || {
            let summary = rt.block_on(run_client_session(
                video_cfg,
                audio_cfg,
                headless,
                abr_enabled,
                0.0,
                transport,
                net_render_mb,
                net_telemetry,
                net_thread_running,
                Some(input_rx),
                Some(action_rx),
            ));
            let _ = summary_tx.send(summary);
            rt.block_on(client.close());
        })
        .context("spawn client network thread")?;

    let app_res = if let Some(secs) = opts.benchmark {
        drop(input_tx);
        drop(action_tx);
        let duration = Duration::from_secs(secs.max(1));
        let start = Instant::now();
        while start.elapsed() < duration && running.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(100));
        }
        running.store(false, Ordering::Release);
        session.transport.close("benchmark complete");
        Ok(())
    } else {
        renderer::run_window(
            video_cfg.width,
            video_cfg.height,
            RenderOptions {
                low_power: opts.low_power,
                hide_hints: opts.hide_hints,
            },
            render_mailbox.clone(),
            Arc::clone(&telemetry),
            Arc::clone(&running),
            Some(input_tx),
            Some(action_tx),
        )
    };

    running.store(false, Ordering::Release);
    session.transport.close("client closed");
    render_mailbox.close();
    let _ = net_thread.join();
    if let Ok(summary) = summary_rx.try_recv() {
        if opts.benchmark.is_some() {
            print_client_summary(video_cfg, &summary);
        }
    }

    app_res
}

/// Runs a full live end-to-end P2P loopback benchmark over local QUIC sockets (View-Only).
pub fn run_p2p_benchmark(opts: P2pBenchmarkOptions) -> Result<()> {
    let monitor_rect = monitor_rect_by_index(opts.monitor);
    let capturer = ScreenCapturer::start(CaptureConfig {
        monitor_index: opts.monitor,
        target_fps: opts.fps,
        capture_cursor: true,
    })
    .context("start screen capture")?;

    let video_cfg = VideoConfig {
        width: (opts.width & !1).max(2),
        height: (opts.height & !1).max(2),
        fps: opts.fps,
        bitrate_bps: opts.bitrate,
        keyframe_interval_frames: opts.fps.saturating_mul(2).max(30),
    };
    let audio_cfg = build_audio_config(opts.audio_enabled, AUDIO_DEFAULT_BITRATE_BPS);

    let pin = generate_pin();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create tokio runtime")?;

    let local_cfg = NetConfig {
        relay_mode: NetRelayMode::Disabled,
    };
    let host = rt.block_on(HostEndpoint::bind(local_cfg.clone()))?;
    let client = rt.block_on(ClientEndpoint::bind(local_cfg))?;
    let ticket = host.ticket()?;

    let (host_session, client_session) = rt.block_on(async {
        let (h_res, c_res) = tokio::join!(
            host.accept_peer(
                pin,
                video_cfg,
                audio_cfg,
                ApprovalPolicy::AutoAllow(InputPermissions::view_only()),
            ),
            client.connect(&ticket, pin, "P2PBenchmarkClient".to_string())
        );
        Ok::<_, anyhow::Error>((h_res.context("host accept")?, c_res.context("client connect")?))
    })?;

    let running = Arc::new(AtomicBool::new(true));
    let capture_mailbox = capturer.mailbox();
    let capture_recycler = capturer.recycler();
    let render_mailbox: FrameMailbox<Nv12Frame> = FrameMailbox::new();
    let telemetry = Arc::new(Mutex::new(WindowTelemetry::default()));
    let host_enc_meta = Arc::new(Mutex::new(String::new()));

    let host_running = Arc::clone(&running);
    let host_cap_mb = capture_mailbox.clone();
    let host_transport = host_session.transport.clone();
    let host_meta_out = Arc::clone(&host_enc_meta);
    let host_audio_source = if audio_cfg.enabled {
        HostAudioSource::SyntheticSine
    } else {
        HostAudioSource::Disabled
    };

    let host_task = rt.spawn(async move {
        let _ = serve_host_session(
            video_cfg,
            audio_cfg,
            host_audio_source,
            monitor_rect,
            host_session.permissions,
            host_cap_mb,
            Some(capture_recycler),
            host_transport,
            host_running,
            None,
            Some(host_meta_out),
            None,
            None,
        )
        .await;
    });

    let client_running = Arc::clone(&running);
    let client_transport = client_session.transport.clone();
    let client_render_mb = render_mailbox.clone();
    let client_telemetry = Arc::clone(&telemetry);

    let client_task = rt.spawn(run_client_session(
        video_cfg,
        audio_cfg,
        true,
        true,
        opts.sim_loss_percent,
        client_transport,
        client_render_mb,
        client_telemetry,
        client_running,
        None,
        None,
    ));

    let duration = Duration::from_secs(opts.seconds.max(1));
    info!(
        seconds = duration.as_secs(),
        resolution = %format!("{}x{}", video_cfg.width, video_cfg.height),
        fps = video_cfg.fps,
        audio = audio_cfg.enabled,
        sim_loss_percent = opts.sim_loss_percent,
        "Running OxidePlay P2P QUIC end-to-end benchmark..."
    );

    let start = Instant::now();
    while start.elapsed() < duration && running.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(100));
    }

    running.store(false, Ordering::Release);
    capture_mailbox.close();
    render_mailbox.close();
    host_session.transport.close("benchmark finished");
    client_session.transport.close("benchmark finished");

    let _ = rt.block_on(host_task);
    let summary = rt.block_on(client_task).context("client benchmark task")?;

    capturer.stop();
    rt.block_on(client.close());
    rt.block_on(host.close());

    let encoder_label = host_enc_meta
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|_| "Unknown".to_string());

    println!("\n=== OxidePlay P2P Benchmark ({}s) ===", duration.as_secs());
    println!("Encoder   : {encoder_label}");
    println!(
        "Decoder   : {} (hw/dxva={})",
        summary.decoder_name, summary.decoder_hw
    );
    println!("Stream    : {}x{} @ {} FPS", video_cfg.width, video_cfg.height, video_cfg.fps);
    if opts.sim_loss_percent > 0.0 || summary.sim_dropped_datagrams > 0 {
        println!(
            "SimLoss   : {:.1}% configured, {} datagrams dropped",
            opts.sim_loss_percent, summary.sim_dropped_datagrams
        );
    }
    println!(
        "Frames    : {} decoded ({} keyframes), reassembly_dropped={}, pli_requests={}",
        summary.stats.frames_total,
        summary.stats.keyframes_total,
        summary.reassembly.dropped_frames,
        summary.reassembly.pli_requests
    );
    println!("CaptureDrp: {}", capture_mailbox.dropped_count());
    println!("Avg FPS   : {:.2}", summary.stats.fps);
    println!("Bitrate   : {:.2} Mbps", summary.stats.bitrate_kbps / 1000.0);
    if summary.audio.enabled {
        println!(
            "Audio     : {} rx, {} played, {:.1} kbps, plc={}, overflow_drop={}, underruns={}",
            summary.audio.stats.packets_received,
            summary.audio.stats.packets_played,
            summary.audio.bitrate_kbps,
            summary.audio.stats.concealed_frames,
            summary.audio.stats.dropped_overflow,
            summary.audio.stats.underruns
        );
    } else {
        println!("Audio     : Disabled");
    }
    if let Some(abr) = summary.abr {
        println!(
            "ABR       : target {:.0} kbps (down={}, up={})",
            abr.current_bitrate_bps as f64 / 1000.0,
            abr.decreases,
            abr.increases
        );
    }
    println!(
        "QUIC RTT  : avg {:.2} ms | last {:.2} ms",
        summary.avg_rtt_ms,
        summary.last_rtt_ms.unwrap_or(0.0)
    );
    println!(
        "Decode    : min {:.2} ms | avg {:.2} ms | p95 {:.2} ms",
        summary.stats.decode.min, summary.stats.decode.avg, summary.stats.decode.p95
    );
    println!("=============================================\n");

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn serve_host_session(
    video_cfg: VideoConfig,
    audio_cfg: AudioConfig,
    audio_source: HostAudioSource,
    monitor_rect: MonitorRect,
    permissions: InputPermissions,
    capture_mailbox: FrameMailbox<CapturedFrame>,
    capture_recycler: Option<BufferRecycler>,
    transport: PeerTransport,
    running: Arc<AtomicBool>,
    emergency_guard: Option<Arc<EmergencyHotkeyGuard>>,
    encoder_label_out: Option<Arc<Mutex<String>>>,
    mut perm_rx: Option<mpsc::UnboundedReceiver<InputPermissions>>,
    session_keepalive: Option<Arc<AtomicBool>>,
) -> Result<()> {
    let session_active = session_keepalive.unwrap_or_else(|| Arc::new(AtomicBool::new(true)));
    let force_idr = Arc::new(AtomicBool::new(true));
    let pending_bitrate = Arc::new(AtomicU32::new(0));
    let (pkt_tx, mut pkt_rx) = mpsc::channel::<EncodedOutPacket>(4);

    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<String>>();
    let enc_active = Arc::clone(&session_active);
    let enc_running = Arc::clone(&running);
    let enc_force_idr = Arc::clone(&force_idr);
    let enc_pending_bitrate = Arc::clone(&pending_bitrate);

    // Dedicated COM thread for Media Foundation encoder.
    let enc_thread = thread::Builder::new()
        .name("oxideplay-host-enc".to_string())
        .spawn(move || {
            let mut encoder = match PlatformH264Encoder::new(video_cfg) {
                Ok(e) => e,
                Err(err) => {
                    let _ = init_tx.send(Err(err.into()));
                    return;
                }
            };
            let info = encoder.info().clone();
            let _ = init_tx.send(Ok(format!(
                "{} (hw={}, async={})",
                info.name, info.is_hardware, info.is_async
            )));

            let mut nv12_scratch = Vec::new();
            let mut frame_id = 1u32;
            let start = Instant::now();

            while enc_active.load(Ordering::Acquire) && enc_running.load(Ordering::Acquire) {
                let Some(captured) = capture_mailbox.recv_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                if !enc_active.load(Ordering::Acquire) || !enc_running.load(Ordering::Acquire) {
                    if let Some(ref rec) = capture_recycler {
                        rec.recycle(captured.bgra);
                    }
                    break;
                }

                let conv_res = bgra_to_nv12(
                    &captured.bgra,
                    captured.width,
                    captured.height,
                    captured.stride,
                    video_cfg.width,
                    video_cfg.height,
                    &mut nv12_scratch,
                );
                if let Some(ref rec) = capture_recycler {
                    rec.recycle(captured.bgra);
                }
                if let Err(err) = conv_res {
                    error!(error = %err, "host bgra_to_nv12 failed");
                    continue;
                }

                if enc_force_idr.swap(false, Ordering::AcqRel) {
                    let _ = encoder.force_keyframe();
                }
                let new_bps = enc_pending_bitrate.swap(0, Ordering::AcqRel);
                if new_bps > 0 {
                    let _ = encoder.set_bitrate(new_bps);
                }

                let nv12_frame = Nv12Frame {
                    width: video_cfg.width,
                    height: video_cfg.height,
                    data: std::mem::take(&mut nv12_scratch),
                };
                let pts_us = start.elapsed().as_micros() as u64;
                let pts_100ns = (pts_us as i64) * 10;
                let enc_res = encoder.encode(&nv12_frame, pts_100ns);
                nv12_scratch = nv12_frame.data;

                let pkt = match enc_res {
                    Ok(Some(p)) => p,
                    Ok(None) => continue,
                    Err(err) => {
                        error!(error = %err, "host encode failed");
                        continue;
                    }
                };

                let out = EncodedOutPacket {
                    frame_id,
                    pts_us,
                    is_keyframe: pkt.is_keyframe,
                    data: pkt.data,
                };
                frame_id = frame_id.wrapping_add(1);

                if pkt_tx.try_send(out).is_err() {
                    enc_force_idr.store(true, Ordering::Release);
                }
            }
        })
        .context("spawn host encoder thread")?;

    let enc_label = init_rx
        .recv()
        .context("host encoder thread terminated during init")??;
    info!(encoder = %enc_label, "Host encoder ready");
    if let Some(out) = encoder_label_out {
        if let Ok(mut g) = out.lock() {
            *g = enc_label;
        }
    }

    let ctrl_transport = transport.clone();
    let ctrl_active = Arc::clone(&session_active);
    let ctrl_running = Arc::clone(&running);
    let ctrl_force_idr = Arc::clone(&force_idr);
    let ctrl_pending_bitrate = Arc::clone(&pending_bitrate);
    let kill_reason = Arc::new(Mutex::new("host session ended".to_string()));
    let ctrl_kill_reason = Arc::clone(&kill_reason);

    let ctrl_task = tokio::spawn(async move {
        let mut injector = InputInjector::new(
            PlatformInputBackend::new(monitor_rect),
            permissions,
            DEADMAN_TIMEOUT,
        );
        let mut deadman_tick = tokio::time::interval(Duration::from_millis(50));
        let host_max_bitrate = video_cfg
            .bitrate_bps
            .clamp(VIDEO_MIN_BITRATE_BPS, VIDEO_MAX_BITRATE_BPS);

        while ctrl_active.load(Ordering::Acquire) && ctrl_running.load(Ordering::Acquire) {
            tokio::select! {
                res = ctrl_transport.recv_control() => {
                    match res {
                        Ok(ControlMsg::Input(ev)) => {
                            if let Err(err) = injector.handle_event(ev, Instant::now()) {
                                warn!(error = %err, "Win32 input injection error");
                            }
                        }
                        Ok(ControlMsg::KeyframeRequest) => {
                            ctrl_force_idr.store(true, Ordering::Release);
                        }
                        Ok(ControlMsg::BitrateHint(requested_bps)) => {
                            let clamped = requested_bps.clamp(VIDEO_MIN_BITRATE_BPS, host_max_bitrate);
                            ctrl_pending_bitrate.store(clamped, Ordering::Release);
                        }
                        Ok(ControlMsg::Ping(ts)) => {
                            injector.touch_peer_alive(Instant::now());
                            if ctrl_transport.send_control(&ControlMsg::Pong(ts)).await.is_err() {
                                break;
                            }
                        }
                        Ok(ControlMsg::Disconnect { reason }) => {
                            info!(reason = %reason, "Client disconnected");
                            break;
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                res = recv_perm_opt(&mut perm_rx) => {
                    if let Some(new_perms) = res {
                        injector.set_permissions(new_perms);
                        let _ = ctrl_transport
                            .send_control(&ControlMsg::PermissionsUpdate(new_perms))
                            .await;
                        info!(perms = new_perms.short_label(), "Updated peer permissions");
                    } else {
                        perm_rx = None;
                    }
                }
                _ = deadman_tick.tick() => {
                    injector.check_deadman(Instant::now());
                    if let Some(guard) = &emergency_guard {
                        if guard.take_triggered() {
                            warn!("Emergency kill-switch activated! Disconnecting peer and releasing inputs.");
                            injector.release_all();
                            if let Ok(mut g) = ctrl_kill_reason.lock() {
                                *g = "Emergency kill-switch (Ctrl+Alt+Shift+Esc)".to_string();
                            }
                            break;
                        }
                    }
                }
            }
        }
        injector.release_all();
        ctrl_active.store(false, Ordering::Release);
    });

    let (audio_tx, mut audio_rx) = mpsc::channel::<EncodedAudioOut>(16);
    let audio_thread = match audio_source {
        HostAudioSource::Disabled => None,
        source => {
            let aud_active = Arc::clone(&session_active);
            let aud_running = Arc::clone(&running);
            let aud_tx = audio_tx.clone();
            Some(
                thread::Builder::new()
                    .name("oxideplay-host-audio".to_string())
                    .spawn(move || {
                        run_host_audio_thread(audio_cfg, source, aud_active, aud_running, aud_tx);
                    })
                    .context("spawn host audio thread")?,
            )
        }
    };
    drop(audio_tx);

    let audio_send_transport = transport.clone();
    let audio_send_active = Arc::clone(&session_active);
    let audio_send_running = Arc::clone(&running);
    let audio_send_task = tokio::spawn(async move {
        while audio_send_active.load(Ordering::Acquire)
            && audio_send_running.load(Ordering::Acquire)
        {
            let Some(pkt) = audio_rx.recv().await else {
                break;
            };
            if let Err(err) = audio_send_transport.send_audio_packet(&pkt.header, &pkt.data) {
                warn!(error = %err, "Failed sending audio datagram");
                break;
            }
        }
    });

    while session_active.load(Ordering::Acquire) && running.load(Ordering::Acquire) {
        let Some(pkt) = pkt_rx.recv().await else {
            break;
        };
        if let Err(err) = transport
            .send_video_frame_paced(pkt.frame_id, pkt.pts_us, pkt.is_keyframe, &pkt.data)
            .await
        {
            warn!(error = %err, "Failed sending video datagram");
            break;
        }
    }

    session_active.store(false, Ordering::Release);
    let reason = kill_reason
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "host session ended".to_string());
    let _ = transport
        .send_control(&ControlMsg::Disconnect {
            reason: reason.clone(),
        })
        .await;
    transport.close(&reason);
    let _ = ctrl_task.await;
    let _ = audio_send_task.await;
    if let Some(t) = audio_thread {
        let _ = t.join();
    }
    let _ = enc_thread.join();
    Ok(())
}

fn run_host_audio_thread(
    audio_cfg: AudioConfig,
    source: HostAudioSource,
    active: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    audio_tx: mpsc::Sender<EncodedAudioOut>,
) {
    let mut encoder = match OpusAudioEncoder::new(audio_cfg) {
        Ok(e) => e,
        Err(err) => {
            warn!(error = %err, "Failed initializing Opus audio encoder; continuing video-only");
            return;
        }
    };

    let mut seq = 1u32;
    let start = Instant::now();
    let frame_samples = audio_cfg.frame_samples_per_channel();

    match source {
        HostAudioSource::Disabled => {}
        HostAudioSource::WasapiLoopback => {
            let (pcm_tx, pcm_rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(16);
            let capturer = match WasapiLoopbackCapturer::start(audio_cfg, pcm_tx) {
                Ok(c) => {
                    info!(
                        device = %c.device_name(),
                        src_rate = c.src_sample_rate(),
                        src_channels = c.src_channels(),
                        "WASAPI loopback audio capture active"
                    );
                    c
                }
                Err(err) => {
                    warn!(error = %err, "WASAPI loopback capture unavailable; continuing video-only");
                    return;
                }
            };

            while active.load(Ordering::Acquire) && running.load(Ordering::Acquire) {
                match pcm_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(pcm) => {
                        encode_and_queue_audio(
                            &mut encoder,
                            audio_cfg,
                            frame_samples,
                            &pcm,
                            &mut seq,
                            start.elapsed().as_micros() as u64,
                            &audio_tx,
                        );
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            drop(capturer);
        }
        HostAudioSource::SyntheticSine => {
            let frame_dur = Duration::from_millis(u64::from(audio_cfg.frame_ms.max(1)));
            let mut next_tick = Instant::now();
            let mut phase_l = 0.0f32;
            let mut phase_r = 0.0f32;

            while active.load(Ordering::Acquire) && running.load(Ordering::Acquire) {
                let pcm = generate_sine_frame(
                    440.0,
                    554.37,
                    audio_cfg.sample_rate,
                    frame_samples,
                    &mut phase_l,
                    &mut phase_r,
                );
                encode_and_queue_audio(
                    &mut encoder,
                    audio_cfg,
                    frame_samples,
                    &pcm,
                    &mut seq,
                    start.elapsed().as_micros() as u64,
                    &audio_tx,
                );
                next_tick += frame_dur;
                if let Some(sleep_dur) = next_tick.checked_duration_since(Instant::now()) {
                    thread::sleep(sleep_dur);
                } else {
                    next_tick = Instant::now();
                }
            }
        }
    }
}

fn encode_and_queue_audio(
    encoder: &mut OpusAudioEncoder,
    audio_cfg: AudioConfig,
    frame_samples: usize,
    pcm: &[f32],
    seq: &mut u32,
    pts_us: u64,
    audio_tx: &mpsc::Sender<EncodedAudioOut>,
) {
    match encoder.encode(pcm) {
        Ok(data) => {
            let out = EncodedAudioOut {
                header: AudioPacketHeader {
                    seq: *seq,
                    pts_us,
                    codec: AudioCodec::Opus,
                    channels: audio_cfg.channels as u8,
                    frame_samples: frame_samples as u16,
                },
                data,
            };
            *seq = seq.wrapping_add(1);
            let _ = audio_tx.try_send(out);
        }
        Err(err) => {
            warn!(error = %err, "Opus encode error");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_client_session(
    video_cfg: VideoConfig,
    audio_cfg: AudioConfig,
    headless: bool,
    abr_enabled: bool,
    sim_loss_percent: f32,
    transport: PeerTransport,
    render_mailbox: FrameMailbox<Nv12Frame>,
    telemetry: Arc<Mutex<WindowTelemetry>>,
    running: Arc<AtomicBool>,
    input_rx: Option<mpsc::Receiver<InputEvent>>,
    mut action_rx: Option<mpsc::Receiver<StreamAction>>,
) -> ClientSummary {
    let (frame_tx, mut frame_rx) = mpsc::channel::<ReassembledFrame>(8);
    let (dec_init_tx, dec_init_rx) = std::sync::mpsc::channel::<Result<(String, bool)>>();
    let (dec_summary_tx, dec_summary_rx) = std::sync::mpsc::channel::<StatsSnapshot>();

    let dec_running = Arc::clone(&running);
    let dec_render_mb = render_mailbox.clone();
    let dec_telemetry = Arc::clone(&telemetry);

    // Dedicated COM thread for Media Foundation decoder.
    let dec_thread = thread::Builder::new()
        .name("oxideplay-client-dec".to_string())
        .spawn(move || {
            let mut decoder =
                match PlatformH264Decoder::new(video_cfg.width, video_cfg.height, video_cfg.fps) {
                Ok(d) => d,
                Err(err) => {
                    let _ = dec_init_tx.send(Err(err.into()));
                    return;
                }
            };
            let info = decoder.info().clone();
            let _ = dec_init_tx.send(Ok((info.name.clone(), info.is_hardware)));

            let mut stats = PipelineStats::new((video_cfg.fps as usize * 5).max(120));
            while let Some(frame) = frame_rx.blocking_recv() {
                if !dec_running.load(Ordering::Acquire) {
                    break;
                }
                let encoded_bytes = frame.data.len();
                let is_keyframe = frame.is_keyframe;
                let pts_100ns = (frame.pts_us as i64) * 10;
                match decoder.decode(&frame.data, pts_100ns) {
                    Ok(Some(decoded)) => {
                        let decode_ms = decoded.decode_time.as_secs_f32() * 1000.0;
                        if !headless {
                            dec_render_mb.push(decoded.nv12);
                        }
                        stats.record(StageTimings {
                            capture_ms: 0.0,
                            color_ms: 0.0,
                            encode_ms: 0.0,
                            decode_ms,
                            total_ms: decode_ms,
                            encoded_bytes,
                            is_keyframe,
                        });
                        stats.set_dropped(0, dec_render_mb.dropped_count());
                        let snap = stats.snapshot();
                        if let Ok(mut g) = dec_telemetry.lock() {
                            g.stats = snap;
                            g.codec_label = info.name.clone();
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        error!(error = %err, "client H.264 decode failed");
                    }
                }
            }
            let _ = dec_summary_tx.send(stats.snapshot());
        })
        .expect("spawn decoder thread");

    let (decoder_name, decoder_hw) = match dec_init_rx.recv() {
        Ok(Ok(meta)) => meta,
        Ok(Err(err)) => {
            error!(error = %err, "Client decoder initialization failed");
            running.store(false, Ordering::Release);
            drop(frame_tx);
            let _ = dec_thread.join();
            return ClientSummary::default();
        }
        Err(_) => {
            running.store(false, Ordering::Release);
            drop(frame_tx);
            let _ = dec_thread.join();
            return ClientSummary::default();
        }
    };

    // Request an immediate keyframe on stream start.
    let _ = transport.send_control(&ControlMsg::KeyframeRequest).await;

    let session_start = Instant::now();
    let rtt_acc = Arc::new(Mutex::new(RttAccumulator::default()));

    let jitter = Arc::new(Mutex::new(AudioJitterBuffer::new(JitterConfig::default())));
    let audio_active = Arc::new(AtomicBool::new(audio_cfg.enabled));
    let mut player_guard: Option<AudioPlayerHandle> = None;
    let mut headless_audio_thread: Option<thread::JoinHandle<()>> = None;

    if audio_cfg.enabled {
        if !headless {
            match AudioPlayerHandle::start(audio_cfg, Arc::clone(&jitter)) {
                Ok(handle) => {
                    info!(
                        device = %handle.info().device_name,
                        rate = handle.info().sample_rate,
                        channels = handle.info().channels,
                        "Client audio playback active"
                    );
                    player_guard = Some(handle);
                }
                Err(err) => {
                    warn!(error = %err, "Client audio output unavailable; continuing video-only");
                }
            }
        } else {
            let bench_jitter = Arc::clone(&jitter);
            let bench_running = Arc::clone(&running);
            let bench_active = Arc::clone(&audio_active);
            headless_audio_thread = thread::Builder::new()
                .name("oxideplay-audio-bench".to_string())
                .spawn(move || {
                    run_headless_audio_consumer(audio_cfg, bench_jitter, bench_active, bench_running);
                })
                .ok();
        }
    }

    let ping_transport = transport.clone();
    let ping_running = Arc::clone(&running);
    let ping_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(CLIENT_KEEPALIVE_INTERVAL);
        while ping_running.load(Ordering::Acquire) {
            tick.tick().await;
            let ts = session_start.elapsed().as_micros() as u64;
            if ping_transport.send_control(&ControlMsg::Ping(ts)).await.is_err() {
                break;
            }
        }
    });

    let input_task = input_rx.map(|mut rx| {
        let in_transport = transport.clone();
        let in_running = Arc::clone(&running);
        tokio::spawn(async move {
            let mut pending: Option<InputEvent> = None;
            while in_running.load(Ordering::Acquire) {
                let Some(ev) = recv_coalesced_input_event(&mut rx, &mut pending).await else {
                    break;
                };
                if in_transport.send_control(&ControlMsg::Input(ev)).await.is_err() {
                    break;
                }
            }
        })
    });

    let ctrl_rx_transport = transport.clone();
    let ctrl_rx_running = Arc::clone(&running);
    let ctrl_rtt_acc = Arc::clone(&rtt_acc);
    let ctrl_telemetry = Arc::clone(&telemetry);
    let ctrl_task = tokio::spawn(async move {
        while ctrl_rx_running.load(Ordering::Acquire) {
            match ctrl_rx_transport.recv_control().await {
                Ok(ControlMsg::Pong(sent_us)) => {
                    let now_us = session_start.elapsed().as_micros() as u64;
                    let rtt_ms = now_us.saturating_sub(sent_us) as f32 / 1000.0;
                    if let Ok(mut acc) = ctrl_rtt_acc.lock() {
                        acc.record(rtt_ms);
                    }
                    if let Ok(mut tel) = ctrl_telemetry.lock() {
                        tel.rtt_ms = Some(rtt_ms);
                    }
                }
                Ok(ControlMsg::PermissionsUpdate(perms)) => {
                    info!(perms = perms.short_label(), "Host updated permissions");
                    if let Ok(mut tel) = ctrl_telemetry.lock() {
                        tel.permissions = perms;
                    }
                }
                Ok(ControlMsg::Disconnect { reason }) => {
                    info!(reason = %reason, "Host closed connection");
                    ctrl_rx_running.store(false, Ordering::Release);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    let mut reassembler = FrameReassembler::new();
    let mut impairment = NetImpairment::new(ImpairmentConfig::loss_only(sim_loss_percent, 0x5EED_7777));
    let mut stale_tick = tokio::time::interval(Duration::from_millis(50));
    let mut abr_tick = tokio::time::interval(Duration::from_secs(1));
    let mut abr = abr_enabled.then(|| AbrController::new(AbrConfig::for_target(video_cfg.bitrate_bps)));
    let mut last_abr_dropped = 0u64;
    let mut last_abr_pli = 0u64;
    let mut last_abr_underruns = 0u64;
    let mut audio_bytes_rx: usize = 0;

    while running.load(Ordering::Acquire) {
        tokio::select! {
            res = transport.recv_datagram() => {
                match res {
                    Ok(IncomingDatagram::Video(dgram)) => {
                        if impairment.should_drop() {
                            continue;
                        }
                        match reassembler.push_datagram(&dgram, Instant::now()) {
                            Ok(outcome) => {
                                if outcome.request_keyframe {
                                    let _ = transport.send_control(&ControlMsg::KeyframeRequest).await;
                                }
                                if let Some(frame) = outcome.completed {
                                    if frame_tx.try_send(frame).is_err() {
                                        let _ = transport.send_control(&ControlMsg::KeyframeRequest).await;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "Invalid video datagram");
                            }
                        }
                    }
                    Ok(IncomingDatagram::Audio(dgram)) => {
                        if impairment.should_drop() {
                            continue;
                        }
                        if audio_cfg.enabled {
                            match AudioPacketHeader::from_bytes(&dgram) {
                                Ok(hdr) => {
                                    let payload = &dgram[AUDIO_PACKET_HEADER_SIZE..];
                                    audio_bytes_rx = audio_bytes_rx.saturating_add(dgram.len());
                                    if let Ok(mut jb) = jitter.lock() {
                                        jb.push(hdr.seq, payload);
                                    }
                                }
                                Err(err) => {
                                    warn!(error = %err, "Invalid audio datagram");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if running.load(Ordering::Acquire) {
                            info!(error = %err, "Datagram stream closed");
                        }
                        break;
                    }
                }
            }
            _ = stale_tick.tick() => {
                if reassembler.poll_timeout(Instant::now()) {
                    let _ = transport.send_control(&ControlMsg::KeyframeRequest).await;
                }
            }
            act = recv_action_opt(&mut action_rx) => {
                match act {
                    Some(StreamAction::ForceKeyframe) => {
                        let _ = transport.send_control(&ControlMsg::KeyframeRequest).await;
                    }
                    None => action_rx = None,
                }
            }
            _ = abr_tick.tick(), if abr.is_some() => {
                if let Some(ref mut controller) = abr {
                    let rstats = reassembler.stats();
                    let cur_underruns = jitter.lock().map(|jb| jb.stats().underruns).unwrap_or(last_abr_underruns);
                    let rtt_ms = rtt_acc.lock().ok().and_then(|a| a.last_rtt_ms);

                    let dropped_delta = rstats.dropped_frames.saturating_sub(last_abr_dropped);
                    let pli_delta = rstats.pli_requests.saturating_sub(last_abr_pli);
                    let underruns_delta = cur_underruns.saturating_sub(last_abr_underruns);

                    last_abr_dropped = rstats.dropped_frames;
                    last_abr_pli = rstats.pli_requests;
                    last_abr_underruns = cur_underruns;

                    if let Some(new_bps) = controller.observe(NetworkSample {
                        now: Instant::now(),
                        rtt_ms,
                        dropped_frames_delta: dropped_delta,
                        pli_requests_delta: pli_delta,
                        audio_underruns_delta: underruns_delta,
                    }) {
                        info!(
                            bitrate_bps = new_bps,
                            dropped_delta,
                            pli_delta,
                            rtt_ms = ?rtt_ms,
                            "ABR adjusting stream bitrate"
                        );
                        let _ = transport.send_control(&ControlMsg::BitrateHint(new_bps)).await;
                    }
                }
            }
        }

        if let Ok(mut tel) = telemetry.lock() {
            tel.pli_requests = reassembler.stats().pli_requests;
            tel.video_width = video_cfg.width;
            tel.video_height = video_cfg.height;
            tel.audio_enabled = audio_cfg.enabled;
            let elapsed_now = session_start.elapsed().as_secs_f32().max(0.1);
            tel.audio_bitrate_kbps = (audio_bytes_rx as f32 * 8.0) / elapsed_now / 1000.0;
            if let Ok(jb) = jitter.lock() {
                let st = jb.stats();
                tel.audio_underruns = st.underruns;
                tel.audio_plc = st.concealed_frames;
            }
            if let Some(ref controller) = abr {
                let st = controller.stats();
                tel.abr_target_bps = Some(st.current_bitrate_bps);
                tel.abr_decreases = st.decreases;
                tel.abr_increases = st.increases;
            }
        }
    }

    audio_active.store(false, Ordering::Release);
    drop(player_guard);
    if let Some(t) = headless_audio_thread {
        let _ = t.join();
    }

    ping_task.abort();
    ctrl_task.abort();
    if let Some(t) = input_task {
        t.abort();
        let _ = t.await;
    }
    let _ = ping_task.await;
    let _ = ctrl_task.await;
    drop(frame_tx);
    let _ = dec_thread.join();

    let stats = dec_summary_rx.try_recv().unwrap_or_default();
    let rtt_snapshot = rtt_acc.lock().map(|a| *a).unwrap_or_default();
    let elapsed_secs = session_start.elapsed().as_secs_f32().max(0.001);
    let audio_stats = jitter.lock().map(|jb| jb.stats()).unwrap_or_default();
    let audio_bitrate_kbps = (audio_bytes_rx as f32 * 8.0) / elapsed_secs / 1000.0;

    ClientSummary {
        decoder_name,
        decoder_hw,
        stats,
        reassembly: reassembler.stats(),
        audio: AudioSummary {
            enabled: audio_cfg.enabled,
            bitrate_kbps: audio_bitrate_kbps,
            stats: audio_stats,
        },
        abr: abr.map(|c| c.stats()),
        avg_rtt_ms: rtt_snapshot.avg_ms(),
        last_rtt_ms: rtt_snapshot.last_rtt_ms,
        sim_dropped_datagrams: impairment.dropped_count(),
    }
}

fn run_headless_audio_consumer(
    audio_cfg: AudioConfig,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    active: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
) {
    let mut decoder = match OpusAudioDecoder::new(audio_cfg) {
        Ok(d) => d,
        Err(err) => {
            warn!(error = %err, "Failed initializing benchmark Opus decoder");
            return;
        }
    };
    let mut pcm = vec![0.0f32; decoder.frame_floats()];
    let frame_dur = Duration::from_millis(u64::from(audio_cfg.frame_ms.max(1)));
    let mut next_tick = Instant::now() + frame_dur;

    while active.load(Ordering::Acquire) && running.load(Ordering::Acquire) {
        if let Some(sleep_dur) = next_tick.checked_duration_since(Instant::now()) {
            thread::sleep(sleep_dur);
        } else {
            next_tick = Instant::now();
        }
        next_tick += frame_dur;

        let pop = match jitter.lock() {
            Ok(mut jb) => jb.pop(),
            Err(_) => JitterPop::Silence,
        };
        match pop {
            JitterPop::Packet(pkt) => {
                if let Err(err) = decoder.decode(&pkt, &mut pcm) {
                    warn!(error = %err, "Headless benchmark Opus decode failed");
                }
            }
            JitterPop::Conceal => {
                let _ = decoder.decode_plc(&mut pcm);
            }
            JitterPop::Silence => {}
        }
    }
}

async fn wait_until_stopped(running: &AtomicBool) {
    while running.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn print_client_summary(video_cfg: VideoConfig, summary: &ClientSummary) {
    println!("\n=== OxidePlay Client Benchmark ===");
    println!(
        "Decoder   : {} (hw/dxva={})",
        summary.decoder_name, summary.decoder_hw
    );
    println!("Stream    : {}x{} @ {} FPS", video_cfg.width, video_cfg.height, video_cfg.fps);
    println!(
        "Frames    : {} decoded ({} keyframes), dropped={}, pli_requests={}",
        summary.stats.frames_total,
        summary.stats.keyframes_total,
        summary.reassembly.dropped_frames,
        summary.reassembly.pli_requests
    );
    println!("Avg FPS   : {:.2}", summary.stats.fps);
    println!("Bitrate   : {:.2} Mbps", summary.stats.bitrate_kbps / 1000.0);
    if summary.audio.enabled {
        println!(
            "Audio     : {} rx, {} played, {:.1} kbps, plc={}, overflow_drop={}, underruns={}",
            summary.audio.stats.packets_received,
            summary.audio.stats.packets_played,
            summary.audio.bitrate_kbps,
            summary.audio.stats.concealed_frames,
            summary.audio.stats.dropped_overflow,
            summary.audio.stats.underruns
        );
    } else {
        println!("Audio     : Disabled");
    }
    if let Some(abr) = summary.abr {
        println!(
            "ABR       : target {:.0} kbps (down={}, up={})",
            abr.current_bitrate_bps as f64 / 1000.0,
            abr.decreases,
            abr.increases
        );
    }
    println!(
        "QUIC RTT  : avg {:.2} ms | last {:.2} ms",
        summary.avg_rtt_ms,
        summary.last_rtt_ms.unwrap_or(0.0)
    );
    println!(
        "Decode    : min {:.2} ms | avg {:.2} ms | p95 {:.2} ms",
        summary.stats.decode.min, summary.stats.decode.avg, summary.stats.decode.p95
    );
    println!("==================================\n");
}

async fn recv_perm_opt(
    rx: &mut Option<mpsc::UnboundedReceiver<InputPermissions>>,
) -> Option<InputPermissions> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_action_opt(rx: &mut Option<mpsc::Receiver<StreamAction>>) -> Option<StreamAction> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// Live GUI-observable lifecycle state of a background Host session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostGuiState {
    Starting,
    WaitingForPeer,
    PendingApproval {
        client_name: String,
    },
    Streaming {
        client_name: String,
        permissions: InputPermissions,
        encoder_label: String,
    },
    Error(String),
    Stopped,
}

/// Thread-safe snapshot rendered by the GUI Host tab.
#[derive(Debug, Clone)]
pub struct HostStatusSnapshot {
    pub state: HostGuiState,
    pub pin: String,
    pub ticket: String,
    pub net_info: Option<TicketNetInfo>,
}

struct SharedApprovalGate {
    decision: Mutex<Option<Option<InputPermissions>>>,
    cv: Condvar,
}

impl SharedApprovalGate {
    fn new() -> Self {
        Self {
            decision: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn reset(&self) {
        if let Ok(mut g) = self.decision.lock() {
            *g = None;
        }
    }

    fn respond(&self, decision: Option<InputPermissions>) {
        if let Ok(mut g) = self.decision.lock() {
            *g = Some(decision);
            self.cv.notify_all();
        }
    }

    fn wait(&self, running: &AtomicBool) -> Option<InputPermissions> {
        let mut guard = self.decision.lock().ok()?;
        while running.load(Ordering::Acquire) {
            if let Some(choice) = guard.take() {
                return choice;
            }
            let (new_guard, _) = self.cv.wait_timeout(guard, Duration::from_millis(50)).ok()?;
            guard = new_guard;
        }
        None
    }
}

/// RAII handle driving a P2P Host session in the background for the desktop GUI.
pub struct HostControllerHandle {
    running: Arc<AtomicBool>,
    status: Arc<Mutex<HostStatusSnapshot>>,
    approval_gate: Arc<SharedApprovalGate>,
    perm_tx: Arc<Mutex<Option<mpsc::UnboundedSender<InputPermissions>>>>,
    active_session_flag: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl HostControllerHandle {
    /// Starts hosting in a background thread and immediately returns a live controller handle.
    pub fn start(opts: HostOptions) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let default_perms = if opts.view_only {
            InputPermissions::view_only()
        } else if opts.pad_only {
            pad_only_permissions()
        } else {
            InputPermissions::all()
        };
        let status = Arc::new(Mutex::new(HostStatusSnapshot {
            state: HostGuiState::Starting,
            pin: String::new(),
            ticket: String::new(),
            net_info: None,
        }));
        let approval_gate = Arc::new(SharedApprovalGate::new());
        let perm_tx = Arc::new(Mutex::new(None));
        let active_session_flag = Arc::new(Mutex::new(None));

        let w_running = Arc::clone(&running);
        let w_status = Arc::clone(&status);
        let w_gate = Arc::clone(&approval_gate);
        let w_perm_tx = Arc::clone(&perm_tx);
        let w_sess_flag = Arc::clone(&active_session_flag);

        let worker = thread::Builder::new()
            .name("oxideplay-gui-host".to_string())
            .spawn(move || {
                if let Err(err) = run_gui_host_worker(
                    opts,
                    default_perms,
                    Arc::clone(&w_running),
                    Arc::clone(&w_status),
                    w_gate,
                    w_perm_tx,
                    w_sess_flag,
                ) {
                    if w_running.load(Ordering::Acquire) {
                        if let Ok(mut st) = w_status.lock() {
                            st.state = HostGuiState::Error(err.to_string());
                        }
                    }
                } else if let Ok(mut st) = w_status.lock() {
                    st.state = HostGuiState::Stopped;
                }
            })
            .ok();

        Self {
            running,
            status,
            approval_gate,
            perm_tx,
            active_session_flag,
            worker,
        }
    }

    pub fn status(&self) -> HostStatusSnapshot {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(HostStatusSnapshot {
                state: HostGuiState::Stopped,
                pin: String::new(),
                ticket: String::new(),
                net_info: None,
            })
    }

    pub fn respond_approval(&self, decision: Option<InputPermissions>) {
        self.approval_gate.respond(decision);
    }

    pub fn update_permissions(&self, perms: InputPermissions) {
        if let Ok(guard) = self.perm_tx.lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.send(perms);
            }
        }
        if let Ok(mut st) = self.status.lock() {
            if let HostGuiState::Streaming {
                ref mut permissions,
                ..
            } = st.state
            {
                *permissions = perms;
            }
        }
    }

    pub fn kick_peer(&self) {
        if let Ok(guard) = self.active_session_flag.lock() {
            if let Some(ref flag) = *guard {
                flag.store(false, Ordering::Release);
            }
        }
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        self.approval_gate.respond(None);
        self.kick_peer();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for HostControllerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_gui_host_worker(
    opts: HostOptions,
    default_perms: InputPermissions,
    running: Arc<AtomicBool>,
    status: Arc<Mutex<HostStatusSnapshot>>,
    approval_gate: Arc<SharedApprovalGate>,
    perm_tx_slot: Arc<Mutex<Option<mpsc::UnboundedSender<InputPermissions>>>>,
    active_flag_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
) -> Result<()> {
    let pin = match opts.pin {
        Some(ref s) if !s.trim().is_empty() => parse_pin(s).context("parse PIN")?,
        _ => generate_pin(),
    };
    let monitor_rect = monitor_rect_by_index(opts.monitor);
    let capturer = ScreenCapturer::start(CaptureConfig {
        monitor_index: opts.monitor,
        target_fps: opts.fps,
        capture_cursor: true,
    })
    .context("start screen capture")?;

    let enc_w = (opts.width.unwrap_or(capturer.width()) & !1).max(2);
    let enc_h = (opts.height.unwrap_or(capturer.height()) & !1).max(2);
    let video_cfg = VideoConfig {
        width: enc_w,
        height: enc_h,
        fps: opts.fps,
        bitrate_bps: opts.bitrate,
        keyframe_interval_frames: opts.fps.saturating_mul(2).max(30),
    };
    let audio_cfg = build_audio_config(opts.audio_enabled, opts.audio_bitrate);
    let emergency_guard = Arc::new(
        EmergencyHotkeyGuard::start().context("start emergency kill-switch hotkey guard")?,
    );

    let net_cfg = build_net_config(opts.relay, opts.local_only);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create tokio runtime")?;

    let host = rt
        .block_on(HostEndpoint::bind(net_cfg))
        .context("bind host endpoint")?;
    let ticket = host.ticket().context("encode host ticket")?;
    let net_info = host.net_info();

    if let Ok(mut st) = status.lock() {
        st.pin = format_pin(&pin);
        st.ticket = ticket;
        st.net_info = Some(net_info);
        st.state = HostGuiState::WaitingForPeer;
    }

    let capture_mailbox = capturer.mailbox();
    let capture_recycler = capturer.recycler();

    rt.block_on(async {
        while running.load(Ordering::Acquire) {
            let _ = emergency_guard.take_triggered();
            approval_gate.reset();
            if let Ok(mut st) = status.lock() {
                st.state = HostGuiState::WaitingForPeer;
            }

            let approval = if opts.auto_accept {
                ApprovalPolicy::AutoAllow(default_perms)
            } else {
                let st_clone = Arc::clone(&status);
                let gate_clone = Arc::clone(&approval_gate);
                let run_clone = Arc::clone(&running);
                ApprovalPolicy::Prompt(Box::new(move |name| {
                    if let Ok(mut st) = st_clone.lock() {
                        st.state = HostGuiState::PendingApproval {
                            client_name: name.to_string(),
                        };
                    }
                    gate_clone.wait(&run_clone)
                }))
            };

            let session = tokio::select! {
                res = host.accept_peer(pin, video_cfg, audio_cfg, approval) => match res {
                    Ok(s) => s,
                    Err(err) => {
                        warn!(error = %err, "Peer handshake failed");
                        continue;
                    }
                },
                _ = wait_until_stopped(&running) => break,
            };

            let (ptx, prx) = mpsc::unbounded_channel::<InputPermissions>();
            let session_flag = Arc::new(AtomicBool::new(true));
            let enc_label_slot = Arc::new(Mutex::new("Аппаратный H.264".to_string()));
            if let Ok(mut g) = perm_tx_slot.lock() {
                *g = Some(ptx);
            }
            if let Ok(mut g) = active_flag_slot.lock() {
                *g = Some(Arc::clone(&session_flag));
            }
            if let Ok(mut st) = status.lock() {
                st.state = HostGuiState::Streaming {
                    client_name: session.client_name.clone(),
                    permissions: session.permissions,
                    encoder_label: "Инициализация...".to_string(),
                };
            }

            let status_watch = Arc::clone(&status);
            let enc_watch = Arc::clone(&enc_label_slot);
            let label_task = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let (Ok(lbl), Ok(mut st)) = (enc_watch.lock(), status_watch.lock()) {
                    if let HostGuiState::Streaming {
                        ref mut encoder_label,
                        ..
                    } = st.state
                    {
                        *encoder_label = lbl.clone();
                    }
                }
            });

            let audio_source = if session.audio_config.enabled {
                HostAudioSource::WasapiLoopback
            } else {
                HostAudioSource::Disabled
            };
            let _ = serve_host_session(
                video_cfg,
                session.audio_config,
                audio_source,
                monitor_rect,
                session.permissions,
                capture_mailbox.clone(),
                Some(capture_recycler.clone()),
                session.transport,
                Arc::clone(&running),
                Some(Arc::clone(&emergency_guard)),
                Some(enc_label_slot),
                Some(prx),
                Some(session_flag),
            )
            .await;

            label_task.abort();
            if let Ok(mut g) = perm_tx_slot.lock() {
                *g = None;
            }
            if let Ok(mut g) = active_flag_slot.lock() {
                *g = None;
            }
        }
    });

    running.store(false, Ordering::Release);
    capture_mailbox.close();
    capturer.stop();
    rt.block_on(host.close());
    Ok(())
}

/// Active GUI client stream embedded directly into the desktop window.
pub struct ActiveClientStream {
    pub video_width: u32,
    pub video_height: u32,
    pub render_mailbox: FrameMailbox<Nv12Frame>,
    pub telemetry: Arc<Mutex<WindowTelemetry>>,
    pub running: Arc<AtomicBool>,
    pub input_tx: mpsc::Sender<InputEvent>,
    pub action_tx: mpsc::Sender<StreamAction>,
    transport: PeerTransport,
    _gamepad_guard: Option<ClientGamepadReader>,
    net_thread: Option<thread::JoinHandle<()>>,
}

impl ActiveClientStream {
    /// Cleanly disconnects the active client stream and joins its background threads.
    pub fn disconnect(&mut self) {
        let _ = self.input_tx.try_send(InputEvent::ReleaseAll);
        self.running.store(false, Ordering::Release);
        self.transport.close("client disconnected");
        self.render_mailbox.close();
        self._gamepad_guard = None;
        if let Some(t) = self.net_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ActiveClientStream {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// Background asynchronous connector bridging the GUI Join tab into [`ActiveClientStream`].
pub struct ClientControllerHandle {
    result_rx: std::sync::mpsc::Receiver<Result<ActiveClientStream>>,
    cancel_flag: Arc<AtomicBool>,
    connect_thread: Option<thread::JoinHandle<()>>,
}

impl ClientControllerHandle {
    /// Begins connecting to `opts` in a background thread so the UI remains responsive.
    pub fn start(opts: ClientOptions) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Result<ActiveClientStream>>();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let w_cancel = Arc::clone(&cancel_flag);

        let connect_thread = thread::Builder::new()
            .name("oxideplay-gui-connect".to_string())
            .spawn(move || {
                let res = connect_client_for_gui(opts, w_cancel);
                let _ = tx.send(res);
            })
            .ok();

        Self {
            result_rx: rx,
            cancel_flag,
            connect_thread,
        }
    }

    /// Non-blocking poll for completion: `None` while still connecting.
    pub fn poll(&mut self) -> Option<Result<ActiveClientStream>> {
        match self.result_rx.try_recv() {
            Ok(res) => {
                if let Some(t) = self.connect_thread.take() {
                    let _ = t.join();
                }
                Some(res)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                if let Some(t) = self.connect_thread.take() {
                    let _ = t.join();
                }
                Some(Err(anyhow::anyhow!("connection thread terminated unexpectedly")))
            }
        }
    }

    pub fn cancel(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        if let Some(t) = self.connect_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for ClientControllerHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn connect_client_for_gui(
    opts: ClientOptions,
    cancel_flag: Arc<AtomicBool>,
) -> Result<ActiveClientStream> {
    let pin = parse_pin(&opts.pin).context("Неверный 6-значный PIN")?;
    let net_cfg = build_net_config(opts.relay, opts.local_only);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Ошибка создания сетевого потока")?;

    let client = rt
        .block_on(ClientEndpoint::bind_for_ticket(net_cfg, &opts.ticket))
        .context("Ошибка запуска сетевого узла")?;
    if cancel_flag.load(Ordering::Acquire) {
        rt.block_on(client.close());
        anyhow::bail!("Подключение отменено");
    }

    let session = rt.block_on(async {
        tokio::select! {
            res = client.connect(&opts.ticket, pin, opts.name) => res.context("Не удалось подключиться к хосту"),
            _ = async {
                while !cancel_flag.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            } => Err(anyhow::anyhow!("Подключение отменено")),
        }
    });
    let session = match session {
        Ok(s) => s,
        Err(err) => {
            rt.block_on(client.close());
            return Err(err);
        }
    };

    if cancel_flag.load(Ordering::Acquire) {
        session.transport.close("отменено");
        rt.block_on(client.close());
        anyhow::bail!("Подключение отменено");
    }

    let video_cfg = session.video_config;
    let audio_cfg = if opts.audio_enabled && session.audio_config.enabled {
        session.audio_config
    } else {
        AudioConfig::disabled()
    };
    let permissions = session.permissions;
    let render_mailbox: FrameMailbox<Nv12Frame> = FrameMailbox::new();
    let telemetry = Arc::new(Mutex::new(WindowTelemetry {
        mode_label: "P2P Клиент".to_string(),
        codec_label: "Подключение...".to_string(),
        stats: StatsSnapshot::default(),
        rtt_ms: Some(0.0),
        pli_requests: 0,
        permissions,
        video_width: video_cfg.width,
        video_height: video_cfg.height,
        audio_enabled: audio_cfg.enabled,
        audio_bitrate_kbps: 0.0,
        audio_underruns: 0,
        audio_plc: 0,
        abr_target_bps: opts.abr_enabled.then_some(video_cfg.bitrate_bps),
        abr_decreases: 0,
        abr_increases: 0,
    }));
    let running = Arc::new(AtomicBool::new(true));

    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);
    let (action_tx, action_rx) = mpsc::channel::<StreamAction>(16);
    let gamepad_guard = if opts.gamepad_enabled && permissions.allow_gamepad {
        match ClientGamepadReader::start(input_tx.clone()) {
            Ok(reader) => Some(reader),
            Err(err) => {
                warn!(error = %err, "Gamepad polling unavailable; continuing with KB/Mouse only");
                None
            }
        }
    } else {
        None
    };

    let transport = session.transport.clone();
    let net_transport = session.transport;
    let net_mb = render_mailbox.clone();
    let net_tel = Arc::clone(&telemetry);
    let net_run = Arc::clone(&running);
    let abr_enabled = opts.abr_enabled;

    let net_thread = thread::Builder::new()
        .name("oxideplay-gui-client-net".to_string())
        .spawn(move || {
            let _ = rt.block_on(run_client_session(
                video_cfg,
                audio_cfg,
                false,
                abr_enabled,
                0.0,
                net_transport,
                net_mb,
                net_tel,
                net_run,
                Some(input_rx),
                Some(action_rx),
            ));
            rt.block_on(client.close());
        })
        .context("spawn client network thread")?;

    Ok(ActiveClientStream {
        video_width: video_cfg.width,
        video_height: video_cfg.height,
        render_mailbox,
        telemetry,
        running,
        input_tx,
        action_tx,
        transport,
        _gamepad_guard: gamepad_guard,
        net_thread: Some(net_thread),
    })
}

async fn recv_coalesced_input_event(
    rx: &mut mpsc::Receiver<InputEvent>,
    pending: &mut Option<InputEvent>,
) -> Option<InputEvent> {
    let first = match pending.take() {
        Some(ev) => ev,
        None => rx.recv().await?,
    };

    match first {
        InputEvent::MouseMoveAbsolute { mut x_norm, mut y_norm } => {
            while let Ok(next) = rx.try_recv() {
                match next {
                    InputEvent::MouseMoveAbsolute {
                        x_norm: nx,
                        y_norm: ny,
                    } => {
                        x_norm = nx;
                        y_norm = ny;
                    }
                    other => {
                        *pending = Some(other);
                        break;
                    }
                }
            }
            Some(InputEvent::MouseMoveAbsolute { x_norm, y_norm })
        }
        InputEvent::MouseMoveRelative { mut dx, mut dy } => {
            while let Ok(next) = rx.try_recv() {
                match next {
                    InputEvent::MouseMoveRelative { dx: ndx, dy: ndy } => {
                        dx = dx.saturating_add(ndx);
                        dy = dy.saturating_add(ndy);
                    }
                    other => {
                        *pending = Some(other);
                        break;
                    }
                }
            }
            Some(InputEvent::MouseMoveRelative { dx, dy })
        }
        other => Some(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideplay_proto::MouseButton;

    #[tokio::test]
    async fn coalesce_input_events_collapses_moves_preserving_clicks() {
        let (tx, mut rx) = mpsc::channel(16);
        tx.send(InputEvent::MouseMoveAbsolute { x_norm: 100, y_norm: 100 })
            .await
            .unwrap();
        tx.send(InputEvent::MouseMoveAbsolute { x_norm: 200, y_norm: 250 })
            .await
            .unwrap();
        tx.send(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        })
        .await
        .unwrap();
        tx.send(InputEvent::MouseMoveRelative { dx: 10, dy: -5 })
            .await
            .unwrap();
        tx.send(InputEvent::MouseMoveRelative { dx: 15, dy: 20 })
            .await
            .unwrap();

        let mut pending = None;
        assert_eq!(
            recv_coalesced_input_event(&mut rx, &mut pending).await,
            Some(InputEvent::MouseMoveAbsolute {
                x_norm: 200,
                y_norm: 250
            })
        );
        assert_eq!(
            recv_coalesced_input_event(&mut rx, &mut pending).await,
            Some(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true
            })
        );
        assert_eq!(
            recv_coalesced_input_event(&mut rx, &mut pending).await,
            Some(InputEvent::MouseMoveRelative { dx: 25, dy: 15 })
        );
    }
}
