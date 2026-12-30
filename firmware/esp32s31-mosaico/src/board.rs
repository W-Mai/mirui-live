//! ESP-Mosaico (ESP32-S31) pure-Rust board support package.
//!
//! Hardware wiring verified against `esp-mosaico/esp-mosaico-bsp`:
//! - Automatic v1.0 / v1.2 board revision detection from eFuse `BLOCK_USR_DATA`
//! - `GPIO60` (active-low) VCC_3V3 peripheral power rail with soft-start ramp
//! - `GPIO57` (open-drain high) SAM8108 power-switch release
//! - CO5300 480x480 QSPI AMOLED on `SPI3` + `DMA_AXI_CH0` @ 80 MHz
//! - CST9220 capacitive touch on `I2C0` @ 400 kHz (`0x5A`, INT `GPIO6`)
//! - Haptic motor on `GPIO8` and AI side button on `GPIO7`

use alloc::rc::Rc;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};

use esp_hal::{
    delay::Delay,
    dma::DmaTxBuf,
    efuse,
    gpio::{
        AnyPin, DriveMode, DriveStrength, Flex, Input, InputConfig, Level, Output, OutputConfig,
        Pull,
    },
    i2c::master::{Config as I2cConfig, I2c, SoftwareTimeout},
    spi::{
        Mode as SpiMode,
        master::{Address, Command, Config as SpiConfig, DataMode, Spi, SpiDma},
    },
    time::{Duration, Instant, Rate},
};
use mirui::app::power::PowerLevel;
use mirui::prelude::{Fixed, PhysicalRect};
use mirui::surface::{BrightnessRamp, DisplayRotation, InputEvent, PointerButton, PointerKind};
use mirui_live::wire::{XrayRect, XrayState};
use mirui_live_esp32s31_mosaico::pure::{
    PanelYBand, co5300_brightness_reg, co5300_power_perceptual, merge_panel_y_bands,
};

/// Diagnostic counters for CO5300 hardware TE (`GPIO43`) V-Sync lock on Core 1.
pub static TE_WAIT_US: AtomicU32 = AtomicU32::new(0);
pub static TE_LOCKS: AtomicU32 = AtomicU32::new(0);
pub static TE_TIMEOUTS: AtomicU32 = AtomicU32::new(0);

pub const LCD_W: u16 = 480;
pub const LCD_H: u16 = 480;
/// 2x HiDPI scale: 240x240 logical UI rendered natively at 480x480 physical AMOLED pixels.
pub const HIDPI_SCALE: i32 = 2;
pub const FB_BYTES: usize = LCD_W as usize * LCD_H as usize * 2;

/// Size of each ping-pong internal HP SRAM QSPI DMA buffer (19,200 B = 20 full 480px RGB565
/// rows, exact divisor of 480 -> 24 uniform chunks per full frame). Keeping TX ping-pong buffers
/// in 0-wait-state HP SRAM avoids synchronous PSRAM L1 cache writebacks and Octal PSRAM bus
/// contention with Core 0/PPA/DMA2D, keeping Core 1 QSPI strictly below the 16.67 ms 60 Hz TE
/// budget while preserving >= 42 KiB HP SRAM `.stack` headroom.
pub const DMA_PING_CAP: usize = 19_200;

/// Detected ESP-Mosaico board revision from eFuse `BLOCK_USR_DATA`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardVariant {
    V1_0,
    V1_2,
    Unknown(u16),
}

impl BoardVariant {
    pub fn detect() -> Self {
        let raw = efuse::read_field_le::<[u8; 24]>(efuse::BLOCK_USR_DATA);
        let version = u16::from_le_bytes([raw[0], raw[1]]);
        match version {
            0x0100 => Self::V1_0,
            0x0101 | 0x0102 => Self::V1_2,
            other => Self::Unknown(other),
        }
    }

    pub const fn is_v1_0(self) -> bool {
        matches!(self, Self::V1_0)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::V1_0 => "v1.0",
            Self::V1_2 => "v1.2",
            Self::Unknown(_) => "v1.2?",
        }
    }
}

/// Enable the active-low `VCC_3V3` peripheral rail (`GPIO60`) with a brief
/// discharge hold (ensuring clean POR across warm resets) followed by a ~24 ms
/// software PWM duty sweep so the high-side FET opens smoothly without brownout.
pub fn enable_vcc_3v3_soft_start(vcc_en: &mut Output<'_>) {
    let delay = Delay::new();
    // Hold VCC_3V3 OFF for 60 ms first so warm resets cleanly discharge peripherals
    // (CO5300, ES8311, CST9220, BMI270, BMM150) instead of browning them out.
    vcc_en.set_high();
    delay.delay_millis(60);
    // 24 steps x 10 cycles x 100 us = 24 ms soft-start ramp (duty 0% -> 100% ON).
    // Remember VCC_3V3 is active-LOW: LOW = ON, HIGH = OFF.
    for step in 1..=24u32 {
        let on_us = step * 4;
        let off_us = 100 - on_us;
        for _ in 0..10 {
            vcc_en.set_low();
            delay.delay_micros(on_us);
            if off_us > 0 {
                vcc_en.set_high();
                delay.delay_micros(off_us);
            }
        }
    }
    vcc_en.set_low();
    delay.delay_millis(20);
}

/// CO5300 480x480 QSPI AMOLED driver over `SPI3` + `DMA_AXI_CH0` with ping-pong
/// zero-copy DMA packing (CPU fills `buf_b` while AXI-GDMA streams `buf_a`)
/// and hardware `TE` (`GPIO43`) V-blank synchronization for tear-free 60 Hz flushes.
pub struct Co5300 {
    spi: Option<SpiDma<'static, esp_hal::Blocking>>,
    ping_a: Option<DmaTxBuf>,
    ping_b: Option<DmaTxBuf>,
    cs: Output<'static>,
    rst: Output<'static>,
    te: Input<'static>,
    te_miss_streak: u8,
    te_probe_countdown: u8,
    brightness: u8,
    brightness_ramp: BrightnessRamp,
    applied_brightness_reg: u8,
    last_ramp_ms: u64,
    power_level: PowerLevel,
    pending_sleep: Option<PowerLevel>,
    sleeping: bool,
    awaiting_first_frame: bool,
    ready_since_ms: u64,
}

impl Co5300 {
    const SLEEP_FADE_MS: u32 = 140;
    const RAMP_STEP_MS: u64 = 8;

    pub fn new(
        spi: SpiDma<'static, esp_hal::Blocking>,
        ping_a: DmaTxBuf,
        ping_b: DmaTxBuf,
        cs: Output<'static>,
        rst: Output<'static>,
        te: Input<'static>,
    ) -> Self {
        Self {
            spi: Some(spi),
            ping_a: Some(ping_a),
            ping_b: Some(ping_b),
            cs,
            rst,
            te,
            te_miss_streak: 0,
            te_probe_countdown: 0,
            brightness: 0xFF,
            brightness_ramp: BrightnessRamp::new(0xFF, BrightnessRamp::DEFAULT_DURATION_MS),
            applied_brightness_reg: co5300_brightness_reg(0xFF),
            last_ramp_ms: 0,
            power_level: PowerLevel::Active,
            pending_sleep: None,
            sleeping: false,
            awaiting_first_frame: false,
            ready_since_ms: 0,
        }
    }

