<div align="center">

<img src="docs/assets/logo.svg" alt="mirui-live logo" width="112" />

# mirui-live

**Zero-reflash live UI studio & hot-reload runtime bridge for [mirui](https://github.com/W-Mai/mirui).**

Edit declarative Rust `ui! {}` code in your browser, compile in-place to compact `.mirx` bytecode (`2.4–6.8 KB`) via WebAssembly `mircc`, and hot-push straight onto embedded hardware in milliseconds — complete with synchronized pointer input, live State/Theme injection, 2D X-Ray hardware overlays, and 3D Exploded View inspection.

[![CI](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml/badge.svg)](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml)
[![mirui 0.65](https://img.shields.io/badge/mirui-0.65-6F82FF)](https://github.com/W-Mai/mirui)
[![no_std Protocol](https://img.shields.io/badge/protocol-no__std%20%7C%20zero--alloc-10B981)](#protocol--wire-design)
[![Bilibili Demo](https://img.shields.io/badge/Bilibili-Watch%20Demo-FB7299?logo=bilibili&logoColor=white)](https://www.bilibili.com/video/BV1cXCJzDE1P/)
[![License: MIT](https://img.shields.io/badge/License-MIT-3B82F6)](LICENSE)

[English](README.md) · [简体中文](README.zh-CN.md)

</div>

> The reference board is an **ESP32-C3** without PSRAM. It drives a 128×128 RGB565 ST7735 display over SPI and connects via USB Serial/JTAG or BLE NUS. To port the [Live protocol](https://crates.io/crates/mirui-live) to another board, implement `mirui_live::wire::ByteStream` for the transport and provide a `mirui::surface::Surface` for the display.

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
| Framing | COBS with a `0x00` delimiter. The handshake negotiates a decoded frame limit of up to 300 B. |
| Device capabilities | `WELCOME` reports the package size limit and a heap snapshot. Use paged `QUERY_CAPS` / `CAPS_MANIFEST` messages to read the native calls and drawing support for this session. |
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

## ESP32-C3 firmware and module sizes

Set `DEVICE_NAME` in [board.rs](firmware/esp32c3/src/board.rs) to name your board. The boot screen,
Bluetooth advertisement and Live handshake use this name. Keep it within 29 UTF-8 bytes
with Bluetooth enabled, or 48 bytes for USB alone. Studio discovers Bluetooth devices by
service UUID and displays the name reported by the current connection.

The reference board has a 128×128 RGB565 display and no PSRAM. These baseline images predate flash staging and came from espflash 4.7.0 with Rust 1.100.1 targeting `riscv32imc-unknown-none-elf`, `opt-level = "z"` and `lto = "fat"`. All four builds use the full software renderer. Build paths and toolchain versions can change the exact sizes.

| Native calls installed in the firmware | USB + BLE | USB only |
| --- | ---: | ---: |
| Default host with all `mirui` calls | 3,255,472 B | 3,032,448 B |
| Default host plus the `mirx` script API | 3,391,408 B | 3,160,432 B |
| 188 `mirui` calls required by 13 examples | 2,219,872 B | 1,986,000 B |
| 54 `mirui` calls used by the four ESP examples | 2,099,648 B | 1,871,056 B |

Selecting the calls used by the four ESP examples saves **1,155,824 B** on the dual transport build. Live transfers the packages separately. The table shows the complete packages used in the measurement and the node counts returned by the device. Editing an example can change its size and imports.

| Example | `.mirx` package | Layout nodes |
| --- | ---: | ---: |
| Smart Dial | 5,608 B | 13 |
| Pocket HUD | 6,948 B | 20 |
| Radar Pulse | 5,192 B | 9 |
| Wave Scope | 5,012 B | 9 |

The 32 KiB framebuffer lives in 32-byte-aligned static BSS (zero heap allocation), hot rendering and layout functions reside in compact `.rwtext` IRAM (~17–20 KiB), and the dual transport and USB-only builds allocate 216 KiB and 208 KiB of heap respectively (leaving > 36 KiB for the main stack). The font cache limits are 16 KiB and 24 KiB respectively. `VmLimits::mcu_standard()` allows 512 value stack slots and separate 8 KiB budgets for strings and vectors per module. The MCU loads modules with more than 2,048 instructions directly from the verified buffer.

With the supplied partition table and working storage, the device advertises **128 KiB** per MIRX application. Packages up to 16 KiB prefer RAM. Larger packages stream into a free flash slot. The VM runs from mapped bytes and keeps the previous revision until the candidate preview presents a frame. Flash holds staging data. After reboot the board waits for a new connection.

If storage cannot open, the device advertises **64 KiB** and accepts uploads in RAM only. Both paths need heap for the UI and runtime. The verifier limits each function to 2,048 instructions and the module to 32,768 instructions, bounding control-flow scratch space at 12 KiB.

Open **Pace** in Studio. Select **Pace Mini** for the 128 × 128 display. Tap **Activity** above the timer, open a run and tap **Use 41m** on Hill repeats to set a new goal. In landscape, the timer and controls stay on the left while the list, run details and goal editor share the right pane. Both previews share the same run.

At the first handshake after a cold boot, the four-example build reported 177,316 B of free heap over BLE on the dual transport image and 190,340 B on the USB-only image. These readings precede the first upload and cannot predict peak usage during reload.

### Built-in ESP32-C3 profile & custom `mircc link` profiles

To fit comfortably inside the 4 MiB ESP32-C3 `factory` partition (`3,801,088 B`) with Bluetooth enabled, the reference firmware attaches a curated MCU profile ([esp32c3_profile.rs](firmware/esp32c3/src/esp32c3_profile.rs), plus [esp32c3_audio_profile.rs](firmware/esp32c3/src/esp32c3_audio_profile.rs) when `--features audio` is enabled) retaining **2,792 / 3,616** `mirui` calls — including `TextInput`, every MCU widget, layout/style/animation/Canvas/navigation APIs, and 100% of all 18 Studio & Playground presets — while omitting desktop-heavy widgets (`CodeEditor`, `Table`, `TreeView`, `SplitPane`, `Popover`, `Scrollbar`, `HelpBar`, `ListSelection`, `Clipboard`, `DragDrop`, desktop `TextDocument`/`TextEditing`, `KeyboardState`/`FocusScope`, and `TextPath`).

Regenerate and verify the built-in profile against all Studio presets after upgrading `vendor/mirui`:

```bash
MIRCC=/path/to/mircc node scripts/generate-esp32c3-profile.mjs
mircc inspect firmware/esp32c3/src/esp32c3_profile.rs
```

For an even smaller firmware targeting a fixed collection of modules (or to switch `[profile.release]` to `opt-level = "s"`), place the packages in `dist/` and generate a minimal profile with a `mircc` built from the same revision as the firmware dependencies:

```bash
mircc link dist/*.mirx -o firmware/esp32c3/src/device.rs
mircc inspect firmware/esp32c3/src/device.rs
```

In [firmware/esp32c3/src/main.rs](firmware/esp32c3/src/main.rs), point `ESP32C3_PROFILE` at `include!("device.rs")` (or replace `live.attach_with_profile(&mut app, ESP32C3_PROFILE)` with `live.attach(&mut app)` on boards with > 4 MiB Flash for an unrestricted open host), keep the verification and VM limits, and build the firmware as shown in the quick start.

```rust
let vm = live.attach_with_profile(&mut app, include!("device.rs"));
```

The profile preserves local IDs and namespace fingerprints. New modules that use a subset of those calls can load immediately. Regenerate the profile and rebuild the firmware after adding calls or changing API declarations. Studio reads the installed selection on connection and keeps the browser preview available when a call is missing.

Reading a `.mirx` package does not require the `mirx` script API. To expose that API on the default host, run `cargo build --locked --release --features mirvm/mirx-api` in `firmware/esp32c3/`. A generated profile selects the calls imported by its input modules.

---

## ESP32-S31 Mosaico Open-Host Firmware (`firmware/esp32s31-mosaico/`)

For the dual-core 320 MHz **ESP-Mosaico (ESP32-S31)** development kit (480 × 480 CO5300 80 MHz QSPI AMOLED, CST9220 capacitive touch, 16 MB Flash, 16 MB 250 MHz Octal PSRAM, hardware 2D PPA, ES8311 + NS4150B speaker):

- **Full Open-Host Runtime**: Exposes all `mirui` calls, `mirui_audio`, `mirui_sprite_stack` (`SpriteStack` / `StackViewport` / `HeightField`), and `mirx` APIs simultaneously with 1 MiB max `.mirx` package budget.
- **2x HiDPI Retina Rendering**: `240 × 240` logical viewport scaled 2x onto `480 × 480` physical AMOLED with Core 1 zero-copy ping-pong 80 MHz QSPI DMA flush, hardware PPA solid Fill & Blend, 96 KiB A8 SDF glyph cache, and bundled Geist + MiSans CJK MIRX fonts.
- **Onboard ES8311 Audio**: 16 kHz 8-voice `AudioMixer` over `I2S0` (`MCLK=GPIO54`, `BCLK=GPIO37`, `WS=GPIO49`, `DOUT=GPIO52`, `PA_CTRL=GPIO45`, `I2C0 0x19`) driving the onboard speaker for `AudioHandle::tone`, **Chimes**, **Marble**, and **Nearby**.
- **USB-HS Live-Link & Hands-Free DFU**: Preemptive 480 Mbps USB-OTG CDC-ACM (`PID 0x3032`) with `\x00MIRUI_BOOT\x00` or 1.5s AI side-button DFU trigger (`firmware/esp32s31-mosaico/flash_live.py --build`).

---

## Porting to another platform or MCU

1. Connect the display driver with `mirui::surface::framebuf::FramebufSurface`. The reference board overlays X-Ray bounds in a reusable row buffer during display updates.
2. For a byte stream, implement `mirui_live::wire::ByteStream` and wrap it in `CobsLink`. Pass the link to `mirui_live::device::LiveHost` and call `live.tick(&mut app, now_ns)` in the main loop (or `LivePreview::tick(&mut live, now_ns)` when using a dedicated preview host). Keep separate decoder state for each port when using multiple transports.

See the [ESP32-C3 application](firmware/esp32c3/src/main.rs), [dual transport](firmware/esp32c3/src/dual.rs), [BLE](firmware/esp32c3/src/ble.rs), [display driver](firmware/esp32c3/src/board.rs), and the [ESP32-S31 Mosaico Open-Host firmware](firmware/esp32s31-mosaico/src/main.rs).

---

## Quick Start

### Prerequisites

- Rust toolchain (`rustup target add riscv32imc-unknown-none-elf` for ESP32-C3 firmware; `wasm32-unknown-unknown` + [`trunk`](https://trunkrs.dev/) when building the Playground WASM locally without `MIRUI_WASM_DIR`)
- [`espflash`](https://github.com/esp-rs/espflash) (only needed when flashing ESP32 hardware)
- [`bun`](https://bun.sh/) (or Node.js / npm) to build `studio/`

### 1. Build the Web Studio (`studio/` → `web/`)

`bun run build` automatically initializes the shallow sparse submodule `vendor/mirui` (`docs/.vitepress/theme` + shared presets) via `scripts/init-mirui-submodule.sh` and prepares the matching `mirui-mirvm-playground` WASM bundle via `scripts/prepare-playground-wasm.sh` (set `MIRUI_WASM_DIR=/path/to/play-vm` to reuse a prebuilt bundle, or install [`trunk`](https://trunkrs.dev/) with `wasm32-unknown-unknown` to build it automatically from `vendor/mirui`):

```bash
cd studio
bun install
bun run test
bun run build
```

Optional build-time feature flags (static tree-shaking in `studio/vite.config.js`):

- `VITE_LIVE_BRIDGE=1|0` — include or omit the Local Bridge (WS) transport (default `1`)
- `VITE_LIVE_COMPACT_PRESETS=1|0` — include or omit the 7 compact `128×128` presets (default `1`)
- `VITE_LIVE_INITIAL_PRESET=<id>` — override the initial preset (default `compact_hud`, or `telemetry` when compact presets are disabled)

### 2. Flash the ESP32-C3 Reference Firmware (optional — Studio also works standalone!)

Run each block from the repository root. The bridge and firmware use the same revision as the Studio theme. The `--rust` option adds the source directories for those builds to the sparse checkout.

```bash
bash scripts/init-mirui-submodule.sh --rust
cd firmware/esp32c3
cargo build --release
espflash flash --flash-mode qio --flash-freq 80mhz --partition-table partitions.csv --target-app-partition factory target/riscv32imc-unknown-none-elf/release/mirui-live-esp32c3
```

For **ESP32-S31 Mosaico** (`rustup target add riscv32imafc-unknown-none-elf`):

```bash
bash scripts/init-mirui-submodule.sh --rust
cd firmware/esp32s31-mosaico
python3 flash_live.py --build
```

Use the supplied partition table on the 4 MiB reference board. It keeps NVS and PHY in their original locations, reserves `0x10000..0x3b0000` for the firmware and provides a metadata region and two 128 KiB data slots. Verify the existing layout and back up any data in that range before changing partitions on another board.

Use the merged image only on a blank board. For an existing board, use the ELF command above. A contiguous merged image overwrites the data between the bootloader and application.

The default build supports USB and BLE. For USB only, use `cargo build --release --no-default-features`.

Each port has its own frame decoder. A complete `Hello` switches control to that port and cancels any unfinished upload. The running preview stays visible. Send a fresh `Hello` when switching back or reconnecting. The 32 KiB framebuffer lives in static BSS; the dual build allocates 216 KiB of heap and reserves at least 32 KiB for the main stack, while the USB-only build uses a 208 KiB heap.

#### Optional I²S audio

Open **Chimes** in Studio and tap C, E or G to hear the browser preview. The first
gesture unlocks Web Audio. A second voice enters 80 ms after the first.

The reference firmware leaves the audio pins unused by default. To play the same
demo through an external Philips I²S DAC or amplifier, connect BCLK to GPIO0,
WS to GPIO1, DIN to GPIO10 and share ground. Check the board pinout and the
output module's supply requirements before connecting it. Build from `firmware/esp32c3/`
with `cargo build --release --features audio`. USB-only builds can add
`--no-default-features`.

This enables `mirui_audio` on the device. The output mixes four voices at 16 kHz
and sends identical signed 16-bit samples to both channels. A 2 KiB DMA buffer
holds 32 ms of audio. The example uses `AudioHandle::tone` and an empty cue bank.
For named cues, populate `BANK` in `firmware/esp32c3/src/audio.rs`.

### 3. Run the Host Bridge & Open Studio

```bash
bash scripts/init-mirui-submodule.sh --rust
cd bridge
cargo run --release
```

Open **`http://127.0.0.1:4173`** in your browser. As soon as an ESP32-C3 running `mirui-live-esp32c3` is plugged in via USB, the bridge auto-connects and starts live syncing!

Studio checks the response to `HEAD /` for the `Mirui-Live-Bridge` port before connecting automatically. When serving Studio separately, choose **Device → Local Bridge (WS)** to connect to the bridge on port 4174.

Studio checks the final package length and installed native calls before each transfer. An incompatible package stays in the local preview. The connection menu shows the missing IDs and lets you retry a failed query. On devices without native manifests, only a manual size-checked transfer is available.

The bridge includes a numeric `session` in `welcome`. A `query_caps` command sends that number and a `request` ID. The `caps_manifest` reply echoes both with either `manifest_b64` or `error`. Keep the bytes intact to preserve 64-bit fingerprints. Include the current session in `upload_mirx` and `select_preview` commands.

### View device logs

Open **Device logs** below the editor. After the handshake, entries from firmware and dynamic modules using `mirui::info!`, `mirui::warn!`, and the other log macros show their level and target. Filter, clear, or scroll back to review messages. Choose **Latest** to follow new arrivals. Studio keeps the last 200 records for the current session and clears them on disconnect. The bridge's `log` messages contain `session`, `level`, and `msg`.

Applications can use `app.with_log(sink)` independently. Calling `live.attach(&mut app)` adds a process-wide listener and preserves existing sinks and log levels. Use trusted clients and keep credentials out of logs. Each host reserves a 728-byte log buffer (four max-length 180-byte lines or more short messages) and prioritizes module transfers. Congestion can evict older entries; failed writes retry after 250 ms and the device reports losses when traffic subsides.

---

## Repository Structure

```text
mirui-live/
├── bridge/            # Optional host HTTP (:4173) + WS (:4174) <-> Serial/TCP bridge (mirui-live host)
├── studio/            # Vue 3 + CodeMirror 6 + WASM mircc/mirvm Studio (WS / Web Serial / WebHID / BLE)
├── firmware/
│   ├── esp32c3/          # Reference ESP32-C3 + ST7735 firmware (USB-Serial-JTAG + BLE 5.0 NUS)
│   └── esp32s31-mosaico/ # ESP-Mosaico 480x480 2x HiDPI Open-Host (USB-HS, PPA, ES8311 Audio, SpriteStack)
├── vendor/mirui/      # Shallow sparse-checkout submodule of W-Mai/mirui (shared theme and Rust runtime)
├── scripts/           # Sparse submodule helper & on-demand Playground WASM build script
├── docs/assets/       # Architecture SVGs and real hardware screenshots
└── .github/workflows/ # CI verification & automated multi-target releases
```

---

## License

[MIT](LICENSE)
