<div align="center">

<img src="docs/assets/logo.svg" alt="mirui-live logo" width="112" />

# mirui-live

**Zero-reflash live UI studio & hot-reload runtime bridge for [mirui](https://github.com/W-Mai/mirui).**

Edit declarative Rust `ui! {}` code in your browser, compile in-place to compact `.mirx` bytecode (`2.4–6.8 KB`) via WebAssembly `mircc`, and hot-push straight onto embedded hardware in milliseconds — complete with synchronized pointer input, live State/Theme injection, 2D X-Ray hardware overlays, and 3D Exploded View inspection.

[![CI](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml/badge.svg)](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml)
[![mirui 0.61](https://img.shields.io/badge/mirui-0.61-6F82FF)](https://github.com/W-Mai/mirui)
[![no_std Protocol](https://img.shields.io/badge/protocol-no__std%20%7C%20zero--alloc-10B981)](#protocol--wire-design)
[![Bilibili Demo](https://img.shields.io/badge/Bilibili-Watch%20Demo-FB7299?logo=bilibili&logoColor=white)](https://www.bilibili.com/video/BV1cXCJzDE1P/)
[![License: MIT](https://img.shields.io/badge/License-MIT-3B82F6)](LICENSE)

[English](README.md) · [简体中文](README.zh-CN.md)

</div>

> **Platform Support Scope:** This repository currently ships with a reference firmware adapter for **ESP32-C3** (RISC-V, no PSRAM, ST7735 `128×128` RGB565 over SPI, dual-mode **USB-Serial-JTAG + BLE 5.0 NUS**). However, the entire pipeline — the [`mirui-live`](https://crates.io/crates/mirui-live) crate (`#![no_std]`, zero-alloc wire protocol + device/host adapters), `.mirx` bytecode bundles, `mirvm`, and `mirui` — is **completely transport- and target-agnostic**, and can be adapted to **any MCU, RTOS (FreeRTOS / NuttX / Zephyr), Linux `fbdev`/DRM device, or custom embedded platform** by implementing `mirui_live::ByteStream` and a `mirui::Surface`.

---

## Live Demo Video (Bilibili)

Click the preview below to watch the full unedited hardware sync walkthrough on Bilibili — live Rust coding, instant ESP32-C3 screen updates, semantic `ColorToken` theming, X-Ray source-jump, 3D Exploded View, and declarative `animated` transitions:

<div align="center">
  <a href="https://www.bilibili.com/video/BV1cXCJzDE1P/" target="_blank">
    <img src="docs/assets/bilibili-demo.png" alt="Watch mirui-live ESP32-C3 real-time hot-reload demo on Bilibili" width="840" />
  </a>
  <br />
  <sub>
    ▶ <a href="https://www.bilibili.com/video/BV1cXCJzDE1P/">Watch on Bilibili (BV1cXCJzDE1P)</a>
  </sub>
</div>

---

## System Architecture

<div align="center">
  <img src="docs/assets/architecture.svg" alt="mirui-live system architecture diagram" width="100%" />
</div>

### How the Three Layers Work Together

1. **Browser Studio (`studio/`)**
   - CodeMirror 6 Rust editor with declarative `ui! {}` syntax highlighting, inline `ColorToken` swatches, multi-file editing, and `#[preview]` discovery.
   - Shares its canonical Live-Link protocol client (`COBS` / `CRC16` / `CRC32` / sliding-window transfer), browser transports (**Web Serial**, **WebHID**, **Web Bluetooth / BLE NUS**), and Inspector UI directly with [`W-Mai/mirui`](https://github.com/W-Mai/mirui) via a shallow sparse-checkout submodule (`vendor/mirui`).
   - Runs `mircc` + `mirvm` compiled to WebAssembly locally in the browser — zero cloud server required — emitting self-contained `.mirx` bytecode bundles (`2.4–6.8 KB` for typical screens).
   - Provides 1:1 local canvas preview alongside **2D X-Ray**, **3D Exploded View**, live **State** editing, and **Theme** token overrides.
2. **Host Bridge (`bridge/`)**
   - Optional lightweight Rust binary built on `mirui-live` (`features = ["host"]`), serving the compiled Studio UI over HTTP (`:4173`) and bridging Studio JSON events over WebSocket (`:4174`) into compact binary wire frames.
   - Transports frames over POSIX USB-Serial / UART or TCP (`--transport tcp://host:port`) with automatic device discovery and reconnect. When connecting via browser-native **Web Serial / WebHID / Web Bluetooth**, no bridge is required.
3. **Target Device Firmware (`firmware/`)**
   - Built directly on the `#![no_std]` `mirui-live` (`features = ["device"]`) crate in the pinned submodule, running dual-mode **USB-Serial-JTAG + BLE 5.0 NUS** (`trouble-host`, 251B DLE / 2M PHY).
   - Validates incoming `.mirx` chunks with per-frame CRC16 and whole-module CRC32, atomically hot-swaps the active module inside `mirvm`, and renders directly to the display `Surface` with **zero per-frame heap allocation (`0 B/f`)** in steady state.
   - Composites 2D X-Ray layout rectangles **on the fly in a 256-byte stack row buffer** during display flush — zero extra framebuffer RAM and zero mutation of `mirui`'s underlying framebuffer.

---

## Protocol & Wire Design

<div align="center">
  <img src="docs/assets/protocol-flow.svg" alt="mirui-live hot-reload and live-sync protocol flow" width="100%" />
</div>

| Property | Specification |
| :--- | :--- |
| Framing | COBS-encoded (`0x00` delimiter), max `300 B` decoded frame |
| Integrity | Per-frame `CRC16-CCITT` (`0x1021`) + whole-module `CRC32` |
| Module Chunking | `224 B` payload chunks (`MODULE_BEGIN` → `MODULE_CHUNK` × N → `MODULE_COMMIT`) |
| Live Debug Opcodes | `POINTER` (down/move/up), `SELECT_PREVIEW`, `SET_THEME`, `SET_MODEL_FIELD`, `SET_XRAY` (up to 24 boxes), `SET_PLAYBACK` |
| Device Telemetry | `MODULE_STATUS` (`ok`, `load_ms`, `free_heap`), periodic `TELEMETRY` (`fps`, `free_heap`, `reloads`), `LOG` |

---

## Live Screenshots

<table>
  <tr>
    <td width="50%">
      <img src="docs/assets/demo-3d-exploded.png" alt="3D Exploded View and ESP32-C3 Pocket HUD live sync" />
      <p align="center"><b>3D Exploded View &amp; Live HUD Sync</b><br />Inspect 20 UI layers in 3D while ESP32-C3 runs the exact same <code>4800 RPM</code> module.</p>
    </td>
    <td width="50%">
      <img src="docs/assets/demo-live-edit.png" alt="Live ColorToken editing and Light theme sync" />
      <p align="center"><b>Semantic ColorToken &amp; Theme Sync</b><br />Edit <code>Row</code> / <code>Button</code> / <code>ColorToken</code> and switch Light/Dark themes across Web &amp; device.</p>
    </td>
  </tr>
  <tr>
    <td colspan="2" align="center">
      <img src="docs/assets/demo-animated-dial.png" alt="Declarative animated property transition on Smart Dial" width="72%" />
      <p align="center"><b>Declarative Property Animations (<code>animated</code> / <code>smooth_t</code>)</b><br />Smooth numeric &amp; corner-radius interpolation running simultaneously on Web and ESP32-C3.</p>
    </td>
  </tr>
</table>

---

## Measured Resource Footprint (ESP32-C3 Reference)

All figures below were measured directly from the release `riscv32imc-unknown-none-elf` binary (`opt-level = "z"`, `lto = "fat"`, no PSRAM) and real-time device `free_heap` telemetry (`esp_alloc` heap pool = `252 KB`):

### Runtime RAM & `.mirx` Payload per Demo

| Demo | UI Nodes | `.mirx` Module Size | Remaining `free_heap` | Total Dynamic Heap Used | Steady-State Alloc |
| :--- | ---: | ---: | ---: | ---: | ---: |
| **Blank Starter** (Counter + Buttons) | 8 | **2.4 KB** (`2,400–2,484 B`) | 90 KB | **~162 KB** | **0 B/frame** |
| **ESP32 Smart Dial** (`100C` Animated) | 14 | **5.5 KB** (`5,532–5,616 B`) | 78 KB | **~174 KB** | **0 B/frame** |
| **ESP32 Pocket HUD** (`4800 RPM`) | 21 | **6.8 KB** (`6,948 B`) | 71 KB | **~181 KB** | **0 B/frame** |

- **Fixed heap breakdown inside the 252 KB pool**: `128×128 RGB565` framebuffer = **32 KB**, `FontManager` cache budget = **24 KB** (248 KB `ui_geist.mirx` font is zero-copy borrowed directly from Flash), VM sandbox (`8 KB` heap / `8 KB` strings / 512 value-stack slots), plus `mirui` ECS & widget runtime.
- **Per-demo incremental cost**: adding 13 nodes + richer state (Blank Starter → Pocket HUD) increases runtime heap by only **~19 KB**.

### Flash Footprint (Universal Live Host vs. Production AOT)

- **Universal live-debug host (`mirui-live-esp32c3`)**: `espflash` image is **3.64 MB** (`3,821,600 B`), because a universal live host intentionally links the **entire `mirui` widget suite (~873 KB) + full VM Native API thunk table (~997 KB) + `mirvm` (~670 KB) + `mirx` (~180 KB) + embedded 248 KB Geist font**, allowing *arbitrary* hand-written Rust UI code to run without reflashing.
- **Incremental UI modules (`.mirx`)**: only **2.4–6.8 KB** each.
- **Production static AOT firmware** (without `mirvm`): LTO strips `mirvm`, the ~1 MB VM thunk table, and unused widgets/glyphs, reducing Flash footprint dramatically.

---

## Porting to Another Platform or MCU

Because `mirui-live` is `#![no_std]` with zero wire allocations and `mirui` / `mirvm` are platform-independent, porting `mirui-live` to another target (ESP32-S3, STM32, RP2040, NuttX, Zephyr, Linux `fbdev`/DRM, etc.) only requires two thin adapters:

1. **Display `Surface`**: Wrap your display flush routine in `mirui::render::FramebufSurface` (optional: overlay `XrayState` boxes during row push for zero-RAM 2D X-Ray).
2. **Byte Transport**: Implement `mirui_live::ByteStream` over UART / USB-CDC / TCP / BLE / HID / RTT and drive `mirui_live::DeviceServer` each frame.

See [`firmware/src/main.rs`](firmware/src/main.rs), [`firmware/src/ble.rs`](firmware/src/ble.rs), and [`firmware/src/board.rs`](firmware/src/board.rs) for the complete reference implementation.

---

## Quick Start

### Prerequisites

- Rust toolchain (`rustup target add riscv32imc-unknown-none-elf` for ESP32-C3 firmware)
- [`espflash`](https://github.com/esp-rs/espflash) (only needed when flashing ESP32 hardware)
- [`bun`](https://bun.sh/) (or Node.js / npm) to build `studio/`

### 1. Build the Web Studio (`studio/` → `web/`)

`bun run build` automatically initializes the shallow sparse submodule `vendor/mirui` (`docs/.vitepress/theme` only) via `scripts/init-mirui-submodule.sh`:

```bash
cd studio
bun install
bun run test
bun run build
```

### 2. Flash the ESP32-C3 Reference Firmware (optional — Studio also works standalone!)

Run each block from the repository root. The bridge and firmware use the same revision as the Studio theme. The `--rust` option adds the source directories for those builds to the sparse checkout.

```bash
bash scripts/init-mirui-submodule.sh --rust
cd firmware
cargo build --release
espflash flash target/riscv32imc-unknown-none-elf/release/mirui-live-esp32c3
```

The default build supports USB and BLE. For USB only, use `cargo build --release --no-default-features`.

Each port has its own frame decoder. A complete `Hello` switches control to that port and cancels any unfinished upload. The running preview stays visible. Send a fresh `Hello` when switching back or reconnecting. The dual build allocates 275 KiB of heap and reserves at least 32 KiB for the main stack. The USB-only build uses a 252 KiB heap.

### 3. Run the Host Bridge & Open Studio

```bash
bash scripts/init-mirui-submodule.sh --rust
cd bridge
cargo run --release
```

Open **`http://127.0.0.1:4173`** in your browser. As soon as an ESP32-C3 running `mirui-live-esp32c3` is plugged in via USB, the bridge auto-connects and starts live syncing!

Studio checks the final package length and installed native calls before each transfer. An incompatible package stays in the local preview. The connection menu shows the missing IDs and lets you retry a failed query. On devices without native manifests, only a manual size-checked transfer is available.

The bridge includes a numeric `session` in `welcome`. A `query_caps` command sends that number and a `request` ID. The `caps_manifest` reply echoes both with either `manifest_b64` or `error`. Keep the bytes intact to preserve 64-bit fingerprints. Include the current session in `upload_mirx` and `select_preview` commands.

---

## Repository Structure

```text
mirui-live/
├── bridge/            # Optional host HTTP (:4173) + WS (:4174) <-> Serial/TCP bridge (mirui-live host)
├── studio/            # Vue 3 + CodeMirror 6 + WASM mircc/mirvm Studio (WS / Web Serial / WebHID / BLE)
├── firmware/          # Reference ESP32-C3 + ST7735 firmware (USB-Serial-JTAG + BLE 5.0 NUS, mirui-live device)
├── vendor/mirui/      # Shallow sparse-checkout submodule of W-Mai/mirui (shared theme and Rust runtime)
├── scripts/           # Sparse submodule init/update helper
├── docs/assets/       # Architecture SVGs and real hardware screenshots
└── .github/workflows/ # CI verification & automated multi-target releases
```

---

## License

[MIT](LICENSE)