    /// Synchronize the start of a QSPI RAMWR flush to the CO5300 `TE` (`GPIO43`)
    /// rising edge (V-blank start at 60 Hz). Since 80 MHz QSPI finishes a full
    /// 480x480 frame in ~13.6 ms (< 16.67 ms panel scan), starting on the TE edge
    /// keeps RAM writes ahead of the OLED scanline sweep and eliminates tearing.
    ///
    /// Strictly time-bounded (`<= 18 ms`) with automatic backoff if TE is absent
    /// or disabled during sleep so Core 1 can never stall.
    fn wait_for_te(&mut self) {
        if self.sleeping {
            return;
        }
        if self.te_miss_streak >= 3 {
            if self.te_probe_countdown > 0 {
                self.te_probe_countdown -= 1;
                return;
            }
            self.te_probe_countdown = 60;
        }
        let t0 = now_us();
        // If TE is already high (mid-V-blank or stuck), wait briefly for low first
        // so we lock onto a fresh rising edge rather than trailing V-blank.
        if self.te.is_high() {
            while self.te.is_high() {
                if now_us().saturating_sub(t0) >= 2_500 {
                    self.te_miss_streak = self.te_miss_streak.saturating_add(1);
                    TE_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
                    TE_WAIT_US.store(now_us().saturating_sub(t0) as u32, Ordering::Relaxed);
                    return;
                }
                core::hint::spin_loop();
            }
        }
        while self.te.is_low() {
            if now_us().saturating_sub(t0) >= 18_000 {
                self.te_miss_streak = self.te_miss_streak.saturating_add(1);
                TE_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
                TE_WAIT_US.store(now_us().saturating_sub(t0) as u32, Ordering::Relaxed);
                return;
            }
            core::hint::spin_loop();
        }
        self.te_miss_streak = 0;
        self.te_probe_countdown = 0;
        TE_LOCKS.fetch_add(1, Ordering::Relaxed);
        TE_WAIT_US.store(now_us().saturating_sub(t0) as u32, Ordering::Relaxed);
    }

    #[inline]
    fn write_cmd_on(
        spi: &mut SpiDma<'static, esp_hal::Blocking>,
        cs: &mut Output<'static>,
        cmd: u8,
        params: &[u8],
    ) {
        cs.set_low();
        let _ = spi.half_duplex_write(
            DataMode::Single,
            Command::_8Bit(0x02, DataMode::Single),
            Address::_24Bit((u32::from(cmd)) << 8, DataMode::Single),
            0,
            params,
        );
        cs.set_high();
    }

    #[inline]
    fn write_cmd(&mut self, cmd: u8, params: &[u8]) {
        let spi = self.spi.as_mut().expect("spi idle");
        Self::write_cmd_on(spi, &mut self.cs, cmd, params);
    }

    /// Initialize CO5300 using the verified `esp-mosaico-bsp` command sequence with
    /// spec-compliant POR/SLPOUT timing (`tREST = 120 ms`, `SLPOUT = 150 ms`) and
    /// black-screen `WRDISBV = 0` until Frame 0 lands in GRAM so boot never flashes
    /// uninitialized RAM noise and avoids the 600 ms + 200 ms demo waits.
    pub fn init(&mut self) {
        let delay = Delay::new();

        // Hardware reset pulse (active-low 10 ms -> wait 120 ms per CO5300 tREST).
        self.rst.set_low();
        delay.delay_millis(10);
        self.rst.set_high();
        delay.delay_millis(120);

        self.write_cmd(0x11, &[]); // SLPOUT (MIPI DCS spec 120 ms; +30 ms cold-POR margin)
        delay.delay_millis(150);

        // Vendor power/gamma init from esp-mosaico-bsp `s_vendor_init`
        self.write_cmd(0xFE, &[0x20]);
        self.write_cmd(0x19, &[0x10]);
        self.write_cmd(0x1C, &[0xA0]);
        self.write_cmd(0xFE, &[0x00]);
        self.write_cmd(0xC4, &[0x80]); // Enable QSPI interface
        self.write_cmd(0x3A, &[0x55]); // 16-bit RGB565
        self.write_cmd(0x36, &[0x00]); // MADCTL: RGB, upright
        self.write_cmd(0x35, &[0x00]); // TEON (V-blank)
        self.write_cmd(0x53, &[0x20]); // CTRL display dim/brightness enable
        // Hold brightness at 0 until Frame 0 is flushed into GRAM to avoid snow flash.
        self.applied_brightness_reg = 0;
        self.awaiting_first_frame = true;
        self.write_cmd(0x51, &[0x00]);
        self.write_cmd(0x63, &[0xFF]); // HBM brightness
        self.write_cmd(0x2A, &[0x00, 0x00, 0x01, 0xDF]); // CASET 0..479
        self.write_cmd(0x2B, &[0x00, 0x00, 0x01, 0xDF]); // RASET 0..479
        self.write_cmd(0x29, &[]); // DISPON
        delay.delay_millis(10);
    }

    /// Record the timestamp when CO5300 finished init and snap the initial
    /// brightness target before Frame 0 reveal so the panel unblanks directly
    /// to the active brightness without a ramp from 100%.
    pub fn mark_ready(&mut self, initial_brightness: u8, now_ms: u64) {
        let clamped = initial_brightness.max(1);
        self.brightness = clamped;
        let target_l = co5300_power_perceptual(clamped, self.power_level).unwrap_or(clamped);
        self.brightness_ramp.snap(target_l);
        self.ready_since_ms = now_ms;
    }

    /// Unblank the AMOLED immediately after Frame 0 has been written to CO5300 GRAM.
    pub fn reveal_after_first_frame(&mut self) {
        if self.awaiting_first_frame {
            self.awaiting_first_frame = false;
            if !self.sleeping && self.pending_sleep.is_none() {
                let target = self.brightness_ramp.current();
                let reg = if target == 0 {
                    0
                } else {
                    co5300_brightness_reg(target)
                };
                self.write_brightness_reg(reg);
            }
        }
    }

    /// Switch SPI3 bus frequency (e.g. 40 MHz init -> 80 MHz QSPI pixel streaming).
    pub fn set_qspi_mhz(&mut self, mhz: u32) -> bool {
        if let Some(spi) = self.spi.as_mut() {
            spi.apply_config(
                &SpiConfig::default()
                    .with_frequency(Rate::from_mhz(mhz))
                    .with_mode(SpiMode::_0),
            )
            .is_ok()
        } else {
            false
        }
    }

