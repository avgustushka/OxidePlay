# OxidePlay

[![CI](https://github.com/avgustushka/OxidePlay/actions/workflows/ci.yml/badge.svg)](https://github.com/avgustushka/OxidePlay/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/avgustushka/OxidePlay?label=%D1%80%D0%B5%D0%BB%D0%B8%D0%B7)](https://github.com/avgustushka/OxidePlay/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D6.svg)](#системные-требования)
[![Rust](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

[English version (README.en.md)](README.en.md)

**OxidePlay** — нативное приложение для P2P-стриминга игр с низкой задержкой на Rust (хост + клиент в одном `.exe` размером `~20 МБ` для Windows).  
Без регистрации аккаунтов, без привязки к центральным серверам и со специальными оптимизациями для слабых клиентских ПК и ноутбуков.

---

## Скачать

Готовый портативный архив для Windows x86_64 (`oxideplay-v0.1.0-windows-x86_64.zip` + `.sha256`) доступен в разделе [**Релизы**](https://github.com/avgustushka/OxidePlay/releases/latest).

Распакуйте в любую папку и запустите `oxideplay.exe` (или `Start-OxidePlay-LowPower.bat` на ноутбуке со встроенной графикой).

---

## Основные возможности

- **Прямой P2P поверх QUIC (`iroh`)**: шифрованный транспорт, проброс NAT / опциональный relay, подключение по **Room Ticket + 6-значному PIN**, защита от перебора и ручное подтверждение входа на стороне хоста.
- **Аппаратный видеотракт**: захват через **Windows Graphics Capture (WGC)**, быстрая конвертация **BT.709 BGRA -> NV12** с переиспользованием буферов (`BufferRecycler`, zero-alloc), аппаратный **Media Foundation H.264** (`AMDh264Encoder` / DXVA-декодер) и вывод через собственный **`wgpu` NV12 -> RGB шейдер**.
- **Аудио в реальном времени**: **WASAPI Loopback (`cpal`)** -> **Opus (`rusty-opus`, 48 кГц стерео)** поверх QUIC-датаграмм с адаптивным **Jitter Buffer + Opus PLC** (маскирование потерянных пакетов).
- **Адаптивный битрейт (AIMD ABR)** + **PLI Keyframe Recovery**: мгновенно подстраивает битрейт H.264-энкодера (`set_bitrate`) при потере пакетов или росте RTT.
- **Безопасный ввод и геймпады**:
  - Эмуляция клавиатуры и мыши по аппаратным Scan Code (Set 1) с режимом **3D Relative Mouse Lock (`Ctrl+Alt+G`)**.
  - Проброс физического геймпада (`gilrs`) в виртуальный **Xbox 360 (`ViGEmBus`)** с радиальной мёртвой зоной `8%` (до 4 слотов).
  - Живые переключатели прав (`View-Only`, `Gamepad`, `Mouse`, `Keyboard`), фильтр системных комбинаций (`Ctrl+Alt+Del`), **500 ms Dead-Man Switch** и аппаратный kill-switch хоста (`Ctrl+Alt+Shift+Esc`).
- **Тёмный десктопный GUI и HUD-оверлей на русском языке (`egui` + `wgpu`)**:
  - Вкладки **Хост** / **Подключиться** / **Настройки**, системные шрифты Windows с поддержкой кириллицы (`Segoe UI` / `Consolas`), пресеты качества, панель одобрения клиента и адаптивный рендер-цикл `ControlFlow::WaitUntil`.
  - Режим **`--low-power` / «Энергосберегающий режим для слабых ПК»**: отдаёт приоритет встроенной графике (`LowPower`) и `Fifo` VSync с 3-ступенчатым fallback до программного адаптера.

---

## Архитектура

```mermaid
flowchart LR
  subgraph Host["ПК Хоста (Windows 10/11)"]
    WGC["Захват WGC + BufferRecycler"] --> CSC["BT.709 BGRA->NV12"] --> ENC["MF HW H.264 Энкодер"]
    WASAPI["WASAPI Loopback"] --> OPUS_E["Opus Энкодер (48k Stereo)"]
    INJ["Win32 SendInput + ViGEmBus + Dead-Man Switch"]
  end

  subgraph Net["P2P Транспорт (iroh QUIC)"]
    DGRAM["Датаграммы (0x01 Видео / 0x02 Аудио)"]
    CTRL["Надёжный канал (PIN Auth, Ввод, PLI, ABR Hint)"]
  end

  subgraph Client["ПК Клиента"]
    REASM["FrameReassembler + AIMD ABR"] --> DEC["MF DXVA H.264 Декодер"] --> WGPU["wgpu NV12 Шейдер + egui HUD"]
    JB["AudioJitterBuffer + Opus PLC"] --> SPK["Воспроизведение аудио"]
    HID["Клавиатура / Мышь / Геймпад gilrs"]
  end

  ENC --> DGRAM --> REASM
  OPUS_E --> DGRAM --> JB
  HID --> CTRL --> INJ
  REASM -. PLI / BitrateHint .-> CTRL -. Подстройка битрейта / IDR .-> ENC
```

---

## Системные требования

- **ОС:** Windows 10 / Windows 11 (`x86_64`)
- **GPU:** Любая видеокарта (или встройка) с поддержкой DirectX 11 / 12 / Vulkan и системного Media Foundation H.264
- **Геймпад на хосте (опционально):** драйвер [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases), если клиент передаёт ввод с геймпада

> **Примечание:** В текущей сборке `oxideplay.exe` сохраняет консольную подсистему, поэтому из одного бинарника работает и двойной клик (запуск десктопного GUI), и все CLI-подкоманды (`host`, `client`, `p2p-benchmark`).

---

## Быстрый старт

### 1. Графический интерфейс (GUI)
Запустите `oxideplay.exe` двойным кликом или из терминала:

```powershell
.\oxideplay.exe
```

Для слабых ноутбуков со встройкой (или используйте `Start-OxidePlay-LowPower.bat` из архива релиза):

```powershell
.\oxideplay.exe gui --low-power
```

- **На хосте (вкладка «Хост»):** выберите монитор, пресет качества, при желании PIN и права ввода -> нажмите **Запустить хост** -> передайте другу **Тикет** и **6-значный PIN**.
- **На клиенте (вкладка «Подключиться»):** вставьте **Room Ticket** и **PIN** -> нажмите **Подключиться**.

### 2. Горячие клавиши во время стрима

| Комбинация | Действие |
|---|---|
| `F3` или `Ctrl+Alt+O` | Свернуть / развернуть HUD-телеметрию (внутри есть кнопка **Ключевой кадр**) |
| `Shift+F3` | Полностью скрыть / показать HUD |
| `Ctrl+Alt+G` | Включить / выключить **3D захват мыши** (для шутеров и 3D-игр) |
| `Esc` | Отключиться и вернуться в главное меню (когда захват мыши выключен) |
| `Ctrl+Alt+Shift+Esc` | Экстренный kill-switch на хосте (разрыв сессии и сброс всех зажатых клавиш) |

---

## Справочник CLI

```text
oxideplay.exe [COMMAND]
```

- **`gui`** — запуск десктопного окна (`--low-power`).
- **`host`** — консольный хост:
  `--fps <60> --bitrate <8000000> [--width <W> --height <H>] --monitor <0> [--pin <6_ЦИФР>] [--relay <URL>] [--local-only] [--view-only] [--pad-only] [--auto-accept] [--no-audio] [--audio-bitrate <96000>]`
- **`client`** — подключение из CLI (`--benchmark <СЕК>` без окна):
  `--ticket <TICKET> --pin <PIN> [--name Игрок] [--relay <URL>] [--local-only] [--benchmark <СЕК>] [--no-audio] [--no-gamepad] [--no-abr] [--low-power]`
- **`p2p-benchmark`** — локальный сквозной P2P QUIC бенчмарк (с поддержкой симулятора потерь):
  `[--seconds 5] [--fps 60] [--bitrate 8000000] [--width 1280] [--height 720] [--monitor 0] [--no-audio] [--sim-loss <0.0..50.0>]`
- **`loopback`** — локальная проверка захват -> кодек -> рендер:
  `[--benchmark <СЕК>] [--fps 60] [--bitrate 12000000] [--width <W> --height <H>] [--monitor 0] [--low-power]`

---

## Структура workspace

```text
crates/
├── oxideplay-proto   # Протокол, фрагментация/сборка кадров, AIMD ABR, симулятор потерь NetImpairment
├── oxideplay-net     # iroh QUIC P2P, тикеты, PIN-аутентификация, мультиплексирование видео/аудио
├── oxideplay-capture # Захват экрана WGC, список мониторов, BufferRecycler + FrameMailbox
├── oxideplay-codec   # BT.709 BGRA->NV12, аппаратный H.264 Media Foundation энкодер и декодер
├── oxideplay-audio   # WASAPI Loopback, Opus-кодек + PLC, адаптивный джиттер-буфер
├── oxideplay-input   # Win32 SendInput, Scan Code карта, ViGEmBus геймпад, Dead-Man Switch, kill-switch
└── oxideplay-app     # Desktop GUI и HUD (egui + wgpu), NV12-рендерер, оркестрация сессий и CLI
```

### Замеры E2E-бенчмарка (`1280x720 @ 60 FPS`, `8 Mbps`, HW AMD H.264 + DXVA)

| Метрика | Чистая сеть (`0%` потерь) | Стресс-тест (`--sim-loss 5.0`) |
|---|---|---|
| Средний FPS | `59.75` (`292` кадра, `0` потерь) | `58.61` (ABR снизил `8000 -> 1428 kbps`) |
| Время декода | `avg 1.63 ms` / `p95 1.91 ms` | `avg 1.73 ms` / `p95 1.95 ms` |
| QUIC RTT | `avg 4.27 ms` | `avg 7.31 ms` |
| Аудио (`Opus 96k`) | `245/245` воспроизведено, `0` underruns | `229` воспроизведено, `10` PLC, `0` underruns |

---

## Сборка из исходников и упаковка

Требуется Rust `1.80+` (`x86_64-pc-windows-gnu` или `x86_64-pc-windows-msvc`).

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
powershell -ExecutionPolicy Bypass -File .\scripts\package-release.ps1 -SkipBuild
```

Готовый портативный архив и контрольная сумма создаются в `dist/oxideplay-v0.1.0-windows-x86_64.zip` и `.sha256`.

---

## Лицензия

Двойная лицензия: [MIT](LICENSE-MIT) или [Apache-2.0](LICENSE-APACHE).
