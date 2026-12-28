<div align="center">

<img src="docs/assets/logo.svg" alt="mirui-live logo" width="112" />

# mirui-live

**面向 [mirui](https://github.com/W-Mai/mirui) 的零烧录实时 UI 调试工作台与设备热重载运行时。**

在浏览器里直接编辑 Rust 声明式 `ui! {}` 代码，通过 WebAssembly 版 `mircc` 原地编译成仅 **`2.4–6.8 KB`** 的 `.mirx` 字节码包，无需重新烧录固件即可毫秒级推送到真实嵌入式设备运行 —— 同时支持触控交互同步、State/Theme 实时注入、实机 2D X-Ray 线框叠加与 3D 爆炸视图拆解。

[![CI](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml/badge.svg)](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml)
[![mirui 0.65](https://img.shields.io/badge/mirui-0.65-6F82FF)](https://github.com/W-Mai/mirui)
[![no_std 零分配协议](https://img.shields.io/badge/%E5%8D%8F%E8%AE%AE-no__std%20%7C%20zero--alloc-10B981)](#协议与热重载流程)
[![B站实机演示](https://img.shields.io/badge/Bilibili-%E8%A7%82%E7%9C%8B%E5%AE%9E%E6%9C%BA%E6%BC%94%E7%A4%BA-FB7299?logo=bilibili&logoColor=white)](https://www.bilibili.com/video/BV1cXCJzDE1P/)
[![License: MIT](https://img.shields.io/badge/License-MIT-3B82F6)](LICENSE)

[English](README.md) · [简体中文](README.zh-CN.md)

</div>

> 参考板使用无 PSRAM 的 **ESP32-C3**，通过 SPI 驱动 128×128 RGB565 ST7735 屏，支持 USB Serial/JTAG 和 BLE NUS。将 [Live 协议](https://crates.io/crates/mirui-live) 移植到其他板卡时，为通信链路实现 `mirui_live::wire::ByteStream`，为显示驱动提供 `mirui::surface::Surface`。

---

## B 站实机演示视频

点击下方封面即可观看完整实拍联调演示（从零手写 Rust 界面、实时推送上板、语义 `ColorToken` 与浅色主题切换、X-Ray 点击跳源码、3D 爆炸视图拆解以及声明式属性动画）：

<div align="center">
  <a href="https://www.bilibili.com/video/BV1cXCJzDE1P/" target="_blank">
    <img src="docs/assets/bilibili-demo.png" alt="点击观看 B 站 mirui-live 实机热重载演示视频" width="840" />
  </a>
  <br />
  <sub>
    ▶ <a href="https://www.bilibili.com/video/BV1cXCJzDE1P/">前往 Bilibili 观看完整演示（BV1cXCJzDE1P）</a>
  </sub>
</div>

---

## 系统架构图

<div align="center">
  <img src="docs/assets/architecture.svg" alt="mirui-live 系统架构 SVG 图" width="100%" />
</div>

### 三层解耦设计

1. **Web Studio（`studio/`）**
   - 基于 Vue 3 + CodeMirror 6，支持 Rust 声明式 `ui! {}` 语法高亮、内联 `ColorToken` 色块编辑、多文件工程以及 `#[preview]` 自动发现。
   - 通过浅克隆稀疏子模块（`vendor/mirui`）与 [`W-Mai/mirui`](https://github.com/W-Mai/mirui) 官方 Playground 直接共享 Live-Link 协议客户端（`COBS`/`CRC16`/`CRC32`/滑动窗口）和浏览器直连传输层（**Web Serial**、**WebHID**、**Web Bluetooth / BLE NUS**）。
   - 浏览器本地通过 WebAssembly 运行 `mircc + mirvm`（无需云端编译），保存即产出 `2.4–6.8 KB` 的 `.mirx` 模块包。
   - 提供与硬件 1:1 对齐的画布预览、**2D X-Ray 框选**、**3D 爆炸视图**、实时 **State** 注入与 **Theme** 语义调色。
2. **宿主机桥接服务（`bridge/`）**
   - 可选的轻量级 Rust 服务（基于 `mirui-live` `host` feature），提供本地 HTTP 静态站（`:4173`）与 WebSocket 控制面（`:4174`），支持 POSIX USB-Serial / UART 自动发现重连及 `--transport tcp://host:port`。使用浏览器原生 **Web Serial / WebHID / Web Bluetooth** 直连时无需运行 bridge。
3. **目标设备运行时（`firmware/`）**
   - 直接依赖子模块固定版本的 `#![no_std]` `mirui-live`（`device` feature），内置 **USB-Serial-JTAG + BLE 5.0 NUS** 双模传输（`trouble-host`，251B DLE / 2M PHY）。
   - 接收分片 `.mirx` 并完成帧级 CRC16 + 整包 CRC32 校验后，在 `mirvm` 中原子热替换当前 UI 模块，稳态渲染保持 **`0 B/frame`**（每帧零堆分配）。
   - 实机 2D X-Ray 高亮在刷屏阶段通过 **256 字节栈行缓冲** 实时叠加绘制，不额外占用显存和堆内存，也不污染底层 Framebuffer。

---

## 协议与热重载流程

<div align="center">
  <img src="docs/assets/protocol-flow.svg" alt="mirui-live 热重载与双向联动协议时序图" width="100%" />
</div>

| 特性 | 规格 |
| :--- | :--- |
| 帧封装 | COBS 编码，以 `0x00` 定界。解码后的帧长由握手协商，上限为 300 B。 |
| 设备能力 | `WELCOME` 提供包长上限和可用堆快照。按页查询 `QUERY_CAPS` / `CAPS_MANIFEST` 可获取当前会话的原生调用与绘制能力。 |
| 完整性校验 | 单帧 `CRC16-CCITT` (`0x1021`) + 整模块 `CRC32` |
| 模块分片传输 | `224 B` 分片（`MODULE_BEGIN` → `MODULE_CHUNK` × N → `MODULE_COMMIT`） |
| 实时联动指令 | `POINTER`（触控坐标）、`SELECT_PREVIEW`、`SET_THEME`、`SET_MODEL_FIELD`、`SET_XRAY`（最多 24 个布局框）、`SET_PLAYBACK` |
| 设备遥测回传 | `MODULE_STATUS`（`ok` / `load_ms` / `free_heap`）、周期 `TELEMETRY`（`fps` / `free_heap` / `reloads`）、`LOG` |

---

## 实机截图

<table>
  <tr>
    <td width="50%">
      <img src="docs/assets/demo-3d-exploded.png" alt="3D 爆炸视图与 ESP32-C3 仪表盘实时同步" />
      <p align="center"><b>3D 爆炸视图 &amp; 实机 HUD 联动</b><br />右侧实时展开 20 层 UI 结构，ESP32-C3 同步运行同一份 <code>4800 RPM</code> 模块。</p>
    </td>
    <td width="50%">
      <img src="docs/assets/demo-live-edit.png" alt="Rust 代码实时编辑与浅色主题同步" />
      <p align="center"><b>语义 ColorToken &amp; 浅色主题同步</b><br />修改 <code>Row</code> / <code>Button</code> / <code>ColorToken</code> 并切换 Light 主题，双端即时生效。</p>
    </td>
  </tr>
  <tr>
    <td colspan="2" align="center">
      <img src="docs/assets/demo-animated-dial.png" alt="Smart Dial 声明式属性动画演示" width="72%" />
      <p align="center"><b>声明式属性动画（<code>animated</code> / <code>smooth_t</code>）</b><br />温度数值与按钮圆角平滑过渡，在 Web 与 ESP32-C3 上保持一致。</p>
    </td>
  </tr>
</table>

---

## ESP32-C3 上的固件与模块体积

在 [board.rs](firmware/esp32c3/src/board.rs) 中设置 `DEVICE_NAME` 可自定义开发板名称；启动画面、蓝牙广播和 Live 握手均使用该名称。开启蓝牙时请控制在 29 字节 UTF-8 以内，纯 USB 模式上限为 48 字节。Studio 通过服务 UUID 发现蓝牙设备，并显示当前连接上报的名称。

参考板使用 128×128 RGB565 屏，无 PSRAM。下表是接入 Flash 暂存之前的基线，记录 Rust 1.100.1、`riscv32imc-unknown-none-elf`、`opt-level = "z"` 和 `lto = "fat"` 下由 espflash 4.7.0 生成的应用镜像。所有版本都保留完整软件绘制。链接路径和工具链可能造成小幅差异。

| 固件中可用的原生调用 | USB + BLE | 纯 USB |
| --- | ---: | ---: |
| 默认开放版，含全部 `mirui` 调用 | 3,255,472 B | 3,032,448 B |
| 开放版加 `mirx` 脚本接口 | 3,391,408 B | 3,160,432 B |
| 13 个示例合用的 188 个 `mirui` 调用 | 2,219,872 B | 1,986,000 B |
| 四个 ESP 示例合用的 54 个 `mirui` 调用 | 2,099,648 B | 1,871,056 B |

四示例双链路版本比默认版少 **1,155,824 B**。下表列出测试所用的完整模块及设备返回的布局节点数。模块通过 Live 单独传输。修改示例后，包长和所需调用都可能变化。

| 示例 | `.mirx` 包长 | 布局节点 |
| --- | ---: | ---: |
| Smart Dial | 5,608 B | 13 |
| Pocket HUD | 6,948 B | 20 |
| Radar Pulse | 5,192 B | 9 |
| Wave Scope | 5,012 B | 9 |

32 KiB 帧缓冲常驻 32 字节对齐的静态 BSS（零堆分配），热点光栅与布局函数放入紧凑 `.rwtext` IRAM（约 17–20 KiB），双链路和纯 USB 固件分别分配 216 KiB 和 208 KiB 堆（主栈余量均超过 36 KiB），字体缓存上限分别为 16 KiB 和 24 KiB。`VmLimits::mcu_standard()` 允许 512 个值栈槽，每个模块的字符串和向量各有 8 KiB 预算。超过 2,048 条指令的模块直接从已校验的缓冲区执行。

参考板识别到随固件提供的分区表并成功打开存储后，握手上报单个 MIRX 应用上限 **128 KiB**。16 KiB 以内的包优先用 RAM，较大的包直接分块写入空闲 Flash 槽。VM 从映射的字节执行，旧版本保留至候选预览成功出帧。Flash 用于热更新的暂存，重启后设备回到等待连接界面。

存储不可用时，设备只接收 RAM 包，握手上限为 **64 KiB**。两种路径都需要给界面和运行时留出足够堆空间。单个函数最多 2,048 条指令，整包最多 32,768 条，控制流校验临时空间最多 12 KiB。

在 Studio 打开 **Pace**，128 × 128 屏幕可选 **Pace Mini**。点计时器上方的 **Activity**，打开第二条记录 **Hill repeats**，再点 **Use 41m** 就能把目标设为 41 分钟。宽屏左侧保留码表和控制按钮，右侧可查看列表、训练详情和编辑目标。两个预览共享同一次跑步的数据。

四示例固件在冷启动后首次握手时，双链路版通过 BLE 上报的可用堆为 177,316 B，纯 USB 版为 190,340 B。这是加载首个模块前的快照，无法据此推算重载峰值。

### 内置 ESP32-C3 裁剪选表与自定义 `mircc link` 选表

为了让开启蓝牙的参考固件稳妥装入 4 MiB ESP32-C3 的 `factory` 分区（`3,801,088 B`），固件默认通过 [esp32c3_profile.rs](firmware/esp32c3/src/esp32c3_profile.rs)（启用 `--features audio` 时切换为 [esp32c3_audio_profile.rs](firmware/esp32c3/src/esp32c3_audio_profile.rs)）装入 **2,792 / 3,616** 个 `mirui` 原生调用 —— 完整保留 `TextInput`、全部嵌入式控件、布局/样式/动画/Canvas/页面导航接口以及全部 18 个 Studio 与 Playground 预设，仅裁去面向桌面的重型组件（`CodeEditor`、`Table`、`TreeView`、`SplitPane`、`Popover`、`Scrollbar`、`HelpBar`、`ListSelection`、`Clipboard`、`DragDrop`、桌面 `TextDocument`/`TextEditing`、`KeyboardState`/`FocusScope` 与 `TextPath`）。

升级 `vendor/mirui` 后，可用脚本重新生成并校验全部预设覆盖率：

```bash
MIRCC=/path/to/mircc node scripts/generate-esp32c3-profile.mjs
mircc inspect firmware/esp32c3/src/esp32c3_profile.rs
```

若设备只运行一组固定模块、希望进一步缩小固件体积（或将 `[profile.release]` 改为 `opt-level = "s"`），把编译产物放入 `dist/`，在仓库根目录用与固件依赖同版本的 `mircc` 生成最小选表：

```bash
mircc link dist/*.mirx -o firmware/esp32c3/src/device.rs
mircc inspect firmware/esp32c3/src/device.rs
```

在 [firmware/esp32c3/src/main.rs](firmware/esp32c3/src/main.rs) 中将 `ESP32C3_PROFILE` 改为 `include!("device.rs")`（或在 Flash 大于 4 MiB 的板卡上改回 `live.attach(&mut app)` 获得全量开放宿主），保留下方的校验和 VM 预算，再按快速开始中的步骤构建固件。

```rust
let vm = live.attach_with_profile(&mut app, include!("device.rs"));
```

原有编号和命名空间指纹保持不变。只用到已选调用的新模块可以直接加载。增加调用或更新接口定义后，重新生成选表并构建固件。连接后 Studio 会读取实际安装的调用，遇到缺失调用时仍可在浏览器本地预览。

读取 `.mirx` 包本身不需要开放 `mirx` 脚本接口。默认开放版若需提供该接口，在 `firmware/esp32c3/` 下执行 `cargo build --locked --release --features mirvm/mirx-api`。使用选表的固件则按模块的实际导入生成对应调用。

---

## ESP32-S31 Mosaico 全量开放宿主固件（`firmware/esp32s31-mosaico/`）

面向双核 320 MHz **ESP-Mosaico（ESP32-S31）** 开发板（480×480 CO5300 80 MHz QSPI AMOLED、CST9220 电容触控、16 MB Flash、16 MB 250 MHz Octal PSRAM、硬件 2D PPA、板载 ES8311 + NS4150B 扬声器）：

- **全量开放宿主**：同时内置完整 `mirui`、`mirui_audio`、`mirui_sprite_stack`（`SpriteStack` / `StackViewport` / `HeightField`）与 `mirx` 命名空间，单包上限 1 MiB，Studio 全部预设（含 `Pace`、`Flight PID`、`Marble`、`Nearby`）开箱即热推。
- **2x HiDPI 视网膜渲染**：逻辑 `240×240` 以 2x 缩放到 `480×480` 物理屏，Core 1 零拷贝双缓冲 80 MHz QSPI DMA 刷屏 + 硬件 PPA Fill/Blend + 96 KiB A8 SDF 字形缓存 + 内置 Geist 与 MiSans 中文字体。
- **板载 ES8311 音频输出**：16 kHz 8 声部 `AudioMixer` 经 `I2S0`（`MCLK=GPIO54`、`BCLK=GPIO37`、`WS=GPIO49`、`DOUT=GPIO52`、`PA_CTRL=GPIO45`、`I2C0 0x19`）直驱板载扬声器。
- **USB-HS Live-Link 与免按键 DFU**：抢占式 480 Mbps USB-OTG CDC-ACM（`PID 0x3032`），支持 `\x00MIRUI_BOOT\x00` 或长按 AI 侧键 1.5s 进入下载模式（`firmware/esp32s31-mosaico/flash_live.py --build`）。

---

## 适配其他芯片或平台

1. 使用 `mirui::surface::framebuf::FramebufSurface` 连接显示驱动。参考板在提交显示区域时叠加 X-Ray 布局框，复用一行像素的缓冲。
2. 对字节流实现 `mirui_live::wire::ByteStream` 并用 `CobsLink` 封装。将链路交给 `mirui_live::device::LiveHost`，在主循环调用 `live.tick(&mut app, now_ns)`（专用预览宿主可调用 `LivePreview::tick(&mut live, now_ns)`）。双链路需要为每个端口维护独立的解码状态。

参见 [ESP32-C3 应用入口](firmware/esp32c3/src/main.rs)、[双链路](firmware/esp32c3/src/dual.rs)、[BLE](firmware/esp32c3/src/ble.rs)、[显示驱动](firmware/esp32c3/src/board.rs)，以及 [ESP32-S31 Mosaico 开放宿主入口](firmware/esp32s31-mosaico/src/main.rs)。

---

## 快速开始

### 环境准备

- Rust 工具链（编译 ESP32-C3 固件需 `rustup target add riscv32imc-unknown-none-elf`；未设 `MIRUI_WASM_DIR` 需现场编译 Playground WASM 时另需 `wasm32-unknown-unknown` 与 [`trunk`](https://trunkrs.dev/)）
- [`espflash`](https://github.com/esp-rs/espflash)（仅烧录 ESP32 硬件时需要）
- [`bun`](https://bun.sh/)（或 Node.js / npm）用于构建 `studio/`

### 1. 构建 Web Studio（输出到 `web/`）

`bun run build` 会自动通过 `scripts/init-mirui-submodule.sh` 拉取 `vendor/mirui` 稀疏子模块（共享 `docs/.vitepress/theme` 与通用预设），并通过 `scripts/prepare-playground-wasm.sh` 准备同版本 `mirui-mirvm-playground` WASM（可设置 `MIRUI_WASM_DIR=/path/to/play-vm` 复用本地产物，或安装 [`trunk`](https://trunkrs.dev/) + `wasm32-unknown-unknown` 由脚本从 `vendor/mirui` 自动编译）：

```bash
cd studio
bun install
bun run test
bun run build
```

可选构建期参数（在 `studio/vite.config.js` 中静态裁剪，关闭项自动 tree-shake）：

- `VITE_LIVE_BRIDGE=1|0`：是否打入本地 Bridge (WS) 传输（默认 `1`）
- `VITE_LIVE_COMPACT_PRESETS=1|0`：是否打入 7 个紧凑 `128×128` 预设（默认 `1`）
- `VITE_LIVE_INITIAL_PRESET=<id>`：覆盖默认打开的预设（默认 `compact_hud`，关闭紧凑预设时默认 `telemetry`）

### 2. 烧录 ESP32-C3 参考固件（可选，不插板子也可独立在浏览器体验）

以下命令均从仓库根目录执行。Bridge 和固件与 Studio 主题共用同一版本的源码。`--rust` 会在稀疏检出中增加编译所需的 Rust 目录。

```bash
bash scripts/init-mirui-submodule.sh --rust
cd firmware/esp32c3
cargo build --release
espflash flash --flash-mode qio --flash-freq 80mhz --partition-table partitions.csv --target-app-partition factory target/riscv32imc-unknown-none-elf/release/mirui-live-esp32c3
```

**ESP32-S31 Mosaico**（需 `rustup target add riscv32imafc-unknown-none-elf`）：

```bash
bash scripts/init-mirui-submodule.sh --rust
cd firmware/esp32s31-mosaico
python3 flash_live.py --build
```

4 MiB 参考板使用随附的分区表。NVS 和 PHY 位置保持不变，`0x10000..0x3b0000` 留给固件，尾部划出元数据区和两个 128 KiB 数据槽。其他板子更换分区前，请核对原布局并备份相应区域中的数据。

合并镜像只用于空白板。更新已有设备时用上面的 ELF 命令，整段写入合并镜像会覆盖引导区与应用之间的数据。

默认固件同时支持 USB 和 BLE。只用 USB 时，在 `firmware` 目录执行 `cargo build --release --no-default-features`。

USB 和蓝牙独立解码。完整的 `Hello` 会将控制权交给发起握手的端口，丢弃未传完的模块，保留正在运行的预览。切回另一端口或断线重连时，先重新握手。32 KiB 帧缓冲常驻静态 BSS；双链路固件分配 216 KiB 堆并给主栈预留至少 32 KiB，纯 USB 版使用 208 KiB 堆。

#### 可选 I²S 音频

在 Studio 打开「三音琴」，点按 C、E 或 G 即可解锁浏览器音频并试听。第二个音比第一个晚 80 毫秒响起。

默认固件不占用音频引脚。要在实机播放同一示例，先确认板卡引脚分配和音频模块供电要求，再把外接 Philips I²S DAC 或功放的 BCLK、WS、DIN 分别接到 GPIO0、GPIO1、GPIO10 并共地。在 `firmware/esp32c3/` 下执行 `cargo build --release --features audio`，仅用 USB 时加 `--no-default-features`。

开启后设备会提供 `mirui_audio`。后端以 16 kHz 混合 4 个声部，左右声道输出相同的 16 位有符号采样。2 KiB DMA 缓冲区可容纳 32 毫秒音频。示例直接调用 `AudioHandle::tone`，音效库默认为空。按编号播放音效时，在 `firmware/esp32c3/src/audio.rs` 的 `BANK` 中定义音效。

### 3. 启动桥接服务并打开 Studio

```bash
bash scripts/init-mirui-submodule.sh --rust
cd bridge
cargo run --release
```

浏览器打开 **`http://127.0.0.1:4173`**。插入已烧录 `mirui-live-esp32c3` 的开发板后，bridge 会自动识别串口并开始实时同步。

Studio 会从 `HEAD /` 的响应头 `Mirui-Live-Bridge` 读取端口并自动连接。单独运行 Studio 时，选择 **设备 → 本地 Bridge (WS)** 即可手动连接 4174 端口。

Studio 会在发送前核对最终包长和设备实际装入的原生调用。不兼容的模块可以继续在本地预览。打开连接菜单可查看缺失编号或重新查询。设备不支持清单时，只能在校验大小后手动尝试发送。

Bridge 在 `welcome` 中提供数值型 `session`。`query_caps` 携带当前会话和 `request` 编号，`caps_manifest` 原样返回两个编号，另附 `manifest_b64` 或 `error`。保留原始字节可避免 64 位指纹精度丢失。`upload_mirx` 与 `select_preview` 也要携带当前会话编号。

### 查看设备日志

在编辑器下方展开 **设备日志**。设备完成握手后，固件和动态模块的 `mirui::info!`、`mirui::warn!` 等日志会标出级别与目标。可筛选、清空或上翻查看，点击「最新」回到末尾。Studio 按当前会话保留最近 200 条，断开时清空。Bridge 的 `log` 消息包含 `session`、`level` 和 `msg`。

应用可以单独使用 `app.with_log(sink)`。调用 `live.attach(&mut app)` 会额外监听进程日志，保留已有 Sink 与级别设置。使用可信客户端，日志中请勿记录凭据。每个主机预留 728 字节日志缓冲（可存 4 条 180 字节满长消息或更多短消息）并优先传输模块；链路拥塞时优先保留最新记录、写失败延后 250 ms 重试，恢复后汇报丢弃数量。

---

## 仓库目录结构

```text
mirui-live/
├── bridge/            # 可选本地 HTTP (:4173) + WS (:4174) <-> 串口/TCP 桥接（mirui-live host）
├── studio/            # Vue 3 + CodeMirror 6 + WASM mircc/mirvm 工作台（WS / Web Serial / WebHID / BLE）
├── firmware/
│   ├── esp32c3/          # ESP32-C3 + ST7735 参考固件（USB-Serial-JTAG + BLE 5.0 NUS）
│   └── esp32s31-mosaico/ # ESP-Mosaico 480×480 2x HiDPI 开放宿主（USB-HS、PPA、ES8311 音频、SpriteStack）
├── vendor/mirui/      # W-Mai/mirui 浅克隆稀疏子模块（共享主题和 Rust 运行时）
├── scripts/           # 稀疏子模块初始化脚本与 Playground WASM 按需构建脚本
├── docs/assets/       # 架构 SVG 图与实机联调截图
└── .github/workflows/ # CI 自动化检查与多平台 Release 发布流水线
```

---

## 开源协议

[MIT](LICENSE)