    fn write_brightness_reg(&mut self, reg: u8) {
        if self.applied_brightness_reg != reg {
            self.applied_brightness_reg = reg;
            self.write_cmd(0x51, &[reg]);
        }
    }

    /// Retarget perceptual AMOLED brightness (`0..=255`, CIE 1931 $L^*$) smoothly
    /// via [`BrightnessRamp`]. Actual `0x51 WRDISBV` register steps are emitted at
    /// up to ~120 Hz by [`Self::tick_brightness`].
    pub fn set_brightness(&mut self, level: u8, now: u64) {
        let clamped = level.max(1);
        if self.brightness != clamped {
            self.brightness = clamped;
            if self.pending_sleep.is_none()
                && let Some(target_l) = co5300_power_perceptual(clamped, self.power_level)
            {
                if self.awaiting_first_frame {
                    // While optically blanked before Frame 0, snap directly to the latest
                    // requested lightness so reveal never flashes a stale higher brightness.
                    self.brightness_ramp.snap(target_l);
                } else {
                    self.brightness_ramp.set_target(target_l, now);
                    if !self.brightness_ramp.is_active() && !self.sleeping {
                        self.write_brightness_reg(co5300_brightness_reg(
                            self.brightness_ramp.current(),
                        ));
                    }
                }
            }
        }
    }

    /// Advance any in-flight perceptual brightness glide (or sleep fade-out) at ~120 Hz.
    pub fn tick_brightness(&mut self, now: u64) {
        if self.sleeping {
            return;
        }
        if self.awaiting_first_frame {
            if now.saturating_sub(self.ready_since_ms) >= 150 {
                self.reveal_after_first_frame();
            }
            return;
        }
        if self.brightness_ramp.is_active()
            && now.saturating_sub(self.last_ramp_ms) >= Self::RAMP_STEP_MS
        {
            self.last_ramp_ms = now;
            if let Some(l_star) = self.brightness_ramp.advance(now) {
                let reg = if l_star == 0 {
                    0
                } else {
                    co5300_brightness_reg(l_star)
                };
                self.write_brightness_reg(reg);
            }
        }
        if !self.brightness_ramp.is_active()
            && let Some(sleep_level) = self.pending_sleep.take()
        {
            self.write_cmd(0x28, &[]); // DISPOFF
            if !self.sleeping {
                self.write_cmd(0x10, &[]); // SLPIN
                self.sleeping = true;
            }
            self.power_level = sleep_level;
        }
    }

    /// Apply a system [`PowerLevel`] transition to the CO5300 AMOLED panel with
    /// smooth CIE 1931 $L^*$ perceptual transitions:
    /// - `Active`: full perceptual brightness, normal color mode (`0x38` IDMOFF, `0x29` DISPON)
    /// - `Dimmed`: smooth fade to half perceptual brightness, normal color mode
    /// - `Ambient`: hardware AOD idle mode (`0x39` IDMON) + smooth fade to low AOD lightness
    /// - `Standby` / `DeepSleep`: non-blocking smooth fade to black, then `0x28` DISPOFF + `0x10` SLPIN
    pub fn apply_power_level(&mut self, level: PowerLevel, now: u64) {
        if self.power_level == level && self.pending_sleep.is_none() {
            return;
        }
        let delay = Delay::new();
        match level {
            PowerLevel::Active | PowerLevel::Dimmed | PowerLevel::Ambient => {
                self.pending_sleep = None;
                let woke_from_sleep = self.sleeping;
                if self.sleeping {
                    self.write_cmd(0x11, &[]); // SLPOUT
                    delay.delay_millis(120);
                    self.sleeping = false;
                    // Begin wake fade-in from the lowest lit floor before DISPON to avoid a harsh flash.
                    self.brightness_ramp.snap(1);
                    self.write_brightness_reg(co5300_brightness_reg(1));
                }
                if level == PowerLevel::Ambient {
                    self.write_cmd(0x39, &[]); // IDMON (Always-On Display low-power mode)
                } else {
                    self.write_cmd(0x38, &[]); // IDMOFF
                    // Leaving Sleep or Ambient/IDMON restores normal 60 Hz scanout;
                    // re-arm TE V-Sync immediately rather than waiting out a backoff.
                    self.te_miss_streak = 0;
                    self.te_probe_countdown = 0;
                }
                self.write_cmd(0x29, &[]); // DISPON
                self.power_level = level;
                if let Some(target_l) = co5300_power_perceptual(self.brightness, level) {
                    if self.awaiting_first_frame {
                        self.brightness_ramp.snap(target_l);
                    } else {
                        if woke_from_sleep {
                            let wake_now = now_ms();
                            self.brightness_ramp.set_target_with_duration(
                                target_l,
                                wake_now,
                                BrightnessRamp::DEFAULT_DURATION_MS,
                            );
                        } else {
                            self.brightness_ramp.set_target(target_l, now);
                        }
                        self.last_ramp_ms = 0;
                        if !self.brightness_ramp.is_active() {
                            self.write_brightness_reg(co5300_brightness_reg(target_l));
                        }
                    }
                }
            }
            PowerLevel::Standby | PowerLevel::DeepSleep => {
                if self.sleeping {
                    self.pending_sleep = None;
                    self.power_level = level;
                } else if self.awaiting_first_frame {
                    // Panel is still optically blanked (`WRDISBV = 0`) before Frame 0;
                    // enter sleep directly without flashing uninitialized GRAM.
                    self.awaiting_first_frame = false;
                    self.pending_sleep = None;
                    self.brightness_ramp.snap(0);
                    self.write_brightness_reg(0);
                    self.write_cmd(0x28, &[]); // DISPOFF
                    self.write_cmd(0x10, &[]); // SLPIN
                    self.sleeping = true;
                    self.power_level = level;
                } else {
                    self.pending_sleep = Some(level);
                    self.brightness_ramp
                        .set_target_with_duration(0, now, Self::SLEEP_FADE_MS);
                    self.last_ramp_ms = 0;
                }
            }
        }
    }

    #[inline]
    fn set_window_on(
        spi: &mut SpiDma<'static, esp_hal::Blocking>,
        cs: &mut Output<'static>,
        x0: u16,
        y0: u16,
        x1: u16,
        y1: u16,
    ) {
        Self::write_cmd_on(
            spi,
            cs,
            0x2A,
            &[(x0 >> 8) as u8, x0 as u8, (x1 >> 8) as u8, x1 as u8],
        );
        Self::write_cmd_on(
            spi,
            cs,
            0x2B,
            &[(y0 >> 8) as u8, y0 as u8, (y1 >> 8) as u8, y1 as u8],
        );
    }

