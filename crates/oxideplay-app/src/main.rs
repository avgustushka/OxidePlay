//! OxidePlay — P2P Game Streaming Desktop GUI & CLI Entrypoint.

mod gui_app;
mod renderer;
mod scancode;
mod session;
mod theme;
mod ui;

use crate::renderer::{RenderOptions, WindowTelemetry};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use oxideplay_capture::{
    BufferRecycler, CaptureConfig, CapturedFrame, FrameMailbox, ScreenCapturer,
};
use oxideplay_codec::color::bgra_to_nv12;
use oxideplay_codec::{MfH264Decoder, MfH264Encoder, Nv12Frame, VideoDecoder, VideoEncoder};
use oxideplay_proto::{InputPermissions, PipelineStats, StageTimings, StatsSnapshot, VideoConfig};
use session::{ClientOptions, HostOptions, P2pBenchmarkOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info};

#[derive(Debug, Parser)]
#[command(
    name = "oxideplay",
    version,
    about = "OxidePlay — Native Rust P2P Low-Latency Game Streaming"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Launch the dark-mode desktop Launcher & Stream window (default when run with no arguments).
    Gui {
        /// Prefer low-power iGPU + VSync Fifo mode (ideal for weak/fanless laptops).
        #[arg(long, default_value_t = false)]
        low_power: bool,
    },
    /// Stage 1 local capture -> HW H.264 encode -> decode -> wgpu display loopback.
    Loopback {
        /// Run headless benchmark for N seconds and print telemetry.
        #[arg(long)]
        benchmark: Option<u64>,
        /// Target capture & encode frame rate.
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Target H.264 bitrate in bits per second.
        #[arg(long, default_value_t = 12_000_000)]
        bitrate: u32,
        /// Optional target encode width (must be even; defaults to monitor width).
        #[arg(long)]
        width: Option<u32>,
        /// Optional target encode height (must be even; defaults to monitor height).
        #[arg(long)]
        height: Option<u32>,
        /// Monitor index to capture (0 = primary).
        #[arg(long, default_value_t = 0)]
        monitor: usize,
        /// Prefer low-power iGPU + VSync Fifo mode.
        #[arg(long, default_value_t = false)]
        low_power: bool,
    },
    /// Host a P2P stream and print the shareable Room Ticket and 6-digit PIN.
    Host {
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 8_000_000)]
        bitrate: u32,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long, default_value_t = 0)]
        monitor: usize,
        /// Optional 6-digit PIN (randomly generated if omitted).
        #[arg(long)]
        pin: Option<String>,
        /// Optional custom iroh relay server URL.
        #[arg(long)]
        relay: Option<String>,
        /// Disable public relays and use local/direct IP addresses only.
        #[arg(long, default_value_t = false)]
        local_only: bool,
        /// Restrict incoming peers to view-only (disable keyboard/mouse/gamepad injection).
        #[arg(long, default_value_t = false)]
        view_only: bool,
        /// Grant only virtual gamepad access to incoming peers (disable keyboard/mouse).
        #[arg(long, default_value_t = false)]
        pad_only: bool,
        /// Skip interactive host confirmation prompt when a peer enters a valid PIN.
        #[arg(long, default_value_t = false)]
        auto_accept: bool,
        /// Disable system audio capture and streaming.
        #[arg(long, default_value_t = false)]
        no_audio: bool,
        /// Target Opus audio bitrate in bits per second (24000..=256000).
        #[arg(long, default_value_t = 96_000)]
        audio_bitrate: u32,
    },
    /// Connect to a host using a Room Ticket and 6-digit PIN.
    Client {
        #[arg(long)]
        ticket: String,
        #[arg(long)]
        pin: String,
        #[arg(long, default_value = "OxideClient")]
        name: String,
        #[arg(long)]
        relay: Option<String>,
        #[arg(long, default_value_t = false)]
        local_only: bool,
        /// Run headless client benchmark for N seconds instead of opening a window.
        #[arg(long)]
        benchmark: Option<u64>,
        /// Disable audio playback on client.
        #[arg(long, default_value_t = false)]
        no_audio: bool,
        /// Disable physical gamepad polling and forwarding.
        #[arg(long, default_value_t = false)]
        no_gamepad: bool,
        /// Disable Adaptive Bitrate (ABR) telemetry hints.
        #[arg(long, default_value_t = false)]
        no_abr: bool,
        /// Prefer low-power iGPU + VSync Fifo mode for weak client laptops.
        #[arg(long, default_value_t = false)]
        low_power: bool,
    },
    /// Run a live end-to-end Host + Client P2P QUIC benchmark on localhost.
    P2pBenchmark {
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 8_000_000)]
        bitrate: u32,
        #[arg(long, default_value_t = 1280)]
        width: u32,
        #[arg(long, default_value_t = 720)]
        height: u32,
        #[arg(long, default_value_t = 0)]
        monitor: usize,
        /// Disable synthetic audio stream during benchmark.
        #[arg(long, default_value_t = false)]
        no_audio: bool,
        /// Simulated packet loss percentage (0.0..=50.0) for network stress testing.
        #[arg(long, default_value_t = 0.0)]
        sim_loss: f32,
    },
}

