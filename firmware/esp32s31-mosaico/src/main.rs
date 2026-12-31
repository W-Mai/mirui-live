//! ESP-Mosaico (ESP32-S31) 480x480 AMOLED Touch `mirui-live` Open-Host Firmware.
//!
//! Full hardware performance stack:
//! - Dual-Core 320 MHz RISC-V (`riscv32imafc`):
//!   * Core 0: `mirui` + `mirvm` (`-Os` + `.rwtext` IRAM), CST9220 capacitive touch,
//!     and preemptive High-Speed 480 Mbps USB-OTG CDC-ACM Live-Link (`PID 0x3032`)
//!   * Core 1: Dedicated zero-copy `FramebufSurface::ping_pong` (`PixelTransport`)
//!     80 MHz QSPI ping-pong AXI-GDMA display flush + on-the-fly 2D X-Ray compositor
//! - 16 MB Octal/Hex PSRAM @ 250 MHz (`MPLL 500 MHz`) with zero-copy ping-pong 480x480 buffers
//! - Full `mirvm::NativeProfile::default()` (all 3,832 Mirui widgets & APIs in 16 MB Flash)
//! - Declarative `[HapticFeedback]` + 1.5s AI button or `\x00MIRUI_BOOT\x00` zero-button DFU

#![no_std]
#![no_main]

extern crate alloc;

mod audio;
mod board;
mod camera;
mod nand;
mod ppa_renderer;
mod sensors;
mod splash;
mod subboard;
mod usb_stream;

use alloc::rc::Rc;
use core::cell::{RefCell, UnsafeCell};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use esp_alloc::MemoryCapability;
use esp_hal::{
    clock::{ClockConfig, CpuClock, ll::MpllClkConfig},
    delay::Delay,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pin, Pull},
    psram::{Psram, PsramConfig},
    system::{CpuControl, Stack},
    timer::timg::TimerGroup,
};
use mirui::app::StepOutcome;
use mirui::app::plugin::{Plugin, PluginContext};
use mirui::app::plugins::PersistencePlugin;
use mirui::app::power::{PowerLevel, PowerPolicy};
use mirui::core::cache::MaxSize;
use mirui::ecs::{FrameTimings, World};
use mirui::prelude::*;
use mirui::render::font::{Font, FontManager, FontToken};
use mirui::render::texture::ColorFormat;
use mirui::render::{RenderError, SwQuality, SwRendererFactory};
use mirui::surface::framebuf::FramebufSurface;
use mirui::surface::transport::{PixelTransport, TransferFrame};
use mirui::surface::{DisplayRotation, InputEvent, SafeAreaInsets};
use mirui::text::TextEngine;
use mirui_live::device::{LiveHost, LiveLimits, LivePreview, ModelSyncMode};
use mirui_live::wire::{
    CobsLink, DEFAULT_MAX_ENCODED_FRAME, DeviceShell, FirmwareMeta, ShellFittings, ShellKind,
    XrayState,
};
use mirui_mosaico::{
    DEFAULT_BRIGHTNESS, MicControl, MosaicoApi, MosaicoBackend, MosaicoPlugin, MosaicoSlotInput,
    MosaicoTelemetry, SlotControl,
};
use mirui_sprite_stack::{SpriteStackApi, SpriteStackPlugin};
use mirvm::{VerifyLimits, VmLimits, VmRuntime};
use static_cell::ConstStaticCell;

use audio::{AUDIO_RX_RESTARTS, AUDIO_TX_RESTARTS, Speaker};
use board::{
    BoardVariant, ButtonAction, FB_BYTES, HIDPI_SCALE, HapticMotor, LCD_H, LCD_W, SideButton,
    TE_LOCKS, TE_TIMEOUTS, TE_WAIT_US, clock_ns, enable_vcc_3v3_soft_start, init_co5300, init_i2c0,
    init_touch_on_i2c, now_ms, now_us,
};
use mirui_live_esp32s31_mosaico::pure::{MAX_FLUSH_Y_BANDS, PanelYBand, merge_panel_y_bands};
use nand::{NandKvStorage, NandPinStore, Spi2Nand};
use ppa_renderer::{
    EspPpaBlitter, PPA_BLEND_CALLS, PPA_BLEND_PX, PPA_FILL_CALLS, PPA_FILL_PX, PPA_FILL_US,
    PPA_SRM_CALLS, PPA_SRM_PX, PPA_SRM_US, PpaEngine,
};
use sensors::{BoardSensors, ImuGesture};
use subboard::{SlotBus, SubboardManager, SubboardPins, format_slot_change};
use usb_stream::{
    clear_download_boot_flag, is_usb_online, reboot_to_bootloader, start_usb_live_stream,
};

esp_bootloader_esp_idf::esp_app_desc!();

const DEVICE_NAME: &str = "ESP32-S31 Mosaico";
const UI_FONT_MIRX: &[u8] = include_bytes!("../assets/ui_geist.mirx");
const FALLBACK_CJK_MIRX: &[u8] = include_bytes!("../assets/misans_ui.mirx");

static CORE1_STACK: ConstStaticCell<Stack<8192>> = ConstStaticCell::new(Stack::new());

/// Lock-free single-slot Core 0 -> Core 1 zero-copy asynchronous QSPI display queue.
///
/// Backed by `mirui`'s native `FramebufSurface::ping_pong` (`BackbufferPersistence::DoubleBuffered`):
/// Core 0 renders Frame N+1 directly into slot B while Core 1 flushes slot A over 80 MHz QSPI DMA
/// with ZERO `memcpy`. ESP32-S31's shared L1 D-Cache keeps PSRAM coherent across both cores.
struct FlushJob {
    ptr: *const u8,
    len: usize,
    bands: [PanelYBand; MAX_FLUSH_Y_BANDS],
    band_count: u8,
    rotation: DisplayRotation,
    xray: XrayState,
}

struct AsyncFlushQueue {
    lcd_ready: AtomicBool,
    busy: AtomicBool,
    desired_power: AtomicU8,
    desired_brightness: AtomicU8,
    job: UnsafeCell<FlushJob>,
    last_wait_us: AtomicU32,
    last_c1_flush_us: AtomicU32,
    last_dirty_px: AtomicU32,
    boot_lcd_ready_ms: AtomicU32,
    boot_first_flush_ms: AtomicU32,
}

unsafe impl Sync for AsyncFlushQueue {}