    /// Pack a full-width horizontal band of native little-endian `RGB565` rows into
    /// big-endian `RGB565Swapped` CO5300 QSPI DMA wire order (2 pixels per `u32` word,
    /// overlapped 100% with Core 1's 80 MHz QSPI DMA), then composite X-Ray if enabled.
    #[inline]
    fn pack_rows_full_width_swap(
        dst: &mut DmaTxBuf,
        fb: &[u8],
        y_start: usize,
        chunk_rows: usize,
        xray: Option<&XrayState>,
    ) -> usize {
        let row_bytes = usize::from(LCD_W) * 2;
        let chunk_bytes = chunk_rows * row_bytes;
        dst.set_length(chunk_bytes);
        let out = &mut dst.as_mut_slice()[..chunk_bytes];
        let src_off = y_start * row_bytes;
        let src = &fb[src_off..src_off + chunk_bytes];
        for (src_w, dst_w) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            let w = u32::from_ne_bytes(*src_w);
            let swapped = ((w & 0x00FF_00FF) << 8) | ((w >> 8) & 0x00FF_00FF);
            *dst_w = swapped.to_ne_bytes();
        }
        if let Some(xray) = xray
            && xray.enabled()
        {
            for r in 0..chunk_rows {
                let dst_off = r * row_bytes;
                let py = (y_start + r) as i32;
                composite_xray_scanline(&mut out[dst_off..dst_off + row_bytes], 0, py, xray);
            }
        }
        chunk_bytes
    }

    /// Pack a full-width horizontal band of physical panel rows (`y_start..y_start+chunk_rows`)
    /// from a rotated upright logical `RGB565` framebuffer directly into the big-endian
    /// CO5300 QSPI DMA ping-pong buffer (0 extra PSRAM, 0 heap allocations).
    #[inline]
    fn pack_rows_rotated_swap(
        dst: &mut DmaTxBuf,
        fb: &[u8],
        y_start: usize,
        chunk_rows: usize,
        rotation: DisplayRotation,
        xray: Option<&XrayState>,
    ) -> usize {
        if rotation == DisplayRotation::Deg0 {
            return Self::pack_rows_full_width_swap(dst, fb, y_start, chunk_rows, xray);
        }
        let w = usize::from(LCD_W);
        let h = usize::from(LCD_H);
        let row_bytes = w * 2;
        let chunk_bytes = chunk_rows * row_bytes;
        dst.set_length(chunk_bytes);
        let out = &mut dst.as_mut_slice()[..chunk_bytes];
        match rotation {
            DisplayRotation::Deg0 => unreachable!(),
            DisplayRotation::Deg90 => {
                // Physical (px, py) <- Logical (lx = py, ly = w - 1 - px)
                for r in 0..chunk_rows {
                    let lx = y_start + r;
                    let row_out = &mut out[r * row_bytes..(r + 1) * row_bytes];
                    for px in 0..w {
                        let ly = (w - 1) - px;
                        let src_off = (ly * w + lx) * 2;
                        let dst_off = px * 2;
                        row_out[dst_off] = fb[src_off + 1];
                        row_out[dst_off + 1] = fb[src_off];
                    }
                }
            }
            DisplayRotation::Deg180 => {
                // Physical (px, py) <- Logical (lx = w - 1 - px, ly = h - 1 - py)
                for r in 0..chunk_rows {
                    let ly = (h - 1) - (y_start + r);
                    let src_row = &fb[ly * row_bytes..(ly + 1) * row_bytes];
                    let row_out = &mut out[r * row_bytes..(r + 1) * row_bytes];
                    for px in 0..w {
                        let src_off = ((w - 1) - px) * 2;
                        let dst_off = px * 2;
                        row_out[dst_off] = src_row[src_off + 1];
                        row_out[dst_off + 1] = src_row[src_off];
                    }
                }
            }
            DisplayRotation::Deg270 => {
                // Physical (px, py) <- Logical (lx = h - 1 - py, ly = px)
                for r in 0..chunk_rows {
                    let lx = (h - 1) - (y_start + r);
                    let row_out = &mut out[r * row_bytes..(r + 1) * row_bytes];
                    for px in 0..w {
                        let ly = px;
                        let src_off = (ly * w + lx) * 2;
                        let dst_off = px * 2;
                        row_out[dst_off] = fb[src_off + 1];
                        row_out[dst_off + 1] = fb[src_off];
                    }
                }
            }
        }
        if let Some(xray) = xray
            && xray.enabled()
        {
            for r in 0..chunk_rows {
                let dst_off = r * row_bytes;
                let py = (y_start + r) as i32;
                composite_xray_scanline(&mut out[dst_off..dst_off + row_bytes], 0, py, xray);
            }
        }
        chunk_bytes
    }

    /// Flush one dirty region by delegating to [`Self::flush_bands_with_xray`].
    #[allow(dead_code)]
    pub fn flush_region_with_xray(
        &mut self,
        fb: &[u8],
        area: PhysicalRect,
        rotation: DisplayRotation,
        xray: &XrayState,
    ) {
        let (bands, count) = merge_panel_y_bands(&[area], rotation, LCD_W, LCD_H);
        self.flush_bands_with_xray(fb, &bands[..count], rotation, xray);
    }

    /// Flush 1..=4 disjoint 2-pixel-aligned full-width horizontal Y bands from the 480x480
    /// native `RGB565` framebuffer using 20-row (`19,200 B`) internal-SRAM ping-pong QSPI DMA
    /// bursts while byte-swapping to big-endian wire order, applying any active [`DisplayRotation`]
    /// on the fly, and optionally compositing Studio's 2D X-Ray overlay.
    ///
    /// Waits for CO5300 `TE` V-blank once per frame after packing chunk 0, emits a single
    /// full-width `CASET`/`RASET` + `0x2C` (`RAMWR`) at the start of each Y band, and streams
    /// continuation chunks within that band with `0x3C` (`RAMWRC`).
    pub fn flush_bands_with_xray(
        &mut self,
        fb: &[u8],
        bands: &[PanelYBand],
        rotation: DisplayRotation,
        xray: &XrayState,
    ) {
        if bands.is_empty() {
            return;
        }
        let row_bytes = usize::from(LCD_W) * 2;
        let raw_rows = (DMA_PING_CAP / row_bytes).max(1);
        let max_rows_per_chunk = if raw_rows >= 2 { raw_rows & !1 } else { 1 };

        let mut band_idx = 0usize;
        let mut row_in_band = 0usize;
        let mut next_chunk = || -> Option<(usize, usize, Option<u16>)> {
            while band_idx < bands.len() {
                let band = bands[band_idx];
                let band_h = usize::from(band.height());
                if row_in_band < band_h {
                    let is_first = row_in_band == 0;
                    let y_start = usize::from(band.y0) + row_in_band;
                    let rows = (band_h - row_in_band).min(max_rows_per_chunk);
                    row_in_band += rows;
                    if row_in_band >= band_h {
                        band_idx += 1;
                        row_in_band = 0;
                    }
                    return Some((y_start, rows, is_first.then_some(band.y1)));
                }
                band_idx += 1;
                row_in_band = 0;
            }
            None
        };

        let Some((mut cur_y, cur_rows, mut cur_band_end)) = next_chunk() else {
            return;
        };
        let rotated_xray = xray.enabled().then(|| rotate_xray_state(xray, rotation));
        let xray_opt = rotated_xray.as_ref();

        let mut cur_buf = self.ping_a.take().expect("ping_a");
        let mut alt_buf = self.ping_b.take().expect("ping_b");
        let mut spi = self.spi.take().expect("spi");

        let mut cur_bytes =
            Self::pack_rows_rotated_swap(&mut cur_buf, fb, cur_y, cur_rows, rotation, xray_opt);

        // Pack chunk 0 BEFORE waiting for TE so pixel streaming starts within microseconds of V-blank.
        self.wait_for_te();

        loop {
            let ram_cmd = if let Some(band_y1) = cur_band_end {
                Self::set_window_on(
                    &mut spi,
                    &mut self.cs,
                    0,
                    cur_y as u16,
                    LCD_W - 1,
                    band_y1 - 1,
                );
                0x00_2C_00u32
            } else {
                0x00_3C_00u32
            };

            self.cs.set_low();
            let xfer = match spi.half_duplex_write_buffer(
                DataMode::Quad,
                Command::_8Bit(0x32, DataMode::Single),
                Address::_24Bit(ram_cmd, DataMode::Single),
                0,
                cur_bytes,
                cur_buf,
            ) {
                Ok(x) => x,
                Err((_, s, b)) => {
                    self.cs.set_high();
                    self.spi = Some(s);
                    self.ping_a = Some(b);
                    self.ping_b = Some(alt_buf);
                    return;
                }
            };

            // Overlap CPU byte-swap/rotation packing (+ optional X-Ray) of the NEXT chunk
            // (including across disjoint band boundaries) into `alt_buf` while DMA streams `cur_buf`.
            let next = next_chunk().map(|(ny, nr, n_band_end)| {
                let nbytes =
                    Self::pack_rows_rotated_swap(&mut alt_buf, fb, ny, nr, rotation, xray_opt);
                (ny, nbytes, n_band_end)
            });

            let (done_spi, done_buf) = xfer.wait();
            self.cs.set_high();
            spi = done_spi;

            let Some((ny, nbytes, n_band_end)) = next else {
                self.spi = Some(spi);
                self.ping_a = Some(done_buf);
                self.ping_b = Some(alt_buf);
                return;
            };
            cur_buf = alt_buf;
            alt_buf = done_buf;
            cur_y = ny;
            cur_bytes = nbytes;
            cur_band_end = n_band_end;
        }
    }
}