struct LoopbackMeta {
    encoder_name: String,
    encoder_hw: bool,
    encoder_async: bool,
    decoder_name: String,
    decoder_hw: bool,
    encode_width: u32,
    encode_height: u32,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command.unwrap_or(Commands::Gui { low_power: false }) {
        Commands::Gui { low_power } => gui_app::run_gui(RenderOptions { low_power }),
        Commands::Loopback {
            benchmark,
            fps,
            bitrate,
            width,
            height,
            monitor,
            low_power,
        } => run_loopback(benchmark, fps, bitrate, width, height, monitor, low_power),
        Commands::Host {
            fps,
            bitrate,
            width,
            height,
            monitor,
            pin,
            relay,
            local_only,
            view_only,
            pad_only,
            auto_accept,
            no_audio,
            audio_bitrate,
        } => session::run_host(HostOptions {
            fps,
            bitrate,
            width,
            height,
            monitor,
            pin,
            relay,
            local_only,
            view_only,
            pad_only,
            auto_accept,
            audio_enabled: !no_audio,
            audio_bitrate,
        }),
        Commands::Client {
            ticket,
            pin,
            name,
            relay,
            local_only,
            benchmark,
            no_audio,
            no_gamepad,
            no_abr,
            low_power,
        } => session::run_client(ClientOptions {
            ticket,
            pin,
            name,
            relay,
            local_only,
            benchmark,
            audio_enabled: !no_audio,
            gamepad_enabled: !no_gamepad,
            abr_enabled: !no_abr,
            low_power,
        }),
        Commands::P2pBenchmark {
            seconds,
            fps,
            bitrate,
            width,
            height,
            monitor,
            no_audio,
            sim_loss,
        } => session::run_p2p_benchmark(P2pBenchmarkOptions {
            seconds,
            fps,
            bitrate,
            width,
            height,
            monitor,
            audio_enabled: !no_audio,
            sim_loss_percent: sim_loss,
        }),
    }
}