static FLUSH_Q: AsyncFlushQueue = AsyncFlushQueue {
    lcd_ready: AtomicBool::new(false),
    busy: AtomicBool::new(false),
    desired_power: AtomicU8::new(PowerLevel::Active as u8),
    desired_brightness: AtomicU8::new(DEFAULT_BRIGHTNESS),
    job: UnsafeCell::new(FlushJob {
        ptr: core::ptr::null(),
        len: 0,
        bands: [PanelYBand::EMPTY; MAX_FLUSH_Y_BANDS],
        band_count: 0,
        rotation: DisplayRotation::Deg0,
        xray: XrayState::empty(),
    }),
    last_wait_us: AtomicU32::new(0),
    last_c1_flush_us: AtomicU32::new(0),
    last_dirty_px: AtomicU32::new(0),
    boot_lcd_ready_ms: AtomicU32::new(0),
    boot_first_flush_ms: AtomicU32::new(0),
};

#[derive(Clone)]
struct EspMosaicoBackend {
    revision: &'static str,
    speaker: Speaker,
    haptic: Rc<RefCell<HapticMotor>>,
    status_led: Rc<RefCell<Option<Output<'static>>>>,
    pwr_sw: Rc<RefCell<Output<'static>>>,
    subboards: Rc<RefCell<Option<SubboardManager>>>,
    pending_slot_ctl: Rc<RefCell<Option<SlotControl>>>,
}

impl MosaicoBackend for EspMosaicoBackend {
    fn board_revision(&self) -> &'static str {
        self.revision
    }
    fn set_brightness(&mut self, brightness: u8) {
        FLUSH_Q
            .desired_brightness
            .store(brightness, Ordering::Release);
    }
    fn set_volume(&mut self, volume: u8) {
        self.speaker.set_volume(volume);
    }
    fn set_muted(&mut self, muted: bool) {
        self.speaker.set_muted(muted);
    }
    fn haptic_pulse(&mut self, duration_ms: u16) {
        self.haptic.borrow_mut().pulse(u64::from(duration_ms));
    }
    fn set_led(&mut self, on: bool) {
        if let Some(led) = self.status_led.borrow_mut().as_mut() {
            // v1.0 status LED on GPIO3 is active-low.
            if on {
                led.set_low();
            } else {
                led.set_high();
            }
        }
    }
    fn request_power_off(&mut self) {
        // SAM8108 power switch on GPIO57 is open-drain active-low.
        self.pwr_sw.borrow_mut().set_low();
    }
    fn sync_mic(&mut self, control: MicControl) {
        self.speaker.sync_mic(control);
    }
    fn sync_slots(&mut self, control: SlotControl) {
        if let Some(sb) = self.subboards.borrow_mut().as_mut() {
            sb.sync_control(control);
        } else {
            *self.pending_slot_ctl.borrow_mut() = Some(control);
        }
    }
}

/// Bridges `App` [`PowerLevel`] transitions on Core 0 to the CO5300 AMOLED panel on Core 1.
struct MosaicoPowerPlugin;

impl Plugin for MosaicoPowerPlugin {
    fn build(&mut self, _app: &mut PluginContext<'_>) {}

    fn on_power_level(&mut self, _world: &mut World, _old: PowerLevel, new: PowerLevel) {
        FLUSH_Q.desired_power.store(new as u8, Ordering::Release);
    }
}

struct Core1Transfer {
    ptr: Option<core::ptr::NonNull<u8>>,
    len: usize,
}

impl Drop for Core1Transfer {
    fn drop(&mut self) {
        if self.ptr.is_some() {
            while FLUSH_Q.busy.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    }
}

struct Core1QspiTransport {
    xray: Rc<RefCell<XrayState>>,
}

impl PixelTransport<&'static mut [u8]> for Core1QspiTransport {
    type Transfer = Core1Transfer;

    #[inline]
    fn buffer_slice<'a>(buf: &'a &'static mut [u8]) -> &'a [u8] {
        buf
    }

    #[inline]
    fn buffer_slice_mut<'a>(buf: &'a mut &'static mut [u8]) -> &'a mut [u8] {
        buf
    }

    fn start(
        &mut self,
        buf: &'static mut [u8],
        frame: TransferFrame<'_>,
    ) -> Result<Self::Transfer, (&'static mut [u8], RenderError)> {
        while FLUSH_Q.busy.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        let (bands, band_count) = merge_panel_y_bands(frame.regions, frame.rotation, LCD_W, LCD_H);
        let suspended = FLUSH_Q.desired_power.load(Ordering::Acquire) >= PowerLevel::Standby as u8;
        // Convert the exclusive `'static` `&mut [u8]` into a raw pointer with read-write
        // provenance before publishing `busy = true` so no live `&mut [u8]` exists while
        // Core 1 and Core 0 (`transfer_slice`) perform concurrent shared reads.
        let len = buf.len();
        let raw_ptr = (buf as *mut [u8]).cast::<u8>();
        if band_count > 0 && !suspended {
            let xray = *self.xray.borrow();
            let rotation = frame.rotation;
            let dirty_px: u32 = bands[..band_count]
                .iter()
                .map(|b| u32::from(LCD_W) * u32::from(b.height()))
                .sum();
            // SAFETY: `busy == false` guarantees Core 1 is idle. `raw_ptr..raw_ptr + len`
            // originates from a `'static` PSRAM framebuffer whose `&mut` borrow has been
            // surrendered above and will not be reconstructed until `wait()` / `Drop`
            // observes `busy == false` with `Acquire`.
            unsafe {
                *FLUSH_Q.job.get() = FlushJob {
                    ptr: raw_ptr as *const u8,
                    len,
                    bands,
                    band_count: band_count as u8,
                    rotation,
                    xray,
                };
            }
            FLUSH_Q.last_dirty_px.store(dirty_px, Ordering::Relaxed);
            FLUSH_Q.busy.store(true, Ordering::Release);
        }
        Ok(Core1Transfer {
            ptr: core::ptr::NonNull::new(raw_ptr),
            len,
        })
    }