#[inline]
fn rotate_xray_rect(rect: XrayRect, rotation: DisplayRotation) -> XrayRect {
    if rect.is_empty() || rotation == DisplayRotation::Deg0 {
        return rect;
    }
    let logical_w = LCD_W / (HIDPI_SCALE as u16);
    let logical_h = LCD_H / (HIDPI_SCALE as u16);
    let x0 = i32::from(rect.x).max(0);
    let y0 = i32::from(rect.y).max(0);
    let x1 = i32::from(rect.x).saturating_add(i32::from(rect.w));
    let y1 = i32::from(rect.y).saturating_add(i32::from(rect.h));
    if x1 <= x0 || y1 <= y0 {
        return XrayRect::default();
    }
    let Some(pr) = PhysicalRect::new(x0 as u16, y0 as u16, (x1 - x0) as u16, (y1 - y0) as u16)
    else {
        return XrayRect::default();
    };
    let Some(rot) = rotation.rotate_physical_rect(pr, logical_w, logical_h) else {
        return XrayRect::default();
    };
    XrayRect {
        x: rot.x() as i16,
        y: rot.y() as i16,
        w: rot.width(),
        h: rot.height(),
    }
}

fn rotate_xray_state(xray: &XrayState, rotation: DisplayRotation) -> XrayState {
    if rotation == DisplayRotation::Deg0 {
        return *xray;
    }
    let mut out = *xray;
    out.selected = rotate_xray_rect(xray.selected, rotation);
    out.hovered = rotate_xray_rect(xray.hovered, rotation);
    let [pt, pr, pb, pl] = xray.pad;
    out.pad = match rotation {
        DisplayRotation::Deg0 => [pt, pr, pb, pl],
        DisplayRotation::Deg90 => [pl, pt, pr, pb],
        DisplayRotation::Deg180 => [pb, pl, pt, pr],
        DisplayRotation::Deg270 => [pr, pb, pl, pt],
    };
    let count = usize::from(xray.box_count).min(out.boxes.len());
    for b in &mut out.boxes[..count] {
        b.rect = rotate_xray_rect(b.rect, rotation);
    }
    out
}

#[inline]
fn blend_pixel_rgb565_swapped(slot: &mut [u8], r: u8, g: u8, b: u8, alpha: u16) {
    let dst = u16::from_be_bytes([slot[0], slot[1]]);
    let dr = (dst >> 11) & 0x1F;
    let dg = (dst >> 5) & 0x3F;
    let db = dst & 0x1F;

    let sr = (r >> 3) as u16;
    let sg = (g >> 2) as u16;
    let sb = (b >> 3) as u16;

    let inv = 255 - alpha;
    let or = (sr * alpha + dr * inv + 127) / 255;
    let og = (sg * alpha + dg * inv + 127) / 255;
    let ob = (sb * alpha + db * inv + 127) / 255;

    let bytes = ((or << 11) | (og << 5) | ob).to_be_bytes();
    slot[0] = bytes[0];
    slot[1] = bytes[1];
}

#[inline]
fn set_pixel_rgb565_swapped(slot: &mut [u8], r: u8, g: u8, b: u8) {
    let out = (((r >> 3) as u16) << 11) | (((g >> 2) as u16) << 5) | ((b >> 3) as u16);
    let bytes = out.to_be_bytes();
    slot[0] = bytes[0];
    slot[1] = bytes[1];
}

#[inline]
fn blend_span(row: &mut [u8], x_start: i32, x0: i32, x1: i32, rgb: (u8, u8, u8), alpha: u16) {
    let row_w = (row.len() / 2) as i32;
    let a = (x0 - x_start).max(0);
    let b = (x1 - x_start).min(row_w);
    if a >= b {
        return;
    }
    if alpha >= 255 {
        for px in a..b {
            let off = (px as usize) * 2;
            set_pixel_rgb565_swapped(&mut row[off..off + 2], rgb.0, rgb.1, rgb.2);
        }
    } else {
        for px in a..b {
            let off = (px as usize) * 2;
            blend_pixel_rgb565_swapped(&mut row[off..off + 2], rgb.0, rgb.1, rgb.2, alpha);
        }
    }
}

