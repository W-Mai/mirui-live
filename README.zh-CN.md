<div align="center">

<img src="docs/assets/logo.svg" alt="mirui-live logo" width="112" />

# mirui-live

**面向 [mirui](https://github.com/W-Mai/mirui) 的零烧录实时 UI 调试工作台与设备热重载运行时。**

在浏览器里直接编辑 Rust 声明式 `ui! {}` 代码，通过 WebAssembly 版 `mircc` 原地编译成仅 **`2.4–6.8 KB`** 的 `.mirx` 字节码包，无需重新烧录固件即可毫秒级推送到真实嵌入式设备运行 —— 同时支持触控交互同步、State/Theme 实时注入、实机 2D X-Ray 线框叠加与 3D 爆炸视图拆解。

[![CI](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml/badge.svg)](https://github.com/W-Mai/mirui-live/actions/workflows/ci.yml)
[![mirui 0.61](https://img.shields.io/badge/mirui-0.61-6F82FF)](https://github.com/W-Mai/mirui)
[![no_std 零分配协议](https://img.shields.io/badge/%E5%8D%8F%E8%AE%AE-no__std%20%7C%20zero--alloc-10B981)](#协议与热重载流程)
[![B站实机演示](https://img.shields.io/badge/Bilibili-%E8%A7%82%E7%9C%8B%E5%AE%9E%E6%9C%BA%E6%BC%94%E7%A4%BA-FB7299?logo=bilibili&logoColor=white)](https://www.bilibili.com/video/BV1cXCJzDE1P/)
[![License: MIT](https://img.shields.io/badge/License-MIT-3B82F6)](LICENSE)

[English](README.md) · [简体中文](README.zh-CN.md)

</div>

> **平台适配说明**：当前仓库内置的参考固件**暂时只适配了 ESP32-C3**（RISC-V、无 PSRAM、SPI ST7735 `128×128` RGB565 屏，双模 **USB-Serial-JTAG + BLE 5.0 NUS**）。但整套底层架构 —— 包括发布在 crates.io 的 [`mirui-live`](https://crates.io/crates/mirui-live)（`#![no_std]` 零分配线协议 + 设备/宿主机适配器）、`.mirx` 字节码容器、`mirvm` 虚拟机与 `mirui` 框架 —— **完全与芯片、操作系统和传输介质解耦**，理论上可以适配**几乎所有 MCU（ESP32-S3 / STM32 / RP2040 等）、RTOS（NuttX / Zephyr / FreeRTOS）以及 Linux `fbdev`/DRM 等嵌入式平台与设备**。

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
| 帧封装 | COBS 编码（`0x00` 帧定界），单帧最大解码负载 `300 B` |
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

## 实测资源占用（ESP32-C3 参考固件）

以下数据均基于 `riscv32imc-unknown-none-elf` Release 固件（`opt-level = "z"`, `lto = "fat"`, 无 PSRAM）的 ELF 段表与 ESP32-C3 实机 `free_heap` 遥测（堆池总预算 `252 KB`）：

### 各演示 Demo 运行时 RAM 与 `.mirx` 模块体积

| Demo | UI 节点数 | `.mirx` 模块体积 | 实机剩余 `free_heap` | 已用动态 Heap | 稳态每帧分配 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| **Blank Starter**（计数器 + 按钮） | 8 | **2.4 KB**（`2,400–2,484 B`） | 90 KB | **~162 KB** | **0 B/f** |
| **ESP32 Smart Dial**（100C 温控动画） | 14 | **5.5 KB**（`5,532–5,616 B`） | 78 KB | **~174 KB** | **0 B/f** |
| **ESP32 Pocket HUD**（4800 RPM 仪表盘） | 21 | **6.8 KB**（`6,948 B`） | 71 KB | **~181 KB** | **0 B/f** |

- **252 KB 动态堆固定开销组成**：`128×128 RGB565` 显存 **32 KB** + `FontManager` 缓存预算上限 **24 KB**（`248 KB` Geist 字体本体直接从 Flash 零拷贝借用）+ VM 沙箱预算（`8 KB` 堆 / `8 KB` 字符串 / 512 栈槽）+ ECS 与 `mirui` 框架底座。
- **单界面增量开销**：Pocket HUD 比 Blank Starter 多 13 个节点和更复杂状态，动态 Heap 仅增加 **~19 KB**。

### Flash 占用说明（万能动态宿主 vs 生产静态编译）

- **万能动态调试宿主（`mirui-live-esp32c3`）**：`espflash` 烧录镜像为 **3.64 MB**（`3,821,600 B`）。原因是为了支持在浏览器中**任意编写代码热更新**，固件完整保留了全量 `mirui` 控件与渲染（~873 KB）、全量 VM Native API 桥接表（~997 KB）、`mirvm` 虚拟机（~670 KB）、`mirx` 解析器（~180 KB）以及 `248 KB` 完整字体，LTO 无法做死代码裁剪。
- **热更新业务模块（`.mirx`）**：单个界面仅 **`2.4–6.8 KB`**。
- **生产静态 AOT 编译（不启用 `mirvm`）**：LTO 会自动裁掉 `mirvm`、近 1 MB 桥接表以及所有未用到的控件和字形，Flash 体积可大幅缩小。

---

## 适配其他芯片 / 平台

由于 `mirui-live` 协议层是纯 `#![no_std]` 零分配实现，且 `mirui` / `mirvm` 不绑定硬件，将 `mirui-live` 移植到其他平台（ESP32-S3、STM32、RP2040、NuttX、Zephyr、Linux `fbdev`/DRM 等）只需要补齐两段极薄的胶水代码：

1. **显示输出（`Surface`）**：用 `mirui::render::FramebufSurface` 接入你的刷屏函数（可选：刷屏时叠加 `XrayState` 即可零额外显存支持实机 2D X-Ray）。
2. **字节流传输**：为你的 UART / USB-CDC / TCP / BLE / HID / RTT 实现 `mirui_live::ByteStream`，并在主循环中驱动 `mirui_live::DeviceServer`。

完整实现可参考 [`firmware/src/main.rs`](firmware/src/main.rs)、[`firmware/src/ble.rs`](firmware/src/ble.rs) 和 [`firmware/src/board.rs`](firmware/src/board.rs)。

---

## 快速开始

### 环境准备

- Rust 工具链（编译 ESP32-C3 固件需 `rustup target add riscv32imc-unknown-none-elf`）
- [`espflash`](https://github.com/esp-rs/espflash)（仅烧录 ESP32 硬件时需要）
- [`bun`](https://bun.sh/)（或 Node.js / npm）用于构建 `studio/`

### 1. 构建 Web Studio（输出到 `web/`）

`bun run build` 会通过 `scripts/init-mirui-submodule.sh` 自动拉取浅克隆稀疏子模块 `vendor/mirui`（仅 `docs/.vitepress/theme` 目录）：

```bash
cd studio
bun install
bun run test
bun run build
```

### 2. 烧录 ESP32-C3 参考固件（可选，不插板子也可独立在浏览器体验）

以下命令均从仓库根目录执行。Bridge 和固件与 Studio 主题共用同一版本的源码。`--rust` 会在稀疏检出中增加编译所需的 Rust 目录。

```bash
bash scripts/init-mirui-submodule.sh --rust
cd firmware
cargo build --release
espflash flash target/riscv32imc-unknown-none-elf/release/mirui-live-esp32c3
```

默认固件同时支持 USB 和 BLE。只用 USB 时，在 `firmware` 目录执行 `cargo build --release --no-default-features`。

USB 和蓝牙独立解码。完整的 `Hello` 会将控制权交给发起握手的端口，丢弃未传完的模块，保留正在运行的预览。切回另一端口或断线重连时，先重新握手。双链路固件分配 276 KiB 堆，给主栈预留至少 32 KiB。纯 USB 版使用 252 KiB 堆。

### 3. 启动桥接服务并打开 Studio

```bash
bash scripts/init-mirui-submodule.sh --rust
cd bridge
cargo run --release
```

浏览器打开 **`http://127.0.0.1:4173`**。插入已烧录 `mirui-live-esp32c3` 的开发板后，bridge 会自动识别串口并开始实时同步。

Studio 会在发送前核对最终包长和设备实际装入的原生调用。不兼容的模块可以继续在本地预览。打开连接菜单可查看缺失编号或重新查询。设备不支持清单时，只能在校验大小后手动尝试发送。

Bridge 在 `welcome` 中提供数值型 `session`。`query_caps` 携带当前会话和 `request` 编号，`caps_manifest` 原样返回两个编号，另附 `manifest_b64` 或 `error`。保留原始字节可避免 64 位指纹精度丢失。`upload_mirx` 与 `select_preview` 也要携带当前会话编号。

---

## 仓库目录结构

```text
mirui-live/
├── bridge/            # 可选本地 HTTP (:4173) + WS (:4174) <-> 串口/TCP 桥接（mirui-live host）
├── studio/            # Vue 3 + CodeMirror 6 + WASM mircc/mirvm 工作台（WS / Web Serial / WebHID / BLE）
├── firmware/          # ESP32-C3 + ST7735 参考固件（USB-Serial-JTAG + BLE 5.0 NUS，mirui-live device）
├── vendor/mirui/      # W-Mai/mirui 浅克隆稀疏子模块（共享主题和 Rust 运行时）
├── scripts/           # 稀疏子模块初始化与更新脚本
├── docs/assets/       # 架构 SVG 图与实机联调截图
└── .github/workflows/ # CI 自动化检查与多平台 Release 发布流水线
```

---

## 开源协议

[MIT](LICENSE)