    fn wait(
        &mut self,
        mut transfer: Self::Transfer,
    ) -> Result<&'static mut [u8], (&'static mut [u8], RenderError)> {
        let t0 = now_us();
        while FLUSH_Q.busy.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        FLUSH_Q
            .last_wait_us
            .store(now_us().saturating_sub(t0) as u32, Ordering::Relaxed);
        let ptr = transfer.ptr.take().expect("Core1Transfer ptr");
        // SAFETY: `busy == false` (`Acquire`) synchronizes with Core 1's final read, and
        // consuming `transfer` guarantees no shared `&[u8]` from `transfer_slice` remains
        // alive when we reconstruct the unique `'static` `&mut [u8]`.
        Ok(unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr(), transfer.len) })
    }

    #[inline]
    fn is_done(&self, _transfer: &Self::Transfer) -> bool {
        !FLUSH_Q.busy.load(Ordering::Acquire)
    }

    #[inline]
    fn transfer_slice<'a>(transfer: &'a Self::Transfer) -> Option<&'a [u8]> {
        let ptr = transfer.ptr?;
        // SAFETY: While `transfer` holds `ptr`, no `&mut [u8]` exists for this framebuffer
        // (until `wait()` consumes `transfer` after Core 1 finishes), and Core 1 only
        // performs shared reads on `ptr..ptr + len`.
        Some(unsafe { core::slice::from_raw_parts(ptr.as_ptr(), transfer.len) })
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Exact dark/light palette matching mirui's Web Playground (`studio`).
fn studio_palette(dark: bool) -> Theme {
    let rgb = Color::rgb;
    let (base, paper, ink, inset, muted, line, blue, green, red) = if dark {
        (
            Theme::dark(),
            rgb(0, 0, 0),
            rgb(236, 236, 240),
            rgb(28, 28, 30),
            rgb(142, 142, 147),
            rgb(56, 56, 62),
            rgb(111, 130, 255),
            rgb(64, 192, 104),
            rgb(240, 88, 96),
        )
    } else {
        (
            Theme::light(),
            rgb(255, 255, 255),
            rgb(30, 32, 36),
            rgb(242, 243, 246),
            rgb(95, 101, 113),
            rgb(212, 215, 221),
            rgb(52, 82, 255),
            rgb(34, 152, 74),
            rgb(216, 56, 68),
        )
    };
    base.with_many([
        (ColorToken::Surface, paper),
        (ColorToken::OnSurface, ink),
        (ColorToken::SurfaceVariant, inset),
        (ColorToken::OnSurfaceVariant, muted),
        (ColorToken::Outline, line),
        (ColorToken::Primary, blue),
        (ColorToken::Success, green),
        (ColorToken::Error, red),
        (
            ColorToken::Secondary,
            if dark { rgb(43, 45, 51) } else { ink },
        ),
        (ColorToken::OnSecondary, rgb(247, 247, 248)),
        (
            ColorToken::OnPrimary,
            if dark { rgb(14, 15, 17) } else { paper },
        ),
    ])
}