fn draw_rect_outline_scanline(
    row: &mut [u8],
    x_start: i32,
    py: i32,
    rect: XrayRect,
    rgb: (u8, u8, u8),
    alpha: u16,
    thickness: i32,
) {
    if rect.is_empty() {
        return;
    }
    let rx0 = rect.x as i32 * HIDPI_SCALE;
    let ry0 = rect.y as i32 * HIDPI_SCALE;
    let rx1 = (rect.x as i32 + rect.w as i32) * HIDPI_SCALE;
    let ry1 = (rect.y as i32 + rect.h as i32) * HIDPI_SCALE;
    let thickness = thickness * HIDPI_SCALE;
    if py < ry0 || py >= ry1 {
        return;
    }
    if py < ry0 + thickness || py >= ry1 - thickness {
        blend_span(row, x_start, rx0, rx1, rgb, alpha);
    } else {
        blend_span(row, x_start, rx0, (rx0 + thickness).min(rx1), rgb, alpha);
        blend_span(row, x_start, (rx1 - thickness).max(rx0), rx1, rgb, alpha);
    }
}

fn draw_rect_fill_scanline(
    row: &mut [u8],
    x_start: i32,
    py: i32,
    rect: XrayRect,
    rgb: (u8, u8, u8),
    alpha: u16,
) {
    if rect.is_empty() {
        return;
    }
    let rx0 = rect.x as i32 * HIDPI_SCALE;
    let ry0 = rect.y as i32 * HIDPI_SCALE;
    let rx1 = (rect.x as i32 + rect.w as i32) * HIDPI_SCALE;
    let ry1 = (rect.y as i32 + rect.h as i32) * HIDPI_SCALE;
    if py < ry0 || py >= ry1 {
        return;
    }
    blend_span(row, x_start, rx0, rx1, rgb, alpha);
}

fn draw_corner_ticks_scanline(
    row: &mut [u8],
    x_start: i32,
    py: i32,
    rect: XrayRect,
    rgb: (u8, u8, u8),
) {
    if rect.is_empty() {
        return;
    }
    let rx0 = rect.x as i32 * HIDPI_SCALE;
    let ry0 = rect.y as i32 * HIDPI_SCALE;
    let rx1 = (rect.x as i32 + rect.w as i32) * HIDPI_SCALE;
    let ry1 = (rect.y as i32 + rect.h as i32) * HIDPI_SCALE;
    let tick = (5 * HIDPI_SCALE)
        .min((rx1 - rx0) / 3)
        .min((ry1 - ry0) / 3)
        .max(2);
    if py >= ry0 && py < ry0 + HIDPI_SCALE || py >= ry1 - HIDPI_SCALE && py < ry1 {
        blend_span(row, x_start, rx0, rx0 + tick, rgb, 255);
        blend_span(row, x_start, rx1 - tick, rx1, rgb, 255);
    } else if (py >= ry0 && py < ry0 + tick) || (py >= ry1 - tick && py < ry1) {
        blend_span(row, x_start, rx0, rx0 + HIDPI_SCALE, rgb, 255);
        blend_span(row, x_start, rx1 - HIDPI_SCALE, rx1, rgb, 255);
    }
}

fn composite_xray_scanline(row: &mut [u8], x_start: i32, py: i32, xray: &XrayState) {
    if xray.show_all() {
        for b in xray.active_boxes() {
            let rgb = match b.kind {
                1 => (52, 211, 153),
                2 => (251, 191, 36),
                3 => (167, 139, 250),
                _ => (56, 189, 248),
            };
            draw_rect_outline_scanline(row, x_start, py, b.rect, rgb, 145, 1);
        }
    }

    let focus = if !xray.hovered.is_empty() {
        xray.hovered
    } else {
        xray.selected
    };
    if xray.show_padding() && !focus.is_empty() {
        let [pt, pr, pb, pl] = xray.pad;
        if pt > 0 || pr > 0 || pb > 0 || pl > 0 {
            let fx0 = focus.x as i32 * HIDPI_SCALE;
            let fy0 = focus.y as i32 * HIDPI_SCALE;
            let fx1 = (focus.x as i32 + focus.w as i32) * HIDPI_SCALE;
            let fy1 = (focus.y as i32 + focus.h as i32) * HIDPI_SCALE;
            let pt = pt as i32 * HIDPI_SCALE;
            let pr = pr as i32 * HIDPI_SCALE;
            let pb = pb as i32 * HIDPI_SCALE;
            let pl = pl as i32 * HIDPI_SCALE;
            if py >= fy0 && py < fy1 {
                if py < fy0 + pt || py >= fy1 - pb {
                    blend_span(row, x_start, fx0, fx1, (34, 197, 94), 85);
                } else {
                    if pl > 0 {
                        blend_span(row, x_start, fx0, (fx0 + pl).min(fx1), (34, 197, 94), 85);
                    }
                    if pr > 0 {
                        blend_span(row, x_start, (fx1 - pr).max(fx0), fx1, (34, 197, 94), 85);
                    }
                }
            }
        }
    }

    if !xray.selected.is_empty() {
        draw_rect_fill_scanline(row, x_start, py, xray.selected, (129, 140, 248), 72);
        draw_rect_outline_scanline(row, x_start, py, xray.selected, (168, 85, 247), 255, 2);
        draw_corner_ticks_scanline(row, x_start, py, xray.selected, (248, 250, 252));
    }

    if !xray.hovered.is_empty() {
        draw_rect_fill_scanline(row, x_start, py, xray.hovered, (56, 189, 248), 60);
        draw_rect_outline_scanline(row, x_start, py, xray.hovered, (56, 189, 248), 255, 1);
        draw_corner_ticks_scanline(row, x_start, py, xray.hovered, (224, 242, 254));
    }
}

/// CST9220 capacitive touch controller over shared `I2C0` (`0x5A`, 400 kHz).
pub struct Cst9220 {
    i2c: Rc<RefCell<I2c<'static, esp_hal::Blocking>>>,
    int_pin: Input<'static>,
    ready: bool,
    legacy_no_ack: bool,
    chip_id: u16,
    project_id: u16,
    pressed: bool,
    last_x: u16,
    last_y: u16,
    last_poll_ms: u64,
    err_streak: u8,
}

impl Cst9220 {
    const ADDR: u8 = 0x5A;
    const REPORT_ACK: u8 = 0xAB;

    pub fn new(i2c: Rc<RefCell<I2c<'static, esp_hal::Blocking>>>, int_pin: Input<'static>) -> Self {
        let mut this = Self {
            i2c,
            int_pin,
            ready: false,
            legacy_no_ack: false,
            chip_id: 0,
            project_id: 0,
            pressed: false,
            last_x: 0,
            last_y: 0,
            last_poll_ms: 0,
            err_streak: 0,
        };
        this.probe();
        this
    }

    fn write_cmd(&mut self, reg: u16) -> bool {
        self.i2c
            .borrow_mut()
            .write(Self::ADDR, &reg.to_be_bytes())
            .is_ok()
    }

