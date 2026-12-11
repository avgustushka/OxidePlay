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
use oxideplay_codec::{
    Nv12Frame, PlatformH264Decoder, PlatformH264Encoder, VideoDecoder, VideoEncoder,
};
use oxideplay_proto::{InputPermissions, PipelineStats, StageTimings, StatsSnapshot, VideoConfig};
use session::{ClientOptions, HostOptions, P2pBenchmarkOptions};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info};
use tracing_subscriber::fmt::MakeWriter;

/// Directory where OxidePlay persists `oxideplay.log` diagnostics.
pub fn log_dir_path() -> PathBuf {
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("OxidePlay");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Logs/OxidePlay");
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[derive(Clone)]
struct LogTeeMaker {
    file: Option<Arc<Mutex<File>>>,
}

struct LogTeeWriter {
    file: Option<Arc<Mutex<File>>>,
}

impl<'a> MakeWriter<'a> for LogTeeMaker {
    type Writer = LogTeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogTeeWriter {
            file: self.file.clone(),
        }
    }
}

impl Write for LogTeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        if let Some(ref f) = self.file {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.write_all(buf);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        if let Some(ref f) = self.file {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.flush();
            }
        }
        Ok(())
    }
}

fn open_persistent_log_file() -> Option<Arc<Mutex<File>>> {
    let dir = log_dir_path();
    fs::create_dir_all(&dir).ok()?;
    let active = dir.join("oxideplay.log");
    let prev = dir.join("oxideplay.prev.log");
    if active.exists() {
        let _ = fs::remove_file(&prev);
        let _ = fs::rename(&active, &prev);
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(active)
        .ok()?;
    Some(Arc::new(Mutex::new(file)))
}

#[derive(Debug, Parser)]
#[command(
    name = "oxideplay",
    version,
    about = "OxidePlay — Нативный P2P-стриминг игр с низкой задержкой на Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Запустить тёмное десктопное окно (лаунчер и стрим, режим по умолчанию).
    Gui {
        /// Предпочесть встройку (iGPU) и VSync Fifo (для слабых ПК и ноутбуков).
        #[arg(long, default_value_t = false)]
        low_power: bool,
        /// Скрыть подсказки клавиш в интерфейсе, HUD и заголовке окна.
        #[arg(long, default_value_t = false)]
        hide_hints: bool,
    },
    /// Локальный тест тракта захват -> аппаратный H.264 -> декод -> wgpu вывод.
    Loopback {
        /// Запустить консольный бенчмарк на N секунд вместо окна.
        #[arg(long)]
        benchmark: Option<u64>,
        /// Целевая частота кадров захвата и кодирования.
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Целевой битрейт H.264 в битах/с.
        #[arg(long, default_value_t = 12_000_000)]
        bitrate: u32,
        /// Ширина кадра кодирования (чётная; по умолчанию — ширина монитора).
        #[arg(long)]
        width: Option<u32>,
        /// Высота кадра кодирования (чётная; по умолчанию — высота монитора).
        #[arg(long)]
        height: Option<u32>,
        /// Индекс монитора для захвата (0 = основной).
        #[arg(long, default_value_t = 0)]
        monitor: usize,
        /// Предпочесть встройку (iGPU) и VSync Fifo.
        #[arg(long, default_value_t = false)]
        low_power: bool,
        /// Скрыть подсказки клавиш в HUD и заголовке окна.
        #[arg(long, default_value_t = false)]
        hide_hints: bool,
    },
    /// Запустить P2P-хост в консоли и вывести Room Ticket и 6-значный PIN.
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
        /// Свой 6-значный PIN (если не указан — генерируется случайно).
        #[arg(long)]
        pin: Option<String>,
        /// URL собственного iroh relay-сервера.
        #[arg(long)]
        relay: Option<String>,
        /// Отключить публичные relay и работать только по прямому локальному IP.
        #[arg(long, default_value_t = false)]
        local_only: bool,
        /// Режим только просмотра (запретить клавиатуру/мышь/геймпад).
        #[arg(long, default_value_t = false)]
        view_only: bool,
        /// Разрешить клиенту только виртуальный геймпад (запретить клавиатуру и мышь).
        #[arg(long, default_value_t = false)]
        pad_only: bool,
        /// Автоматически принимать клиентов с верным PIN без запроса в консоли.
        #[arg(long, default_value_t = false)]
        auto_accept: bool,
        /// Отключить захват и передачу системного звука.
        #[arg(long, default_value_t = false)]
        no_audio: bool,
        /// Битрейт аудио Opus в битах/с (24000..=256000).
        #[arg(long, default_value_t = 96_000)]
        audio_bitrate: u32,
    },
    /// Подключиться к хосту по Room Ticket и 6-значному PIN.
    Client {
        #[arg(long)]
        ticket: String,
        #[arg(long)]
        pin: String,
        #[arg(long, default_value = "Игрок")]
        name: String,
        #[arg(long)]
        relay: Option<String>,
        #[arg(long, default_value_t = false)]
        local_only: bool,
        /// Запустить консольный бенчмарк на N секунд без открытия окна.
        #[arg(long)]
        benchmark: Option<u64>,
        /// Отключить воспроизведение звука на клиенте.
        #[arg(long, default_value_t = false)]
        no_audio: bool,
        /// Отключить опрос и проброс физического геймпада.
        #[arg(long, default_value_t = false)]
        no_gamepad: bool,
        /// Отключить подсказки адаптивного битрейта (ABR).
        #[arg(long, default_value_t = false)]
        no_abr: bool,
        /// Предпочесть встройку (iGPU) и VSync Fifo для слабых ноутбуков.
        #[arg(long, default_value_t = false)]
        low_power: bool,
        /// Скрыть подсказки клавиш в HUD и заголовке окна.
        #[arg(long, default_value_t = false)]
        hide_hints: bool,
    },
    /// Запустить локальный сквозной P2P QUIC бенчмарк (Host + Client на localhost).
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
        /// Отключить синтетический аудиопоток во время бенчмарка.
        #[arg(long, default_value_t = false)]
        no_audio: bool,
        /// Искусственная потеря пакетов (0.0..=50.0%) для стресс-теста сети.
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
    let log_file = open_persistent_log_file();
    let tee_maker = LogTeeMaker { file: log_file };
    tracing_subscriber::fmt()
        .with_writer(tee_maker)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("info,wgpu_hal=error,wgpu_core=warn,naga=warn")
            }),
        )
        .init();

    let cli = Cli::parse();

    match cli.command.unwrap_or(Commands::Gui {
        low_power: false,
        hide_hints: false,
    }) {
        Commands::Gui {
            low_power,
            hide_hints,
        } => gui_app::run_gui(RenderOptions {
            low_power,
            hide_hints,
        }),
        Commands::Loopback {
            benchmark,
            fps,
            bitrate,
            width,
            height,
            monitor,
            low_power,
            hide_hints,
        } => run_loopback(
            benchmark, fps, bitrate, width, height, monitor, low_power, hide_hints,
        ),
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
            hide_hints,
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
            hide_hints,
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

#[allow(clippy::too_many_arguments)]
fn run_loopback(
    benchmark: Option<u64>,
    fps: u32,
    bitrate: u32,
    width: Option<u32>,
    height: Option<u32>,
    monitor: usize,
    low_power: bool,
    hide_hints: bool,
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
        mode_label: "Локальный тест".to_string(),
        codec_label: "Инициализация...".to_string(),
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
            RenderOptions {
                low_power,
                hide_hints,
            },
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
    let mut encoder = match PlatformH264Encoder::new(video_cfg) {
        Ok(enc) => enc,
        Err(err) => {
            let _ = init_tx.send(Err(err.into()));
            return;
        }
    };
    let mut decoder = match PlatformH264Decoder::new(video_cfg.width, video_cfg.height, video_cfg.fps) {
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