#[esp_hal::main]
fn main() -> ! {
    clear_download_boot_flag();

    // 320 MHz dual-core RISC-V + 500 MHz MPLL (enables 250 MHz Octal PSRAM!).
    let mut clk = ClockConfig::from(CpuClock::_320MHz);
    clk.mpll_clk = Some(MpllClkConfig::_500);
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(clk));
    // `Instant::now()` requires `SYSTIMER` initialized by `esp_hal::init` first.
    let boot_t0_ms = now_ms();

    // Start preemptive High-Speed USB-OTG CDC-ACM FIRST so `\x00MIRUI_BOOT\x00` always works.
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);
    let usb_stream = start_usb_live_stream(peripherals.FROM_CPU_INTR2, peripherals.USB_HS);

    // 48 KiB fast internal HP SRAM heap (leaving >= 40 KiB HP SRAM `.stack`
    // + ~220 KiB `.rwtext` zero-wait-state mirvm/rasterizer/paint/line/SDF kernel)
    // plus remaining ~8 MiB of 250 MHz Octal PSRAM.
    esp_alloc::heap_allocator!(size: 48 * 1024);
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    // 128-byte aligned for ESP32-S31 PSRAM DMA2D / PPA / AXI GDMA cache-line requirements.
    const PPA_BG_SCRATCH_BYTES: usize = 128 * 1024;
    let fb_stride_aligned = (FB_BYTES + 127) & !127;
    let cam_dma_aligned = (camera::CAM_DMA_BYTES + 127) & !127;
    let heap_offset = fb_stride_aligned * 2 + PPA_BG_SCRATCH_BYTES + cam_dma_aligned;
    assert_eq!(
        (psram_ptr as usize) & 127,
        0,
        "PSRAM base must be 128-byte aligned for ESP32-S31 PPA DMA2D"
    );
    assert!(psram_len > heap_offset + 256 * 1024);
    let psram_range = (psram_ptr as usize)..(psram_ptr as usize + psram_len);

    // Zero-copy ping-pong 480x480 native little-endian `RGB565` framebuffers, PPA blend
    // scratchpad, and 640x480 DVP camera DMA buffer in 250 MHz Octal PSRAM.
    // SAFETY: `psram_ptr..psram_ptr + psram_len` is initialized static Octal PSRAM checked
    // above to exceed all four buffers plus >= 256 KiB heap margin. Each slice occupies a
    // strictly disjoint 128-byte-aligned subrange, and `HEAP` begins at `heap_offset`.
    let fb_a: &'static mut [u8] = unsafe { core::slice::from_raw_parts_mut(psram_ptr, FB_BYTES) };
    let fb_b: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(psram_ptr.add(fb_stride_aligned), FB_BYTES) };
    let ppa_bg_scratch: &'static mut [u8] = unsafe {
        core::slice::from_raw_parts_mut(psram_ptr.add(fb_stride_aligned * 2), PPA_BG_SCRATCH_BYTES)
    };
    let cam_dma_buf: &'static mut [u8] = unsafe {
        core::slice::from_raw_parts_mut(
            psram_ptr.add(fb_stride_aligned * 2 + PPA_BG_SCRATCH_BYTES),
            camera::CAM_DMA_BYTES,
        )
    };

    // Hardware ESP32-S31 PPA 2D Fill, SRM, and Blend engine shared across `LivePreview::rebuild`.
    let ppa_engine = Rc::new(RefCell::new(PpaEngine::new(
        peripherals.PPA,
        peripherals.DMA2D_TX_CH0,
        peripherals.DMA2D_TX_CH1,
        peripherals.DMA2D_RX_CH0,
        peripherals.DMA_AXI_CH2,
        ppa_bg_scratch,
        psram_range,
    )));
    let (ppa_rgba_srm, ppa_rgba_blend) = ppa_engine.borrow().rgba8888_caps();

    fb_a.fill(0);
    fb_b.fill(0);

    unsafe {
        esp_alloc::HEAP.add_region(esp_alloc::HeapRegion::new(
            psram_ptr.add(heap_offset),
            psram_len - heap_offset,
            MemoryCapability::External.into(),
        ));
    }

    // Power rails + automatic eFuse v1.0 / v1.2 board detection.
    let pwr_sw = Rc::new(RefCell::new(Output::new(
        peripherals.GPIO57,
        Level::High,
        OutputConfig::default().with_drive_mode(esp_hal::gpio::DriveMode::OpenDrain),
    )));
    let mut vcc_en = Output::new(peripherals.GPIO60, Level::High, OutputConfig::default());
    enable_vcc_3v3_soft_start(&mut vcc_en);
    let boot_vcc_ms = now_ms().saturating_sub(boot_t0_ms) as u32;

    let variant = BoardVariant::detect();
    let (lcd_scl, lcd_rst) = if variant.is_v1_0() {
        (peripherals.GPIO44.degrade(), peripherals.GPIO42.degrade())
    } else {
        (peripherals.GPIO42.degrade(), peripherals.GPIO44.degrade())
    };

    // Launch Core 1 (320 MHz APP CPU) as our dedicated zero-copy 80 MHz QSPI DMA display engine!
    // Core 0 immediately runs NAND + audio + App mount + Frame 0 render in parallel with Core 1's
    // ~290 ms CO5300 init so Frame 0 flushes onto the AMOLED the instant CO5300 comes ready.
    let spi3 = peripherals.SPI3;
    let dma_ch = peripherals.DMA_AXI_CH0;
    let d0 = peripherals.GPIO36.degrade();
    let d1 = peripherals.GPIO51.degrade();
    let d2 = peripherals.GPIO35.degrade();
    let d3 = peripherals.GPIO9.degrade();
    let cs_pin = peripherals.GPIO50.degrade();
    let te_pin = peripherals.GPIO43.degrade();
    let mut cpu_control = CpuControl::new(peripherals.CPU_CTRL);
    let _core1_guard = cpu_control
        .start_app_core(CORE1_STACK.take(), move || {
            let mut lcd = init_co5300(
                spi3, dma_ch, lcd_scl, d0, d1, d2, d3, cs_pin, lcd_rst, te_pin,
            );
            let mut applied_power = PowerLevel::Active;
            let mut applied_brightness = FLUSH_Q.desired_brightness.load(Ordering::Acquire);
            let ready_now = now_ms();
            lcd.mark_ready(applied_brightness, ready_now);
            FLUSH_Q.boot_lcd_ready_ms.store(
                ready_now.saturating_sub(boot_t0_ms) as u32,
                Ordering::Release,
            );
            FLUSH_Q.lcd_ready.store(true, Ordering::Release);
            loop {
                let desired = PowerLevel::from_u8(FLUSH_Q.desired_power.load(Ordering::Acquire))
                    .unwrap_or(PowerLevel::Active);
                if desired != applied_power {
                    lcd.apply_power_level(desired, now_ms());
                    applied_power = desired;
                }
                let now = now_ms();
                let desired_br = FLUSH_Q.desired_brightness.load(Ordering::Acquire);
                if desired_br != applied_brightness {
                    lcd.set_brightness(desired_br, now);
                    applied_brightness = desired_br;
                }
                lcd.tick_brightness(now);
                if FLUSH_Q.busy.load(Ordering::Acquire) {
                    // SAFETY: Core 0 surrendered its `&'static mut [u8]` before publishing
                    // `busy = true` (`Release`) and will not reconstruct `&mut` until
                    // `wait()` / `Drop` observes `busy == false` (`Acquire`). Both Core 1
                    // and Core 0 (`transfer_slice`) perform strictly shared read-only
                    // accesses to `ptr..ptr+len` while `busy == true`.
                    let (fb, bands, band_count, rotation, xray) = unsafe {
                        let r = &*FLUSH_Q.job.get();
                        (
                            core::slice::from_raw_parts(r.ptr, r.len),
                            r.bands,
                            usize::from(r.band_count).min(MAX_FLUSH_Y_BANDS),
                            r.rotation,
                            r.xray,
                        )
                    };
                    if !applied_power.is_suspended() {
                        let t0 = now_us();
                        lcd.flush_bands_with_xray(fb, &bands[..band_count], rotation, &xray);
                        FLUSH_Q
                            .last_c1_flush_us
                            .store(now_us().saturating_sub(t0) as u32, Ordering::Relaxed);
                        lcd.reveal_after_first_frame();
                        let _ = FLUSH_Q.boot_first_flush_ms.compare_exchange(
                            0,
                            now_ms().saturating_sub(boot_t0_ms) as u32,
                            Ordering::Release,
                            Ordering::Relaxed,
                        );
                    }
                    FLUSH_Q.busy.store(false, Ordering::Release);
                } else {
                    core::hint::spin_loop();
                }
            }
        })
        .expect("start Core 1 QSPI worker");

    let haptic = Rc::new(RefCell::new(HapticMotor::new(Output::new(
        peripherals.GPIO8,
        Level::Low,
        OutputConfig::default(),
    ))));
    let mut ai_button = SideButton::new(Input::new(
        peripherals.GPIO7,
        InputConfig::default().with_pull(Pull::Up),
    ));

    mirui::core::time::set_clock(clock_ns);

    let mut limits = LiveLimits::desktop();
    limits.frame_interval_ns = 4_000_000;
    limits.max_module_bytes = 1024 * 1024;
    limits.model_sync = ModelSyncMode::Periodic(200);

    let mosaico_shell = DeviceShell {
        kind: ShellKind::Parametric,
        bezel_insets: [12, 12, 12, 12],
        housing_radius: 46,
        ring_width: 7,
        housing_rgba: [232, 229, 222, 255],
        accent_rgba: [78, 84, 96, 255],
        fittings: ShellFittings::USB_BOTTOM
            .union(ShellFittings::SIDE_BUTTON_RIGHT)
            .union(ShellFittings::SPEAKER_BOTTOM),
    };

    let link = CobsLink::<_, DEFAULT_MAX_ENCODED_FRAME>::new(usb_stream);
    let mut live = LiveHost::new(link)
        .with_device_name(DEVICE_NAME)
        .with_firmware_meta(FirmwareMeta {
            version: env!("CARGO_PKG_VERSION"),
            build: "release",
        })
        .with_screenshot_enabled(true)
        .with_free_heap_fn(|| esp_alloc::HEAP.free())
        .with_theme_resolver(studio_palette)
        .with_shell(mosaico_shell)
        .with_limits(limits)
        .export_api::<MosaicoApi>();

    let pending_input: RefCell<Option<InputEvent>> = RefCell::new(None);
    let transport = Core1QspiTransport {
        xray: live.xray_shared(),
    };
    /// Physical corner radius and straight-edge cover-glass bezel overhang of
    /// ESP-Mosaico's curved AMOLED window (logical px, measured on silicon).
    /// Safe-area insets are derived automatically by `FramebufSurface` from
    /// `screen_insets` and `DisplayContour`.
    const MOSAICO_SCREEN_RADIUS: Fixed = Fixed::from_int(34);
    const MOSAICO_SCREEN_INSETS: SafeAreaInsets = SafeAreaInsets::uniform(Fixed::from_int(1));
    let surface =
        FramebufSurface::ping_pong(fb_a, fb_b, LCD_W, LCD_H, ColorFormat::RGB565, transport)
            .scale(Fixed::from_int(HIDPI_SCALE))
            .screen_radius(MOSAICO_SCREEN_RADIUS)
            .screen_insets(MOSAICO_SCREEN_INSETS)
            .input(|| pending_input.borrow_mut().take())
            .build()
            .expect("480x480 2x HiDPI zero-copy ping-pong FramebufSurface");

    // Decode Studio proportional Geist + CJK fallback fonts once (zero-copy borrowed
    // from 250 MHz PSRAM `.rodata`, cloned cheaply across `LivePreview::rebuild`),
    // then immediately bring up SPI2 NAND + I2C0/ES8311 + App Frame 0 IN PARALLEL with
    // Core 1's CO5300 init (~290 ms) instead of spinning idle on `lcd_ready`.
    let font_limits = &mirx::reader::PayloadLimits::HOST;
    let studio_font = Font::from_mirx_with("Geist Studio", 12, UI_FONT_MIRX, font_limits).ok();
    let fallback_cjk =
        Font::from_mirx_with("MiSans Studio", 12, FALLBACK_CJK_MIRX, font_limits).ok();

    // W25N01GV / GD5F1GQ5 SPI NAND POR (`tPUW <= 10 ms`) is already satisfied after
    // `enable_vcc_3v3_soft_start`'s 20 ms post-ramp settle + font decode.
    let nand = Rc::new(RefCell::new(Spi2Nand::new(
        peripherals.SPI2,
        peripherals.GPIO20,
        peripherals.GPIO21,
        peripherals.GPIO22,
        peripherals.GPIO23,
        peripherals.GPIO24,
        peripherals.GPIO25,
    )));
    let nand_id = nand.borrow().jedec_id();
    let nand_ready = nand.borrow().is_ready();
    let nand_kv = NandKvStorage::open(Rc::clone(&nand));
    if nand_ready {
        live = live.with_pin_store(NandPinStore(Rc::clone(&nand)));
    }
    let boot_nand_ms = now_ms().saturating_sub(boot_t0_ms) as u32;

    let (i2c, i2c0_rec, slot_bus, status_led_pin, _codec_pwr) = if variant.is_v1_0() {
        // v1.0 gates ES8311 CODEC_3V3 via GPIO56 (active-high), status LED on GPIO3 (active-low),
        // and shares I2C0 (GPIO0/GPIO1) between onboard sensors and expansion slots.
        let codec_pwr = Output::new(peripherals.GPIO56, Level::High, OutputConfig::default());
        let led = Output::new(peripherals.GPIO3, Level::High, OutputConfig::default());
        let (raw_i2c, rec) = init_i2c0(
            peripherals.I2C0,
            peripherals.GPIO0.degrade(),
            peripherals.GPIO1.degrade(),
        );
        let i2c = Rc::new(RefCell::new(raw_i2c));
        let slot_bus = SlotBus::Shared(Rc::clone(&i2c));
        (i2c, rec, slot_bus, Some(led), Some(codec_pwr))
    } else {
        // v1.2 ties CODEC_3V3 to VCC_3V3, uses GPIO56/GPIO3 for onboard I2C0, and dedicates
        // I2C1 (GPIO0/GPIO1) to the left/right 2x10P pin-header expansion slots.
        let (raw_i2c, rec) = init_i2c0(
            peripherals.I2C0,
            peripherals.GPIO56.degrade(),
            peripherals.GPIO3.degrade(),
        );
        let i2c = Rc::new(RefCell::new(raw_i2c));
        let slot_bus = SlotBus::dedicated_i2c1(
            peripherals.I2C1,
            peripherals.GPIO0.degrade(),
            peripherals.GPIO1.degrade(),
        );
        (i2c, rec, slot_bus, None, None)
    };
    let status_led = Rc::new(RefCell::new(status_led_pin));

    let speaker = Speaker::new(
        peripherals.FROM_CPU_INTR3,
        Rc::clone(&i2c),
        peripherals.I2S0,
        peripherals.DMA_CH0,
        peripherals.GPIO54,
        peripherals.GPIO37,
        peripherals.GPIO49,
        peripherals.GPIO52,
        peripherals.GPIO40,
        peripherals.GPIO45,
    );

    // Defer slow non-frame-0 peripherals (BMI270 8 KiB config upload, CST9220 touch,
    // dual BMM150, and expansion slots) until right after Frame 0 is queued into PSRAM
    // so Core 1 lights up the AMOLED the instant CO5300 finishes SLPOUT.
    let subboards: Rc<RefCell<Option<SubboardManager>>> = Rc::new(RefCell::new(None));
    let pending_slot_ctl: Rc<RefCell<Option<SlotControl>>> = Rc::new(RefCell::new(None));

    let mosaico_backend = EspMosaicoBackend {
        revision: variant.label(),
        speaker: speaker.clone(),
        haptic: Rc::clone(&haptic),
        status_led: Rc::clone(&status_led),
        pwr_sw: Rc::clone(&pwr_sw),
        subboards: Rc::clone(&subboards),
        pending_slot_ctl: Rc::clone(&pending_slot_ctl),
    };
    let speaker_for_preview = speaker.clone();
    let build_preview = move |host: &mut LiveHost<_>, surface| {
        // At 367 PPI physical (2x Retina), SwQuality::CRISP keeps smooth arcs, smooth rounded
        // buttons, and Retina anti-aliased Geist text while running vector paths 2.4x faster.
        let builder = App::builder(surface)
            .renderer(
                SwRendererFactory::affine()
                    .with_quality(SwQuality::CRISP)
                    .with_sdf_cache_bytes(96 * 1024)
                    .with_blitter(EspPpaBlitter::new(Rc::clone(&ppa_engine))),
            )
            .config(
                AppConfig::desktop()
                    .text_engine(TextEngine::SIMPLE)
                    .offscreen_pool_budget(2 * 1024 * 1024)
                    .path_capacity(256),
            )
            .theme(studio_palette(true))
            .manual_clock();

        let mut app = if let Some(base_font) = studio_font.clone() {
            let fonts = FontManager::new(MaxSize::Bytes(512 * 1024), base_font.clone());
            fonts.add_static(FontToken::Heading, base_font.clone());
            fonts.add_static(FontToken::Mono, base_font);
            if let Some(cjk) = fallback_cjk.clone() {
                fonts.add_static(FontToken::FALLBACK, cjk);
            }
            builder.fonts(fonts).build()
        } else {
            builder.build()
        };

        app.request_timings(true);
        FLUSH_Q
            .desired_power
            .store(PowerLevel::Active as u8, Ordering::Release);
        app.set_power_policy(
            PowerPolicy::manual()
                .wake_on_input(true)
                .absorb_wake_tap(true),
        );
        app.add_plugin(PersistencePlugin::new(nand_kv.clone()).autosave(5000));
        app.add_plugin(MosaicoPowerPlugin);
        speaker_for_preview.reset_mic();
        app.add_plugin(MosaicoPlugin::new(mosaico_backend.clone()));
        app.add_plugin(SpriteStackPlugin);
        app.add_plugin(speaker_for_preview.plugin());
        app.add_resource(
            VmRuntime::new()
                .with_native_api::<SpriteStackApi>()
                .expect("register SpriteStackApi")
                .with_native_api::<MosaicoApi>()
                .expect("register MosaicoApi"),
        );
        let vm = host.attach(&mut app);
        vm.limits = VerifyLimits {
            max_function_instructions: 8192,
            max_instructions: 65536,
            ..VerifyLimits::default()
        };
        vm.set_vm_limits(VmLimits::default());
        app
    };

    let mut app = build_preview(&mut live, surface);
    let mounted_pinned = matches!(live.mount_pinned(&mut app), Ok(true));
    if !mounted_pinned {
        splash::mount(&mut app, variant.label());
    }
    let _ = app.prepare_text_layout();
    // Render Frame 0 into PSRAM and publish `FLUSH_Q.busy = true` immediately; Core 1
    // starts QSPI flushing and unblanks CO5300 the microsecond `init_co5300` completes.
    let _ = app.try_step();
    let boot_frame0_ms = now_ms().saturating_sub(boot_t0_ms) as u32;

    // Now finish onboard sensors, touch, and expansion-slot probes while Core 1 is
    // completing CO5300 init / flushing Frame 0 to the AMOLED in parallel.
    let mut sensors = BoardSensors::new(Rc::clone(&i2c));
    let mut touch = init_touch_on_i2c(Rc::clone(&i2c), peripherals.GPIO6.degrade());
    let mut sb_mgr = SubboardManager::new(
        slot_bus,
        SubboardPins {
            left_addr: peripherals.GPIO14.degrade(),
            right_addr: peripherals.GPIO39.degrade(),
            rmt: peripherals.RMT,
            rmt_tx_ch: peripherals.RMT_CH0,
            left_ws2812: peripherals.GPIO15.degrade(),
            right_ws2812: peripherals.GPIO38.degrade(),
            left_key_l: peripherals.GPIO13.degrade(),
            left_key_r: peripherals.GPIO12.degrade(),
            left_pir: peripherals.GPIO4.degrade(),
            right_key_l: peripherals.GPIO11.degrade(),
            right_key_r: peripherals.GPIO10.degrade(),
            right_pir: peripherals.GPIO5.degrade(),
            right_ir: peripherals.GPIO47.degrade(),
            adc2: peripherals.ADC2,
            left_ldr: peripherals.GPIO53,
            adc1: peripherals.ADC1,
            right_ldr: peripherals.GPIO46,
            cam_flash: peripherals.GPIO34.degrade(),
            left_ir_or_pwdn: peripherals.GPIO48.degrade(),
            cam_d0: peripherals.GPIO16.degrade(),
            cam_d2: peripherals.GPIO33.degrade(),
            cam_d6: peripherals.GPIO18.degrade(),
            cam_pclk: peripherals.GPIO17.degrade(),
            cam_vsync: peripherals.GPIO55.degrade(),
            cam_de: peripherals.GPIO19.degrade(),
            lcd_cam: peripherals.LCD_CAM,
            dma_cam: peripherals.DMA_AXI_CH1,
            cam_dma_buf,
        },
    );
    if let Some(ctl) = pending_slot_ctl.borrow_mut().take() {
        sb_mgr.sync_control(ctl);
    }
    let subboard_diag = sb_mgr.boot_diagnostic();
    let (slot_l, slot_lid, slot_r, slot_rid) = sb_mgr.summary();
    *subboards.borrow_mut() = Some(sb_mgr);
    while !FLUSH_Q.lcd_ready.load(Ordering::Acquire) || FLUSH_Q.busy.load(Ordering::Acquire) {
        haptic.borrow_mut().tick();
        core::hint::spin_loop();
    }
    let boot_periph_ms = now_ms().saturating_sub(boot_t0_ms) as u32;
    let boot_lcd_ms = FLUSH_Q.boot_lcd_ready_ms.load(Ordering::Acquire);
    let boot_flush0_ms = FLUSH_Q.boot_first_flush_ms.load(Ordering::Acquire);

    let (imu_id, imu_ok, bq_ok, bmm_l, bmm_r) = sensors.summary();
    let mut preview = LivePreview::new(app, build_preview);
    let boot_log = alloc::format!(
        "{DEVICE_NAME} {} ready (boot_ms=vcc:{boot_vcc_ms}/nand:{boot_nand_ms}/f0:{boot_frame0_ms}/lcd:{boot_lcd_ms}/flush0:{boot_flush0_ms}/periph:{boot_periph_ms}, i2c0={}/{}/{}, ES8311=0x{:04x}/{}, CST=0x{:04x}/{}, IMU=0x{:02x}/{}, BQ={}, BMM={}/{}, NAND=0x{:06x}/{}, slots={:?}#0x{:02x}/{:?}#0x{:02x}, ppa_rgba={:?}/{:?}, pin={}, free={}K)",
        variant.label(),
        i2c0_rec.0 as u8,
        i2c0_rec.1 as u8,
        i2c0_rec.2,
        speaker.codec_id(),
        speaker.is_ready() as u8,
        touch.chip_id(),
        touch.is_ready() as u8,
        imu_id,
        imu_ok as u8,
        bq_ok as u8,
        bmm_l as u8,
        bmm_r as u8,
        nand_id,
        nand_ready as u8,
        slot_l,
        slot_lid,
        slot_r,
        slot_rid,
        ppa_rgba_srm,
        ppa_rgba_blend,
        mounted_pinned as u8,
        esp_alloc::HEAP.free() / 1024
    );
    let boot_subboard_log = alloc::format!("[SUBBOARD] {subboard_diag}");
    live.send_log(0, &boot_log);
    live.send_log(0, &boot_subboard_log);
    let mut prev_usb_online = is_usb_online();
    let mut host_boot_log_sent = false;

    let mut last_perf_log_ms = now_ms();
    let mut last_sensor_poll_ms = now_ms();
    let mut last_telemetry_ingest_ms = now_ms();
    let mut telemetry = MosaicoTelemetry::default();
    let mut last_ingested_telemetry = MosaicoTelemetry::default();
    let mut telemetry_ingested_once = false;
    let mut last_c0_step_us: u32 = 0;
    let mut win_frames: u32 = 0;
    let mut win_io_us: u64 = 0;
    let mut win_in_us: u64 = 0;
    let mut win_sys_us: u64 = 0;
    let mut win_lay_us: u64 = 0;
    let mut win_rnd_us: u64 = 0;
    let mut win_flsh_us: u64 = 0;
    let mut win_seed_us: u64 = 0;
    let mut win_step_us: u64 = 0;

    // Smooth post-mount frame pacing: when a route switch mounts a new VM page
    // and runs initial layout (40-120 ms on Frame 0), capping the very next
    // simulation step to 16.67 ms prevents `SNAPPY` enter transitions from
    // leaping 75% ahead on Frame 1 and skipping their visible interpolation frames.
    let mut last_wall_ns = clock_ns();
    let mut paced_ns = last_wall_ns;
    let mut prev_presented = false;
    let mut prev_suspended = false;

    let idle_delay = Delay::new();
    loop {
        let io_t0 = now_us();
        let usb_now = is_usb_online();
        if !usb_now {
            host_boot_log_sent = false;
        } else if !prev_usb_online {
            live.send_log(0, &boot_log);
            live.send_log(0, &boot_subboard_log);
            if let Some(sb) = subboards.borrow_mut().as_mut() {
                let live_slots = sb.slot_diagnostic();
                live.send_log(0, &alloc::format!("[SUBBOARD live] {live_slots}"));
            }
        }
        prev_usb_online = usb_now;

        let mut touch_polled_i2c = false;
        if pending_input.borrow().is_none()
            && let Some(ev) = touch.poll_event(preview.app_mut().display_rotation())
        {
            touch_polled_i2c = true;
            live.notify_local_input(now_ms());
            *pending_input.borrow_mut() = Some(ev);
        }
        haptic.borrow_mut().tick();

        match ai_button.poll_action() {
            ButtonAction::LongHoldBootloader => reboot_to_bootloader(),
            ButtonAction::ShortClick => {
                if preview.app_mut().power_level() != PowerLevel::Active {
                    preview.app_mut().wake();
                    if preview
                        .app_mut()
                        .singleton_model::<mirui_mosaico::Mosaico>()
                        .is_none_or(|d| d.haptic().enabled())
                    {
                        haptic.borrow_mut().pulse(15);
                    }
                } else {
                    MosaicoPlugin::<EspMosaicoBackend>::emit_side_button(preview.app_mut());
                    live.notify_local_input(now_ms());
                }
            }
            ButtonAction::None => {}
        }

        // Poll onboard sensors (BMI270 / BQ27220 / dual BMM150), live mic spectrum, and
        // Tier 3 2x10P pin-header expansion slots (rotary/touch/camera -> standard mirui events).
        let is_suspended = preview.app_mut().is_suspended();
        if is_suspended != prev_suspended {
            prev_suspended = is_suspended;
            if let Some(sb) = subboards.borrow_mut().as_mut() {
                sb.set_suspended(is_suspended);
            }
        }
        if !is_suspended {
            let now_t = now_ms();
            // Stagger onboard I2C sensor reads away from frames that already read touch
            // I2C so Core 0 stays under the 16.67 ms VSync budget, on an independent
            // 20 ms cadence decoupled from the 50 ms telemetry ingest window so BMI270,
            // BMM150, and BQ27220 rotate fairly without starving each other.
            if !touch_polled_i2c
                && (!prev_presented || now_t.saturating_sub(last_sensor_poll_ms) >= 20)
            {
                last_sensor_poll_ms = now_t;
                if let Some(gesture) = sensors.poll(&mut telemetry) {
                    match gesture {
                        ImuGesture::Shake { intensity } => {
                            MosaicoPlugin::<EspMosaicoBackend>::emit_shake(
                                preview.app_mut(),
                                intensity,
                            );
                        }
                        ImuGesture::Knock { axis, intensity } => {
                            MosaicoPlugin::<EspMosaicoBackend>::emit_knock(
                                preview.app_mut(),
                                axis,
                                intensity,
                            );
                        }
                    }
                }
            }
            let mic_snap = speaker.mic_snapshot();
            telemetry.mic_level = mic_snap.level;
            telemetry.mic_spectrum_packed = mic_snap.spectrum_packed;
            telemetry.mic_recorded_ms = mic_snap.recorded_ms;

            let mut slot_inputs: [Option<MosaicoSlotInput>; 8] = core::array::from_fn(|_| None);
            let (slot_count, slot_changed, slot_summary) =
                if let Some(sb) = subboards.borrow_mut().as_mut() {
                    let (count, changed) = sb.poll(&mut telemetry, &mut slot_inputs);
                    (count, changed, changed.then(|| sb.summary()))
                } else {
                    (0, false, None)
                };
            if slot_changed && let Some(summary) = slot_summary {
                let msg = format_slot_change(summary);
                live.send_log(0, &msg);
            }
            for input in slot_inputs[..slot_count]
                .iter_mut()
                .filter_map(Option::take)
            {
                live.notify_local_input(now_ms());
                MosaicoPlugin::<EspMosaicoBackend>::dispatch_slot_input(preview.app_mut(), input);
            }

            if !touch_polled_i2c && now_t.saturating_sub(last_telemetry_ingest_ms) >= 50 {
                last_telemetry_ingest_ms = now_t;
                if !telemetry_ingested_once || telemetry != last_ingested_telemetry {
                    telemetry_ingested_once = true;
                    last_ingested_telemetry = telemetry;
                    MosaicoPlugin::<EspMosaicoBackend>::ingest_telemetry(
                        preview.app_mut(),
                        &telemetry,
                    );
                }
            }
        } else {
            MosaicoPlugin::<EspMosaicoBackend>::sync_wake_if_suspended(preview.app_mut());
        }

        let io_elapsed_us = now_us().saturating_sub(io_t0);
        let frame_t0 = clock_ns();
        let raw_dt_ns = frame_t0.saturating_sub(last_wall_ns);
        last_wall_ns = frame_t0;
        let sim_dt_ns = if prev_presented && raw_dt_ns > 22_000_000 {
            16_667_000
        } else {
            raw_dt_ns
        };
        paced_ns = paced_ns.saturating_add(sim_dt_ns);

        let report = preview.tick_with_framebuffer(&mut live, paced_ns);
        if !host_boot_log_sent && report.frames_handled > 0 {
            host_boot_log_sent = true;
            live.send_log(0, &boot_log);
            live.send_log(0, &boot_subboard_log);
        }
        speaker.pump();
        if matches!(report.step, Some(Ok(StepOutcome::Presented))) {
            prev_presented = true;
            let elapsed_us = (clock_ns().saturating_sub(frame_t0) / 1000) as u32;
            if elapsed_us > 0 {
                last_c0_step_us = elapsed_us;
                live.record_frame_us(elapsed_us);
            }
            if let Some(t) = preview.app_mut().world.resource::<FrameTimings>() {
                win_frames += 1;
                win_io_us += io_elapsed_us;
                win_step_us += u64::from(elapsed_us);
                win_in_us += t.input_ns().unwrap_or(0) / 1000;
                win_sys_us += t.systems_ns().unwrap_or(0) / 1000;
                win_lay_us += t.layout_ns().unwrap_or(0) / 1000;
                win_rnd_us += t.render_ns().unwrap_or(0) / 1000;
                win_flsh_us += t.flush_ns().unwrap_or(0) / 1000;
                win_seed_us += t.seed_prev_ns().unwrap_or(0) / 1000;
            }
        } else {
            prev_presented = false;
            if preview.app_mut().is_suspended() && pending_input.borrow().is_none() {
                let sleep_us = preview
                    .app_mut()
                    .next_wake_ns()
                    .map(|ns| (ns / 1000).min(5_000))
                    .unwrap_or(5_000) as u32;
                if sleep_us >= 500 {
                    idle_delay.delay_micros(sleep_us);
                }
            }
        }

        let now = now_ms();
        let perf_elapsed_ms = now.saturating_sub(last_perf_log_ms);
        if perf_elapsed_ms >= 1500 && last_c0_step_us > 0 {
            last_perf_log_ms = now;
            let wait_us = FLUSH_Q.last_wait_us.load(Ordering::Relaxed);
            let c1_us = FLUSH_Q.last_c1_flush_us.load(Ordering::Relaxed);
            let px = FLUSH_Q.last_dirty_px.load(Ordering::Relaxed);
            let ppa_calls = PPA_FILL_CALLS.swap(0, Ordering::Relaxed);
            let _ = PPA_FILL_PX.swap(0, Ordering::Relaxed);
            let ppa_us = PPA_FILL_US.swap(0, Ordering::Relaxed);
            let srm_calls = PPA_SRM_CALLS.swap(0, Ordering::Relaxed);
            let _ = PPA_SRM_PX.swap(0, Ordering::Relaxed);
            let srm_us = PPA_SRM_US.swap(0, Ordering::Relaxed);
            let blend_calls = PPA_BLEND_CALLS.swap(0, Ordering::Relaxed);
            let _ = PPA_BLEND_PX.swap(0, Ordering::Relaxed);
            let n = win_frames.max(1) as u64;
            let fps_x10 = (win_frames as u64 * 10_000 / perf_elapsed_ms.max(1)) as u32;
            let avg_io = (win_io_us / n) as u32;
            let avg_step = (win_step_us / n) as u32;
            let avg_in = (win_in_us / n) as u32;
            let avg_sys = (win_sys_us / n) as u32;
            let avg_lay = (win_lay_us / n) as u32;
            let avg_rnd = (win_rnd_us / n) as u32;
            let avg_flsh = (win_flsh_us / n) as u32;
            let avg_seed = (win_seed_us / n) as u32;
            let avg_rem =
                avg_step.saturating_sub(avg_in + avg_sys + avg_lay + avg_rnd + avg_flsh + avg_seed);
            let avg_ppa = (u64::from(ppa_us) / n) as u32;
            let avg_srm = (u64::from(srm_us) / n) as u32;
            win_frames = 0;
            win_io_us = 0;
            win_step_us = 0;
            win_in_us = 0;
            win_sys_us = 0;
            win_lay_us = 0;
            win_rnd_us = 0;
            win_flsh_us = 0;
            win_seed_us = 0;
            let aud_tx_r = AUDIO_TX_RESTARTS.load(Ordering::Relaxed);
            let aud_rx_r = AUDIO_RX_RESTARTS.load(Ordering::Relaxed);
            let te_us = TE_WAIT_US.load(Ordering::Relaxed);
            let te_ok = TE_LOCKS.load(Ordering::Relaxed);
            let te_miss = TE_TIMEOUTS.load(Ordering::Relaxed);
            let (sl, slid, sr, srid, ldr_raw, (t_mask, t_sl, t_bl, t_sr, t_br), cam) = {
                let guard = subboards.borrow();
                let sb = guard.as_ref().expect("subboards initialized before loop");
                let (sl, slid, sr, srid) = sb.summary();
                (
                    sl,
                    slid,
                    sr,
                    srid,
                    sb.last_ldr_raw(),
                    sb.touch_diag(),
                    sb.camera_diag(),
                )
            };
            live.send_log(
                0,
                &alloc::format!(
                    "[PERF] fps={}.{} io={avg_io}us step={avg_step}us [in={avg_in} sys={avg_sys} lay={avg_lay} rnd={avg_rnd}(ppa={avg_ppa}+srm={avg_srm}) flsh={avg_flsh} seed={avg_seed} rem={avg_rem}] c1={c1_us}us w={wait_us}us te={te_us}us({te_ok}/{te_miss}) px={px} ppa={ppa_calls}/{srm_calls}/{blend_calls} cst=0x{:04x}/{} aud={aud_tx_r}/{aud_rx_r}",
                    fps_x10 / 10,
                    fps_x10 % 10,
                    touch.chip_id(),
                    touch.is_ready() as u8,
                ),
            );
            live.send_log(
                0,
                &alloc::format!(
                    "[SLOTS] L={sl:?}#0x{slid:02x} R={sr:?}#0x{srid:02x} ldr={ldr_raw} tch=0x{t_mask:x}({t_sl}/{t_bl},{t_sr}/{t_br}) cam={}({}/{}/{}:{} m={} rgb={}/{}/{} awb={}/{})",
                    cam.sensor.label(),
                    cam.ok,
                    cam.partial,
                    cam.timeout,
                    cam.last_rx,
                    cam.mirror_x as u8,
                    cam.rgb_avg[0],
                    cam.rgb_avg[1],
                    cam.rgb_avg[2],
                    cam.awb_bias.0,
                    cam.awb_bias.1,
                ),
            );
        }
    }
}