    fn read_reg(&mut self, reg: u16, buf: &mut [u8]) -> bool {
        // Match `esp_lcd_touch_cst9220.c`: separate 2-byte register write + STOP, then read.
        let mut bus = self.i2c.borrow_mut();
        bus.write(Self::ADDR, &reg.to_be_bytes()).is_ok() && bus.read(Self::ADDR, buf).is_ok()
    }

    fn probe(&mut self) {
        let delay = Delay::new();
        // CST9220 needs ~150-300 ms after VCC_3V3 rises before answering I2C; retry cleanly.
        for _attempt in 0..8 {
            // Enter D101 report/info page (matches esp_lcd_touch_cst9220.c)
            if self.write_cmd(0xD101) {
                delay.delay_millis(12);
                let mut id_buf = [0u8; 4];
                if self.read_reg(0xD204, &mut id_buf) {
                    let project_id = u16::from_le_bytes([id_buf[0], id_buf[1]]);
                    let chip_id = u16::from_le_bytes([id_buf[2], id_buf[3]]);
                    if chip_id != 0 {
                        self.project_id = project_id;
                        self.chip_id = chip_id;
                        self.legacy_no_ack = project_id == 0x542F;
                        if self.legacy_no_ack {
                            let _ = self.write_cmd(0xD109);
                            delay.delay_millis(10);
                        }
                        self.ready = true;
                        return;
                    }
                }
            }
            delay.delay_millis(50);
        }
    }

    #[allow(dead_code)]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn chip_id(&self) -> u16 {
        self.chip_id
    }

    /// Poll touch state and emit a `mirui` `InputEvent` in rotated logical coordinates
    /// matching `rotation`.
    ///
    /// NOTE: CST9220 `INT` (`GPIO6`) is a short falling-edge pulse rather than a
    /// steady level-held line, and the controller holds each report until `0xAB`
    /// ACK is written. We therefore poll `0xD000` immediately whenever `INT` is low
    /// or a finger is pressed, with a 40 ms idle fallback poll when no finger is down.
    pub fn poll_event(&mut self, rotation: DisplayRotation) -> Option<InputEvent> {
        if !self.ready {
            return None;
        }
        let now = now_ms();
        if !self.pressed && self.int_pin.is_high() && now.saturating_sub(self.last_poll_ms) < 40 {
            return None;
        }
        self.last_poll_ms = now;

        let to_logical = |px: u16| Fixed::from_ratio(i32::from(px), HIDPI_SCALE);
        let mut report = [0u8; 15];
        if !self.read_reg(0xD000, &mut report) {
            self.err_streak = self.err_streak.saturating_add(1);
            if self.pressed && self.err_streak >= 3 {
                self.pressed = false;
                return Some(InputEvent::PointerUp {
                    kind: PointerKind::Touch,
                    id: 0,
                    x: to_logical(self.last_x),
                    y: to_logical(self.last_y),
                    button: PointerButton::Primary,
                });
            }
            return None;
        }
        self.err_streak = 0;

        let empty_header = report[..7].iter().all(|&b| b == 0);
        // Release the current frame immediately so CST9220 never stalls on its internal timeout.
        if !self.legacy_no_ack && !empty_header && report[0] != Self::REPORT_ACK {
            let _ = self
                .i2c
                .borrow_mut()
                .write(Self::ADDR, &[0xD0, 0x00, Self::REPORT_ACK]);
        }

        // Empty header -> no active points.
        if empty_header {
            if self.pressed {
                self.pressed = false;
                return Some(InputEvent::PointerUp {
                    kind: PointerKind::Touch,
                    id: 0,
                    x: to_logical(self.last_x),
                    y: to_logical(self.last_y),
                    button: PointerButton::Primary,
                });
            }
            return None;
        }
        // ACK-only or malformed frame -> keep previous state.
        if report[0] == Self::REPORT_ACK || report[6] != Self::REPORT_ACK {
            return None;
        }

        let count = (report[5] & 0x7F).min(2);
        let mut active: Option<(u16, u16)> = None;
        for i in 0..usize::from(count) {
            let off = if i == 0 { 0 } else { i * 5 + 2 };
            let status = report[off] & 0x0F;
            if (status >> 1) == 3 {
                let x = ((u16::from(report[off + 1]) << 4) | (u16::from(report[off + 3]) >> 4))
                    .min(LCD_W - 1);
                let y = ((u16::from(report[off + 2]) << 4) | (u16::from(report[off + 3]) & 0x0F))
                    .min(LCD_H - 1);
                active = Some((x, y));
                break;
            }
        }

        match active {
            Some((raw_x, raw_y)) => {
                let (x, y) = rotation
                    .unrotate_pixel(raw_x, raw_y, LCD_W, LCD_H)
                    .unwrap_or((raw_x, raw_y));
                let was_pressed = self.pressed;
                let moved = x != self.last_x || y != self.last_y;
                self.pressed = true;
                self.last_x = x;
                self.last_y = y;
                if !was_pressed {
                    Some(InputEvent::PointerDown {
                        kind: PointerKind::Touch,
                        id: 0,
                        x: to_logical(x),
                        y: to_logical(y),
                        button: PointerButton::Primary,
                    })
                } else if moved {
                    Some(InputEvent::PointerMove {
                        kind: PointerKind::Touch,
                        id: 0,
                        x: to_logical(x),
                        y: to_logical(y),
                    })
                } else {
                    None
                }
            }
            None => {
                if self.pressed {
                    self.pressed = false;
                    Some(InputEvent::PointerUp {
                        kind: PointerKind::Touch,
                        id: 0,
                        x: to_logical(self.last_x),
                        y: to_logical(self.last_y),
                        button: PointerButton::Primary,
                    })
                } else {
                    None
                }
            }
        }
    }
}

/// Non-blocking haptic vibration motor controller (`GPIO8`, active-high).
pub struct HapticMotor {
    pin: Output<'static>,
    off_at_ms: Option<u64>,
    enabled: bool,
}

impl HapticMotor {
    pub fn new(pin: Output<'static>) -> Self {
        Self {
            pin,
            off_at_ms: None,
            enabled: true,
        }
    }

    #[allow(dead_code)]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.pin.set_low();
            self.off_at_ms = None;
        }
    }

    pub fn pulse(&mut self, duration_ms: u64) {
        if !self.enabled {
            return;
        }
        self.pin.set_high();
        self.off_at_ms = Some(now_ms().saturating_add(duration_ms));
    }

    pub fn tick(&mut self) {
        if let Some(deadline) = self.off_at_ms
            && now_ms() >= deadline
        {
            self.pin.set_low();
            self.off_at_ms = None;
        }
    }
}

/// Debounced edge + long-press detector for the physical AI side button (`GPIO7`, active-low).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonAction {
    None,
    ShortClick,
    LongHoldBootloader,
}

pub struct SideButton {
    pin: Input<'static>,
    was_low: bool,
    pressed_since_ms: u64,
    last_edge_ms: u64,
}