fn run_loopback(
    benchmark: Option<u64>,
    fps: u32,
    bitrate: u32,
    width: Option<u32>,
    height: Option<u32>,
    monitor: usize,
    low_power: bool,
) -> Result<()> {
    let capturer = ScreenCapturer::start(CaptureConfig {
        monitor_index: monitor,
        target_fps: fps,
        capture_cursor: true,
    })
    .context("start screen capture")?;

    let src_w = capturer.width();
    let src_h = capturer.height();
    let enc_w = (width.unwrap_or(src_w) & !1).max(2);
    let enc_h = (height.unwrap_or(src_h) & !1).max(2);

    let video_cfg = VideoConfig {
        width: enc_w,
        height: enc_h,
        fps,
        bitrate_bps: bitrate,
        keyframe_interval_frames: fps.saturating_mul(2).max(30),
    };

    let capture_mailbox = capturer.mailbox();
    let capture_recycler = capturer.recycler();
    let render_mailbox: FrameMailbox<Nv12Frame> = FrameMailbox::new();
    let telemetry = Arc::new(Mutex::new(WindowTelemetry {
        mode_label: "Loopback".to_string(),
        codec_label: "Initializing...".to_string(),
        stats: StatsSnapshot::default(),
        rtt_ms: None,
        pli_requests: 0,
        permissions: InputPermissions::view_only(),
        video_width: enc_w,
        video_height: enc_h,
        ..Default::default()
    }));
    let running = Arc::new(AtomicBool::new(true));

    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<LoopbackMeta>>();

    let worker_capture_mb = capture_mailbox.clone();
    let worker_recycler = capture_recycler.clone();
    let worker_render_mb = render_mailbox.clone();
    let worker_telemetry = Arc::clone(&telemetry);
    let worker_running = Arc::clone(&running);
    let headless = benchmark.is_some();

    let codec_thread = thread::Builder::new()
        .name("oxideplay-codec".to_string())
        .spawn(move || {
            run_loopback_codec(
                video_cfg,
                headless,
                worker_capture_mb,
                worker_recycler,
                worker_render_mb,
                worker_telemetry,
                worker_running,
                init_tx,
            );
        })
        .context("spawn codec worker thread")?;

    let meta = init_rx
        .recv()
        .context("codec worker terminated during initialization")??;

    info!(
        encoder = %meta.encoder_name,
        enc_hw = meta.encoder_hw,
        enc_async = meta.encoder_async,
        decoder = %meta.decoder_name,
        dec_hw = meta.decoder_hw,
        resolution = %format!("{}x{}", meta.encode_width, meta.encode_height),
        "Stage 1 loopback pipeline active"
    );

    let app_res = if let Some(secs) = benchmark {
        run_loopback_benchmark(secs, &telemetry, &running, &meta)
    } else {
        renderer::run_window(
            meta.encode_width,
            meta.encode_height,
            RenderOptions { low_power },
            render_mailbox.clone(),
            Arc::clone(&telemetry),
            Arc::clone(&running),
            None,
            None,
        )
    };

    running.store(false, Ordering::Release);
    capture_mailbox.close();
    render_mailbox.close();
    capturer.stop();

    if let Err(err) = codec_thread.join() {
        error!(?err, "Codec worker thread panicked");
    }

    app_res
}

