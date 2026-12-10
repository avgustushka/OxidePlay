# OxidePlay

[![CI](https://github.com/avgustushka/OxidePlay/actions/workflows/ci.yml/badge.svg)](https://github.com/avgustushka/OxidePlay/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/avgustushka/OxidePlay)](https://github.com/avgustushka/OxidePlay/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%20x64%20%7C%20macOS%20Apple%20Silicon-0078D6.svg)](#requirements)
[![Rust](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

[Русская версия (README.md)](README.md)

**OxidePlay** is a native Rust peer-to-peer (P2P) low-latency game streaming host and client packed into a single Windows executable (`~20 MiB`).  
No account registration, no central matchmaking servers, and dedicated optimizations for older/weak client PCs and fanless laptops.

---

## Download

Grab the portable builds from the [**Latest Release**](https://github.com/avgustushka/OxidePlay/releases/latest):
- **Windows (`x86_64`):** `oxideplay-v0.1.0-windows-x86_64.zip` (`oxideplay.exe` + `Start-OxidePlay-LowPower.bat`)
- **macOS (`Apple Silicon M1/M2/M3/M4`):** `oxideplay-v0.1.0-macos-arm64.zip` (`OxidePlay.app` + `Start-OxidePlay-LowPower.command`)

---

## Key Features

- **Direct P2P over QUIC (`iroh`)** with encrypted transport, NAT traversal / optional relay fallback, Room Ticket sharing, 6-digit PIN authentication (`30 s` handshake timeout + max attempts lockout), and host-side peer approval prompts.
- **Hardware-Accelerated Video Pipeline** using **Windows Graphics Capture (WGC)**, **BT.709 BGRA -> NV12** conversion (zero-alloc capture `BufferRecycler`), **Media Foundation H.264** (`AMDh264Encoder` / `Microsoft H264 Video Decoder MFT`), and native **`wgpu` NV12 -> RGB shader rendering**.
- **Low-Latency Audio Streaming** via **WASAPI Loopback (`cpal`)** + **Opus (`rusty-opus`, 48 kHz stereo)** over QUIC datagrams (`0x02`) with an adaptive **Jitter Buffer + Opus PLC** (Packet Loss Concealment).
- **AIMD Adaptive Bitrate (ABR)** dynamically adjusts the live H.264 encoder target bitrate (`set_bitrate`) and issues **PLI Keyframe Requests** when packet loss or RTT spikes occur.
- **Input & Virtual Gamepad Security**:
  - Set 1 hardware scan-code keyboard & mouse injection (`SendInput`) with **3D Relative Mouse Lock (`Ctrl+Alt+G`)**.
  - Physical gamepad polling (`gilrs`) forwarded to a virtual **Xbox 360 controller (`ViGEmBus`)** with an `8%` radial deadzone (up to 4 slots).
  - Live granular permission switches (`View-Only`, `Gamepad`, `Mouse`, `Keyboard`), blocked OS shortcuts (`Ctrl+Alt+Del`), **500 ms Dead-Man Switch**, and host hardware emergency kill-switch (`Ctrl+Alt+Shift+Esc`).
- **Obsidian Desktop GUI & Translucent Stream HUD (`egui` + `wgpu`)**:
  - Host / Join / Settings tabs, quality presets, live peer approval & permission toggles, and adaptive `WaitUntil` render pacing.
  - **`--low-power` / Settings "Low-Power iGPU + VSync"**: prefers integrated GPU (`LowPower`) + `Fifo` VSync with a 3-tier adapter fallback (`LowPower` -> alternate -> software).

---

## Architecture Overview

```mermaid
flowchart LR
  subgraph Host["Host PC (Windows 10/11)"]
    WGC["WGC Capture + BufferRecycler"] --> CSC["BT.709 BGRA->NV12"] --> ENC["MF HW H.264 Encoder"]
    WASAPI["WASAPI Loopback"] --> OPUS_E["Opus Encoder (48k Stereo)"]
    INJ["Win32 SendInput + ViGEmBus + Dead-Man Switch"]
  end

  subgraph Net["P2P Transport (iroh QUIC)"]
    DGRAM["Unreliable Datagrams (0x01 Video / 0x02 Audio)"]
    CTRL["Reliable Control Stream (PIN Auth, Input, PLI, ABR Hint)"]
  end

  subgraph Client["Client PC"]
    REASM["FrameReassembler + AIMD ABR"] --> DEC["MF DXVA H.264 Decoder"] --> WGPU["wgpu NV12 Shader + egui HUD"]
    JB["AudioJitterBuffer + Opus PLC"] --> SPK["Audio Playback"]
    HID["Keyboard / Mouse / gilrs Gamepad"]
  end

  ENC --> DGRAM --> REASM
  OPUS_E --> DGRAM --> JB
  HID --> CTRL --> INJ
  REASM -. PLI / BitrateHint .-> CTRL -. Adjust Bitrate / IDR .-> ENC
```

---

## Requirements

- **OS:** Windows 10/11 (`x86_64`) or macOS Apple Silicon (`12.3+`)
- **macOS Host Permissions:** Grant **Screen Recording** & **Accessibility** in System Settings (for system audio from a Mac host, install [BlackHole 2ch](https://existential.audio/blackhole/)). If macOS warns on unsigned `.app`, right-click -> **Open** (or `xattr -cr OxidePlay.app`).
- **Virtual Gamepad (Windows Host only, optional):** [ViGEmBus Driver](https://github.com/nefarius/ViGEmBus/releases) if forwarding physical gamepads from Windows/Mac clients

> **Note:** `oxideplay.exe` keeps the Windows console subsystem attached so both the Desktop GUI (`oxideplay.exe`) and all headless CLI subcommands run from the same single binary.

---

## Quick Start

### 1. Desktop GUI (Recommended)
Double-click `oxideplay.exe` or run:

```powershell
.\oxideplay.exe
```

For weak or fanless client laptops (or use `Start-OxidePlay-LowPower.bat` from the release zip):

```powershell
.\oxideplay.exe gui --low-power
```

- **Host tab:** Pick monitor, preset (`720p60` / `1080p60` / etc.), PIN (optional), and default peer permissions -> click **Start Hosting** -> share the **Room Ticket** and **6-digit PIN**.
- **Join tab:** Paste the **Room Ticket** and **PIN** -> click **Connect**.

### 2. Controls & Hotkeys During Stream

| Shortcut | Action |
|---|---|
| `F11` or `Alt+Enter` | Toggle borderless fullscreen |
| `F3` or `Ctrl+Alt+O` | Expand / collapse stream telemetry HUD |
| `Shift+F3` | Show / hide HUD completely (also `--hide-hints` / Settings toggle) |
| `Ctrl+Alt+G` | Toggle 3D Relative Mouse Lock (`ClipCursor` + relative deltas) |
| `Esc` | Close standalone stream window (when mouse lock is off) |
| `Ctrl+Alt+Shift+Esc` | Host emergency kill-switch (disconnects peer & releases all held inputs) |

---

## CLI Reference

```text
oxideplay.exe [COMMAND]
```

- **`gui`** — Launch desktop GUI (`--low-power`).
- **`host`** — Headless P2P host:
  `--fps <60> --bitrate <8000000> [--width <W> --height <H>] --monitor <0> [--pin <6DIGITS>] [--relay <URL>] [--local-only] [--view-only] [--pad-only] [--auto-accept] [--no-audio] [--audio-bitrate <96000>]`
- **`client`** — Connect via CLI (`--benchmark <SECS>` runs headlessly):
  `--ticket <TICKET> --pin <PIN> [--name OxideClient] [--relay <URL>] [--local-only] [--benchmark <SECS>] [--no-audio] [--no-gamepad] [--no-abr] [--low-power]`
- **`p2p-benchmark`** — Localhost E2E QUIC + WGC + H.264 + Opus benchmark with optional loss simulator:
  `[--seconds 5] [--fps 60] [--bitrate 8000000] [--width 1280] [--height 720] [--monitor 0] [--no-audio] [--sim-loss <0.0..50.0>]`
- **`loopback`** — Local capture -> encode -> decode -> display test:
  `[--benchmark <SECS>] [--fps 60] [--bitrate 12000000] [--width <W> --height <H>] [--monitor 0] [--low-power]`

---

## Workspace Crates

```text
crates/
├── oxideplay-proto   # Wire protocol, frame chunking/reassembly, AIMD ABR, NetImpairment simulator
├── oxideplay-net     # iroh QUIC P2P endpoint, tickets, PIN auth, datagram/control transport
├── oxideplay-capture # Windows Graphics Capture (WGC), monitor enumeration, BufferRecycler + FrameMailbox
├── oxideplay-codec   # BT.709 BGRA->NV12, Media Foundation HW H.264 encoder & decoder
├── oxideplay-audio   # WASAPI loopback capture, Opus encode/decode/PLC, adaptive jitter buffer
├── oxideplay-input   # Win32 SendInput, Scancode map, ViGEmBus gamepad, Dead-Man Switch & kill-switch
└── oxideplay-app     # egui + wgpu desktop GUI, NV12 shader renderer, HUD, session orchestrator & CLI
```

### Verified Local Benchmark (`1280x720 @ 60 FPS`, `8 Mbps`, Hardware AMD H.264 + DXVA)

| Metric | Clean (`0%` loss) | Stress (`--sim-loss 5.0`) |
|---|---|---|
| Avg FPS | `59.75` (`292` frames, `0` dropped) | `58.61` (ABR stepped `8000 -> 1428 kbps`) |
| Decode Latency | `avg 1.63 ms` / `p95 1.91 ms` | `avg 1.73 ms` / `p95 1.95 ms` |
| QUIC RTT | `avg 4.27 ms` | `avg 7.31 ms` |
| Audio (`Opus 96k`) | `245/245` played, `0` underruns | `229` played, `10` PLC, `0` underruns |

---

## Building from Source & Packaging

Requires Rust `1.80+` (`x86_64-pc-windows-gnu` or `x86_64-pc-windows-msvc`).

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
powershell -ExecutionPolicy Bypass -File .\scripts\package-release.ps1 -SkipBuild
```

Packaged archives are written to `dist/oxideplay-v0.1.0-windows-x86_64.zip` alongside a `.sha256` checksum.

---

## License

Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