impl SideButton {
    pub fn new(pin: Input<'static>) -> Self {
        Self {
            pin,
            was_low: false,
            pressed_since_ms: 0,
            last_edge_ms: 0,
        }
    }

    pub fn poll_action(&mut self) -> ButtonAction {
        let low = self.pin.is_low();
        let now = now_ms();
        if low && !self.was_low {
            self.was_low = true;
            self.pressed_since_ms = now;
            return ButtonAction::None;
        }
        if low && self.was_low {
            if now.saturating_sub(self.pressed_since_ms) >= 1500 {
                return ButtonAction::LongHoldBootloader;
            }
            return ButtonAction::None;
        }
        if !low && self.was_low {
            self.was_low = false;
            let held = now.saturating_sub(self.pressed_since_ms);
            if (35..1500).contains(&held) && now.saturating_sub(self.last_edge_ms) > 180 {
                self.last_edge_ms = now;
                return ButtonAction::ShortClick;
            }
        }
        ButtonAction::None
    }
}

#[inline]
pub fn now_ms() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
}

#[inline]
pub fn now_us() -> u64 {
    Instant::now().duration_since_epoch().as_micros()
}

#[inline]
pub fn clock_ns() -> u64 {
    now_us().saturating_mul(1000)
}

/// Construct the QSPI3 + AXI DMA bus for the CO5300 panel using 20-row (`19,200 B`)
/// internal HP SRAM ping-pong TX buffers (zero PSRAM writeback or bus contention).
#[allow(clippy::too_many_arguments)]
pub fn init_co5300(
    spi3: esp_hal::peripherals::SPI3<'static>,
    dma_ch: esp_hal::peripherals::DMA_AXI_CH0<'static>,
    scl: AnyPin<'static>,
    d0: AnyPin<'static>,
    d1: AnyPin<'static>,
    d2: AnyPin<'static>,
    d3: AnyPin<'static>,
    cs_pin: AnyPin<'static>,
    rst_pin: AnyPin<'static>,
    te_pin: AnyPin<'static>,
) -> Co5300 {
    let rx_buf = esp_hal::dma_rx_buffer!(16).expect("spi3 dma rx");
    let cmd_tx_buf = esp_hal::dma_tx_buffer!(64).expect("spi3 dma cmd tx");
    let ping_a = esp_hal::dma_tx_buffer!(DMA_PING_CAP).expect("spi3 dma ping_a");
    let ping_b = esp_hal::dma_tx_buffer!(DMA_PING_CAP).expect("spi3 dma ping_b");

    let spi = Spi::new(
        spi3,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(40))
            .with_mode(SpiMode::_0),
    )
    .expect("SPI3 init")
    .with_sck(scl)
    .with_sio0(d0)
    .with_sio1(d1)
    .with_sio2(d2)
    .with_sio3(d3)
    .with_dma(dma_ch)
    .with_buffers(rx_buf, cmd_tx_buf);

    let out_cfg = OutputConfig::default().with_drive_strength(DriveStrength::_20mA);
    let cs = Output::new(cs_pin, Level::High, out_cfg);
    let rst = Output::new(rst_pin, Level::High, OutputConfig::default());
    let te = Input::new(te_pin, InputConfig::default().with_pull(Pull::Down));

    let mut lcd = Co5300::new(spi, ping_a, ping_b, cs, rst, te);
    lcd.init();
    // Boost QSPI pixel clock from safe 40 MHz init speed to full 80 MHz (320 Mbps wire rate!).
    lcd.set_qspi_mhz(80);
    lcd
}

/// Standard UM10204 §3.1.16 open-drain I2C bus recovery before attaching the
/// hardware I2C peripheral: clocks SCL up to 16 times if a slave (such as the
/// VBAT-powered BQ27220 or a mid-read CST9220/BMI270 interrupted by a warm
/// reset) is holding SDA low, then emits a clean STOP condition.
/// Returns `(sda_was_high, sda_now_high, pulses_sent)`.
pub fn recover_i2c_bus(sda: &mut AnyPin<'static>, scl: &mut AnyPin<'static>) -> (bool, bool, u8) {
    let delay = Delay::new();
    let od_cfg = OutputConfig::default()
        .with_drive_mode(DriveMode::OpenDrain)
        .with_pull(Pull::Up);
    let mut sda_pin = Flex::new(sda.reborrow());
    let mut scl_pin = Flex::new(scl.reborrow());
    sda_pin.apply_output_config(&od_cfg);
    scl_pin.apply_output_config(&od_cfg);
    sda_pin.set_high();
    scl_pin.set_high();
    sda_pin.set_output_enable(true);
    scl_pin.set_output_enable(true);
    sda_pin.set_input_enable(true);
    scl_pin.set_input_enable(true);
    delay.delay_micros(10);

    let sda_before = sda_pin.is_high();
    let mut pulses = 0u8;
    if !sda_before {
        for _ in 0..16 {
            scl_pin.set_low();
            delay.delay_micros(6);
            scl_pin.set_high();
            delay.delay_micros(6);
            pulses += 1;
            if sda_pin.is_high() {
                break;
            }
        }
    }
    // Emit a clean STOP condition (SCL low -> SDA low -> SCL high -> SDA high)
    // without generating a spurious START so any wedged slave returns to idle.
    scl_pin.set_low();
    delay.delay_micros(6);
    sda_pin.set_low();
    delay.delay_micros(6);
    scl_pin.set_high();
    delay.delay_micros(6);
    sda_pin.set_high();
    delay.delay_micros(10);
    let sda_after = sda_pin.is_high();
    (sda_before, sda_after, pulses)
}

/// Construct the shared `I2C0` @ 400 kHz bus (used by ES8311 codec init and CST9220 touch),
/// running open-drain 16-clock bus recovery first to clear slaves wedged across warm resets.
pub fn init_i2c0(
    i2c0: esp_hal::peripherals::I2C0<'static>,
    mut sda: AnyPin<'static>,
    mut scl: AnyPin<'static>,
) -> (I2c<'static, esp_hal::Blocking>, (bool, bool, u8)) {
    let rec = recover_i2c_bus(&mut sda, &mut scl);
    let bus = I2c::new(
        i2c0,
        I2cConfig::default()
            .with_frequency(Rate::from_khz(400))
            .with_software_timeout(SoftwareTimeout::Transaction(Duration::from_millis(5))),
    )
    .expect("I2C0 init")
    .with_sda(sda)
    .with_scl(scl);
    (bus, rec)
}

/// Construct the CST9220 touch driver on an already-initialized shared `I2C0` bus.
pub fn init_touch_on_i2c(
    i2c: Rc<RefCell<I2c<'static, esp_hal::Blocking>>>,
    int_pin: AnyPin<'static>,
) -> Cst9220 {
    let int_in = Input::new(int_pin, InputConfig::default().with_pull(Pull::Up));
    Cst9220::new(i2c, int_in)
}