fn run_loopback_benchmark(
    seconds: u64,
    telemetry: &Arc<Mutex<WindowTelemetry>>,
    running: &Arc<AtomicBool>,
    meta: &LoopbackMeta,
) -> Result<()> {
    let duration = Duration::from_secs(seconds.max(1));
    info!(seconds = duration.as_secs(), "Running Stage 1 loopback benchmark...");
    let start = Instant::now();
    while start.elapsed() < duration && running.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(100));
    }
    running.store(false, Ordering::Release);

    let snap = telemetry.lock().expect("telemetry mutex").stats;
    println!("\n=== OxidePlay Stage 1 Benchmark ({}s) ===", duration.as_secs());
    println!(
        "Encoder : {} (hw={}, async={})",
        meta.encoder_name, meta.encoder_hw, meta.encoder_async
    );
    println!(
        "Decoder : {} (hw/dxva={})",
        meta.decoder_name, meta.decoder_hw
    );
    println!("Stream  : {}x{}", meta.encode_width, meta.encode_height);
    println!(
        "Frames  : {} total ({} keyframes), dropped_cap={}, dropped_ren={}",
        snap.frames_total,
        snap.keyframes_total,
        snap.dropped_capture_frames,
        snap.dropped_render_frames
    );
    println!("Avg FPS : {:.2}", snap.fps);
    println!("Bitrate : {:.2} Mbps", snap.bitrate_kbps / 1000.0);
    println!(
        "Capture : min {:.2} ms | avg {:.2} ms | p95 {:.2} ms",
        snap.capture.min, snap.capture.avg, snap.capture.p95
    );
    println!(
        "Color   : min {:.2} ms | avg {:.2} ms | p95 {:.2} ms",
        snap.color.min, snap.color.avg, snap.color.p95
    );
    println!(
        "Encode  : min {:.2} ms | avg {:.2} ms | p95 {:.2} ms",
        snap.encode.min, snap.encode.avg, snap.encode.p95
    );
    println!(
        "Decode  : min {:.2} ms | avg {:.2} ms | p95 {:.2} ms",
        snap.decode.min, snap.decode.avg, snap.decode.p95
    );
    println!(
        "Total   : min {:.2} ms | avg {:.2} ms | p95 {:.2} ms",
        snap.total.min, snap.total.avg, snap.total.p95
    );
    println!("==========================================\n");

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_loopback_codec(
    video_cfg: VideoConfig,
    headless: bool,
    capture_mailbox: FrameMailbox<CapturedFrame>,
    capture_recycler: BufferRecycler,
    render_mailbox: FrameMailbox<Nv12Frame>,
    telemetry: Arc<Mutex<WindowTelemetry>>,
    running: Arc<AtomicBool>,
    init_tx: std::sync::mpsc::Sender<Result<LoopbackMeta>>,
) {
    let mut encoder = match MfH264Encoder::new(video_cfg) {
        Ok(enc) => enc,
        Err(err) => {
            let _ = init_tx.send(Err(err.into()));
            return;
        }
    };
    let mut decoder = match MfH264Decoder::new(video_cfg.width, video_cfg.height, video_cfg.fps) {
        Ok(dec) => dec,
        Err(err) => {
            let _ = init_tx.send(Err(err.into()));
            return;
        }
    };

    let encoder_name = encoder.info().name.clone();
    let meta = LoopbackMeta {
        encoder_name: encoder_name.clone(),
        encoder_hw: encoder.info().is_hardware,
        encoder_async: encoder.info().is_async,
        decoder_name: decoder.info().name.clone(),
        decoder_hw: decoder.info().is_hardware,
        encode_width: video_cfg.width,
        encode_height: video_cfg.height,
    };
    if init_tx.send(Ok(meta)).is_err() {
        return;
    }

    let window_size = (video_cfg.fps as usize * 5).max(120);
    let mut stats = PipelineStats::new(window_size);
    let mut nv12_scratch = Vec::new();
    let stream_start = Instant::now();

    while running.load(Ordering::Acquire) {
        let Some(captured) = capture_mailbox.recv_timeout(Duration::from_millis(50)) else {
            continue;
        };

        let capture_ms = captured.captured_at.elapsed().as_secs_f32() * 1000.0;
        let color_start = Instant::now();
        let color_res = bgra_to_nv12(
            &captured.bgra,
            captured.width,
            captured.height,
            captured.stride,
            video_cfg.width,
            video_cfg.height,
            &mut nv12_scratch,
        );
        capture_recycler.recycle(captured.bgra);
        if let Err(err) = color_res {
            error!(error = %err, "bgra_to_nv12 failed");
            continue;
        }
        let color_ms = color_start.elapsed().as_secs_f32() * 1000.0;

        let nv12_frame = Nv12Frame {
            width: video_cfg.width,
            height: video_cfg.height,
            data: std::mem::take(&mut nv12_scratch),
        };

        let pts_100ns = (stream_start.elapsed().as_nanos() / 100) as i64;
        let enc_res = encoder.encode(&nv12_frame, pts_100ns);
        nv12_scratch = nv12_frame.data;

        let encoded = match enc_res {
            Ok(Some(pkt)) => pkt,
            Ok(None) => continue,
            Err(err) => {
                error!(error = %err, "H.264 encode failed");
                continue;
            }
        };

        let encode_ms = encoded.encode_time.as_secs_f32() * 1000.0;
        let encoded_bytes = encoded.data.len();
        let is_keyframe = encoded.is_keyframe;

        let decoded = match decoder.decode(&encoded.data, encoded.pts_100ns) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(err) => {
                error!(error = %err, "H.264 decode failed");
                continue;
            }
        };

        let decode_ms = decoded.decode_time.as_secs_f32() * 1000.0;
        let total_ms = capture_ms + color_ms + encode_ms + decode_ms;

        if !headless {
            render_mailbox.push(decoded.nv12);
        }

        stats.record(StageTimings {
            capture_ms,
            color_ms,
            encode_ms,
            decode_ms,
            total_ms,
            encoded_bytes,
            is_keyframe,
        });
        stats.set_dropped(
            capture_mailbox.dropped_count(),
            render_mailbox.dropped_count(),
        );

        if let Ok(mut guard) = telemetry.lock() {
            guard.stats = stats.snapshot();
            guard.codec_label = encoder_name.clone();
        }
    }
}
