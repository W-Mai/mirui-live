//! Tier 3 left (`H2`, `0x50`) and right (`H1`, `0x51`) 2x10P pin-header expansion slots
//! for ESP-Mosaico (ESP32-S31).
//!
//! Hardware architecture verified against official Espressif `esp-mosaico/esp-mosaico-bsp`:
//! - v1.2 boards expose a dedicated `I2C1` bus (`SDA = GPIO0`, `SCL = GPIO1`, 100 kHz).
//! - v1.0 boards share the mainboard `I2C0` bus (`SDA = GPIO0`, `SCL = GPIO1`).
//! - Each 2x10P pin-header expansion module carries an AT24C02 I2C EEPROM addressed via A0:
//!   * `H2` slot: `GPIO14 = LOW`  -> `0x50` (camera EEPROM is internally fixed at `0x50`;
//!     `GPIO14` doubles as `DVP_D4` while camera streaming is active)
//!   * `H1` slot: `GPIO39 = HIGH` -> `0x51` (mounted 180° relative to `H2`)
//! - **Multi-function Interaction Module (`0x16`)** (auto-detected on either `H2` or `H1`):
//!   * 6x WS2812 RGB LEDs: `GPIO15` (`H2`) / `GPIO38` (`H1`), driven via hardware RMT @ 10 MHz
//!   * 2x Capacitive Touch & Key Pads (`KEY_L`/`KEY_R`):
//!     - `H2`: `GPIO13` (`LP_TOUCH CH7`) / `GPIO12` (`LP_TOUCH CH6`)
//!     - `H1`: `GPIO11` (`LP_TOUCH CH5`) / `GPIO10` (`LP_TOUCH CH4`)
//!       Driven by ESP32-S31's hardware `LP_TOUCH` v3 peripheral (detects both bare-finger
//!       capacitive touches AND mechanical key-to-GND presses on shared pads).
//!   * IR NEC 38 kHz Transmitter (AO3400A MOSFET): `GPIO48` (`H2`) / `GPIO47` (`H1`) via RMT
//!   * AS312 PIR Motion Sensor (active-high): `GPIO4` (`H2`) / `GPIO5` (`H1`)
//!   * GL5506 Photoresistor (LDR): `GPIO53` (`ADC2_CH3`, P-side, `H2`) /
//!     `GPIO46` (`ADC1_CH4`, N-side, `H1`)
//! - **Camera Module (`0x07`, `H2` only)**:
//!   * Live 8-bit DVP capture (`OV3640` / `SC101IOT`) via [`DvpCamera`] (`LCD_CAM` + `DMA_AXI_CH1`)
//!   * Supplemental Flash LED: `GPIO34` (active-low open-drain; LOW = ON, HIGH = OFF)
//!   * Sensor `PWDN`: `GPIO48` (active-high) & `RESET`: `GPIO53` (active-low)

use alloc::format;
use alloc::string::String;
use core::fmt::Write;

use esp_hal::{
    Blocking,
    analog::adc::{Adc, AdcConfig, AdcPin, Attenuation},
    delay::Delay,
    gpio::{AnyPin, DriveMode, Flex, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::{Config as I2cConfig, Error as I2cError, I2c, SoftwareTimeout},
    peripherals::{ADC1, ADC2, DMA_AXI_CH1, GPIO46, GPIO53, I2C1, LCD_CAM, RMT, RMT_CH0},
    rmt::{CarrierConfig, PulseCode, Rmt, RmtConfig, TxConfig},
    time::{Duration, Rate},
};
use mirui::input::event::input::PhysicalKey;
use mirui_live_esp32s31_mosaico::pure::{
    SlotDebouncer, encode_ir_nec_frame, extract_eeprom_board_name, normalize_s31_ldr_adc,
    parse_aht30_sample, parse_mosaico_eeprom_v1, scale_ws2812_grb, sht4x_crc8,
};
use mirui_mosaico::{MosaicoSlotInput, MosaicoTelemetry, SlotControl, SlotModuleKind};

use crate::audio::SharedI2c;
use crate::board::now_ms;
use crate::camera::{CameraInputSignals, CameraStats, DvpCamera};

const EEPROM_LEFT_ADDR: u8 = 0x50;
const EEPROM_RIGHT_ADDR: u8 = 0x51;

// Official `mosaico_board_type_t` identifiers from `esp-mosaico-bsp/mosaico_module_mgr.h`.
const BOARD_TYPE_HANDLE: u8 = 0x04;
const BOARD_TYPE_CAMERA: u8 = 0x07;
const BOARD_TYPE_SENSOR: u8 = 0x08;
const BOARD_TYPE_TOF: u8 = 0x10;
const BOARD_TYPE_MATRIX_LED: u8 = 0x11;
const BOARD_TYPE_THERMAL: u8 = 0x12;
const BOARD_TYPE_INTERACT: u8 = 0x16;
const BOARD_TYPE_KEY_ARRAY: u8 = 0x20;
const BOARD_TYPE_ROTARY_KNOB: u8 = 0x21;
const BOARD_TYPE_LIGHTING_CTRL: u8 = 0x22;
const BOARD_TYPE_TOUCH_EXP: u8 = 0x24;
const BOARD_TYPE_IR_ENV: u8 = 0x26;

// Common I2C environment sensor addresses on ESP-Mosaico expansion modules.
const ENV_AHT30_ADDR: u8 = 0x38;
const ENV_SHT4X_ADDR: u8 = 0x44;

/// WS2812 LED count per module kind.
const INTERACT_LED_COUNT: usize = 6;
const MATRIX_LED_COUNT: usize = 64;

/// Capacitive touch threshold matching Espressif `mosaico_module_interact.c`.
const TOUCH_ACTIVE_THRESHOLD: u16 = 500;

/// ESP32-S31 `LP_TOUCH` channel indices (`ch = gpio - 6`, from `esp32s31/touch_sensor_channel.h`).
const TOUCH_CH_H1_KEY_R: u8 = 4; // GPIO10
const TOUCH_CH_H1_KEY_L: u8 = 5; // GPIO11
const TOUCH_CH_H2_KEY_R: u8 = 6; // GPIO12
const TOUCH_CH_H2_KEY_L: u8 = 7; // GPIO13

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnvPending {
    None,
    Aht30(u64),
    Sht4x(u64),
}

pub enum SlotBus {
    Shared(SharedI2c),
    Dedicated(I2c<'static, Blocking>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum I2cProbeResult {
    Ack,
    Nack,
    BusFault,
}

impl SlotBus {
    pub fn dedicated_i2c1(
        i2c1: I2C1<'static>,
        mut sda: AnyPin<'static>,
        mut scl: AnyPin<'static>,
    ) -> Self {
        let _ = crate::board::recover_i2c_bus(&mut sda, &mut scl);
        // Match official `esp-mosaico-bsp` (`EEPROM_I2C_FREQ_HZ = 100000U`).
        let bus = I2c::new(
            i2c1,
            I2cConfig::default()
                .with_frequency(Rate::from_khz(100))
                .with_software_timeout(SoftwareTimeout::Transaction(Duration::from_millis(40))),
        )
        .expect("I2C1 subboard init")
        .with_sda(sda)
        .with_scl(scl);
        Self::Dedicated(bus)
    }

    fn is_dedicated(&self) -> bool {
        matches!(self, Self::Dedicated(_))
    }

    fn probe_addr(&mut self, addr: u8) -> I2cProbeResult {
        let res = match self {
            Self::Shared(i2c) => i2c.borrow_mut().write(addr, &[]),
            Self::Dedicated(i2c) => i2c.write(addr, &[]),
        };
        match res {
            Ok(()) => I2cProbeResult::Ack,
            Err(I2cError::AcknowledgeCheckFailed(_)) => I2cProbeResult::Nack,
            Err(_) => I2cProbeResult::BusFault,
        }
    }

    pub(crate) fn write(&mut self, addr: u8, bytes: &[u8]) -> bool {
        match self {
            Self::Shared(i2c) => i2c.borrow_mut().write(addr, bytes).is_ok(),
            Self::Dedicated(i2c) => i2c.write(addr, bytes).is_ok(),
        }
    }

    pub(crate) fn read(&mut self, addr: u8, dst: &mut [u8]) -> bool {
        match self {
            Self::Shared(i2c) => i2c.borrow_mut().read(addr, dst).is_ok(),
            Self::Dedicated(i2c) => i2c.read(addr, dst).is_ok(),
        }
    }

    pub(crate) fn write_read(&mut self, addr: u8, tx: &[u8], rx: &mut [u8]) -> bool {
        match self {
            Self::Shared(i2c) => i2c.borrow_mut().write_read(addr, tx, rx).is_ok(),
            Self::Dedicated(i2c) => i2c.write_read(addr, tx, rx).is_ok(),
        }
    }
}

/// Apply ESP-IDF's exact 3-step `adc_ll_enable_refgen()` startup sequence on ESP32-S31.
///
/// Upstream `esp-hal` (`src/analog/adc/s31.rs`) sets `rtc_pre_charge = 1` simultaneously with
/// `rtc_xpd_refgen = 1` and leaves it asserted on every `Adc::read_blocking()`, shorting the
/// SAR reference generator. Running this once after `Adc::new` puts refgen into its normal
/// active state (`xpd = 1, pre_charge = 0, ref_delay = 1`), and [`s31_adc_oneshot`] performs
/// conversions directly without re-asserting `rtc_pre_charge`.
fn fix_s31_adc_refgen() {
    // SAFETY: `ADC` (`0x2081_5000`) refgen control is exclusively owned by `SubboardManager` on Core 0.
    let adc = unsafe { esp32s31::ADC::steal() };
    let r = adc.ref_control().read();
    if r.rtc_xpd_refgen().bit_is_set()
        && r.rtc_ref_delay().bit_is_set()
        && r.rtc_pre_charge().bit_is_clear()
    {
        return;
    }
    let delay = Delay::new();
    adc.ref_control().modify(|_, w| {
        w.rtc_xpd_refgen()
            .clear_bit()
            .rtc_pre_charge()
            .set_bit()
            .rtc_ref_delay()
            .clear_bit()
    });
    delay.delay_micros(2);
    adc.ref_control().modify(|_, w| {
        w.rtc_pre_charge()
            .clear_bit()
            .rtc_xpd_refgen()
            .set_bit()
            .rtc_ref_delay()
            .clear_bit()
    });
    delay.delay_micros(600);
    adc.ref_control().modify(|_, w| {
        w.rtc_xpd_refgen()
            .set_bit()
            .rtc_pre_charge()
            .clear_bit()
            .rtc_ref_delay()
            .set_bit()
    });
    delay.delay_micros(2);
}

/// Direct bounded oneshot SAR ADC read on ESP32-S31 preserving `rtc_pre_charge = 0`.
///
/// Mirrors `esp-hal/src/analog/adc/s31.rs` pattern/trigger/poll registers without calling
/// `esp-hal`'s buggy `enable_refgen()`, avoiding both shorted-refgen readings and a 600 µs
/// Core 0 busy-wait on every 5 Hz poll.
fn s31_adc_oneshot(unit2: bool, channel: u8) -> Option<u16> {
    const ADC_DATA_MASK: u32 = 0x1_FFFF;
    const FORCE_XPD_SAR_PU: u8 = 3;
    const TRIGGER_MODE_SW: u8 = 2;
    const TRIGGER_MODE_OFF: u8 = 0;

    fix_s31_adc_refgen();
    // SAFETY: `ADC1`/`ADC2` peripheral guards are held by `SubboardManager` on Core 0 and no
    // other core or interrupt accesses `APB_SARADC` (`esp32s31::ADC`).
    let adc = unsafe { esp32s31::ADC::steal() };
    adc.ctrl2().modify(|_, w| w.timer_en().clear_bit());
    adc.ctrl0()
        .modify(|_, w| unsafe { w.xpd_sar1_force().bits(FORCE_XPD_SAR_PU) });
    adc.ctrl1()
        .modify(|_, w| unsafe { w.xpd_sar2_force().bits(FORCE_XPD_SAR_PU) });

    let entry = (u32::from(channel & 0xF) << 2) << 18;
    if !unit2 {
        adc.ctrl0().modify(|_, w| {
            w.sar1_continue_mode_en()
                .clear_bit()
                .sar1_trigger_stop()
                .set_bit()
        });
        adc.ctrl0()
            .modify(|_, w| unsafe { w.sar1_patt_type().set_bit().sar1_patt_len().bits(0) });
        adc.sar1_patt_tab1()
            .write(|w| unsafe { w.sar1_patt_tab1().bits(entry) });
        adc.ctrl0().modify(|_, w| w.sar1_patt_p_clear().set_bit());
        adc.ctrl0().modify(|_, w| w.sar1_patt_p_clear().clear_bit());
        adc.int_clr().write(|w| w.sar1_done().clear_bit_by_one());
        adc.ctrl0()
            .modify(|_, w| unsafe { w.sar1_trigger_mode().bits(TRIGGER_MODE_SW) });
        adc.ctrl0().modify(|_, w| w.sar1_trigger_start().set_bit());

        let mut done = false;
        for _ in 0..10_000 {
            if adc.int_raw().read().sar1_done().bit_is_set() {
                done = true;
                break;
            }
        }
        let val = done.then(|| {
            (adc.sar1_data_status().read().apb_saradc1_data().bits() & ADC_DATA_MASK) as u16
        });
        adc.int_clr().write(|w| w.sar1_done().clear_bit_by_one());
        adc.ctrl0()
            .modify(|_, w| unsafe { w.sar1_trigger_mode().bits(TRIGGER_MODE_OFF) });
        val
    } else {
        adc.ctrl1().modify(|_, w| {
            w.sar2_continue_mode_en()
                .clear_bit()
                .sar2_trigger_stop()
                .set_bit()
        });
        adc.ctrl1()
            .modify(|_, w| unsafe { w.sar2_patt_type().set_bit().sar2_patt_len().bits(0) });
        adc.sar2_patt_tab1()
            .write(|w| unsafe { w.sar2_patt_tab1().bits(entry) });
        adc.ctrl1().modify(|_, w| w.sar2_patt_p_clear().set_bit());
        adc.ctrl1().modify(|_, w| w.sar2_patt_p_clear().clear_bit());
        adc.int_clr().write(|w| w.sar2_done().clear_bit_by_one());
        adc.ctrl1()
            .modify(|_, w| unsafe { w.sar2_trigger_mode().bits(TRIGGER_MODE_SW) });
        adc.ctrl1().modify(|_, w| w.sar2_trigger_start().set_bit());

        let mut done = false;
        for _ in 0..10_000 {
            if adc.int_raw().read().sar2_done().bit_is_set() {
                done = true;
                break;
            }
        }
        let val = done.then(|| {
            (adc.sar2_data_status().read().apb_saradc2_data().bits() & ADC_DATA_MASK) as u16
        });
        adc.int_clr().write(|w| w.sar2_done().clear_bit_by_one());
        adc.ctrl1()
            .modify(|_, w| unsafe { w.sar2_trigger_mode().bits(TRIGGER_MODE_OFF) });
        val
    }
}

/// Direct ESP32-S31 `LP_TOUCH` v3 capacitive touch controller for Interaction `TOUCH & KEY` pads.
///
/// Mirrors Espressif `esp_hal_touch_sens/esp32s31/include/hal/touch_sensor_ll.h` +
/// `touch_version_types.h`: enables continuous FSM scanning only on active Interaction channel(s)
/// (`H1`: `CH4/CH5` = `GPIO10/11`; `H2`: `CH6/CH7` = `GPIO12/13`), with hardware IIR benchmark
/// tracking and active hysteresis.
struct LpTouchPads {
    active_mask: u16,
    recal_at_ms: Option<u64>,
    active_since_ms: [Option<u64>; 4],
}

impl LpTouchPads {
    const fn new() -> Self {
        Self {
            active_mask: 0,
            recal_at_ms: None,
            active_since_ms: [None; 4],
        }
    }

    fn reset_benchmark(&mut self, chan_mask: u16) {
        let mask = chan_mask & self.active_mask;
        if mask == 0 {
            return;
        }
        // SAFETY: `LP_TOUCH_AON` and `LP_TOUCH` are exclusively driven by `LpTouchPads`.
        let aon = unsafe { esp32s31::LP_TOUCH_AON::steal() };
        let touch = unsafe { esp32s31::LP_TOUCH::steal() };
        aon.clr().write(|w| unsafe {
            w.touch_channel_clr()
                .bits(mask)
                .touch_status_clr()
                .set_bit()
        });
        touch.int_clr().write(|w| unsafe { w.bits(0x7F) });
        for (idx, slot) in self.active_since_ms.iter_mut().enumerate() {
            if (mask & (1u16 << (idx + 4))) != 0 {
                *slot = None;
            }
        }
    }

    fn tick(&mut self, now: u64) {
        if self.active_mask == 0 {
            return;
        }
        if let Some(deadline) = self.recal_at_ms
            && now >= deadline
        {
            self.recal_at_ms = None;
            self.reset_benchmark(self.active_mask);
            return;
        }
        // Self-healing guard: if power-rail coupling locks a channel active continuously for >6 s,
        // re-sync its hardware IIR benchmark so the pad cannot stay permanently stuck.
        let active = self.active_channels();
        let mut stale_mask = 0u16;
        for (idx, slot) in self.active_since_ms.iter_mut().enumerate() {
            let bit = 1u16 << (idx + 4);
            if (active & bit) != 0 {
                match *slot {
                    Some(since) if now.saturating_sub(since) >= 6_000 => {
                        stale_mask |= bit;
                    }
                    None => *slot = Some(now),
                    _ => {}
                }
            } else {
                *slot = None;
            }
        }
        if stale_mask != 0 {
            self.reset_benchmark(stale_mask);
        }
    }

    fn configure_mask(&mut self, chan_mask: u16) {
        if self.active_mask == chan_mask {
            return;
        }
        self.active_mask = chan_mask;
        self.recal_at_ms = None;
        self.active_since_ms = [None; 4];

        // SAFETY: `LP_PERICLKRST`, `PMU`, `LP_TOUCH`, and `LP_TOUCH_AON` are exclusively driven
        // by `SubboardManager` on Core 0 (`esp-hal` does not instantiate a touch driver on S31).
        let lp_clkrst = unsafe { esp32s31::LP_PERICLKRST::steal() };
        let pmu = unsafe { esp32s31::PMU::steal() };
        let aon = unsafe { esp32s31::LP_TOUCH_AON::steal() };
        let touch = unsafe { esp32s31::LP_TOUCH::steal() };
        let delay = Delay::new();

        // Stop repeated FSM timer before reconfiguring scan mask.
        pmu.touch_pwr_ctrl()
            .modify(|_, w| w.touch_sleep_timer_en().clear_bit());
        pmu.touch_pwr_ctrl()
            .modify(|_, w| w.touch_force_done().set_bit());
        delay.delay_micros(10);
        pmu.touch_pwr_ctrl()
            .modify(|_, w| w.touch_force_done().clear_bit());

        if chan_mask == 0 {
            aon.scan_ctrl1()
                .modify(|_, w| unsafe { w.touch_scan_pad_map().bits(0) });
            aon.filter2()
                .modify(|_, w| unsafe { w.touch_outen().bits(0) });
            aon.work().modify(|_, w| w.touch_out_gate().clear_bit());
            lp_clkrst
                .touch_ctrl()
                .modify(|_, w| w.lp_touch_clk_en().clear_bit());
            return;
        }

        // Match Espressif `mosaico_module_interact.c`: wait 20 ms after floating the bare copper
        // pads so any residual digital bias discharges before initial benchmark calibration.
        delay.delay_millis(20);

        // 1. Enable & reset LP_TOUCH clock gate.
        lp_clkrst
            .touch_ctrl()
            .modify(|_, w| w.lp_touch_clk_en().set_bit());
        lp_clkrst
            .touch_ctrl()
            .modify(|_, w| w.lp_touch_rst_en().set_bit());
        lp_clkrst
            .touch_ctrl()
            .modify(|_, w| w.lp_touch_rst_en().clear_bit());

        // 2. Match ESP-IDF `TOUCH_SENSOR_DEFAULT_BASIC_CONFIG(1, ...)` +
        //    `TOUCH_SENSOR_V3_DEFAULT_SAMPLE_CONFIG(8, 3, 0)` (single frequency point).
        aon.slp0()
            .modify(|_, w| unsafe { w.touch_slp_pad().bits(15) });
        aon.scan_ctrl1().modify(|_, w| unsafe {
            w.touch_xpd_wait()
                .bits(256 * 16)
                .touch_scan_pad_map()
                .bits(chan_mask)
        });
        aon.scan_ctrl2().modify(|_, w| unsafe {
            w.touch_timeout_en()
                .clear_bit()
                .freq_scan_en()
                .set_bit()
                .freq_scan_cnt_limit()
                .bits(1)
                .freq_scan_cnt_rise()
                .bits(1)
        });
        aon.work().modify(|_, w| unsafe {
            w.touch_out_sel()
                .set_bit() // TOUCH_PAD_OUT_AS_CLOCK
                .touch_out_gate()
                .set_bit()
                .div_num0()
                .bits(7) // div_num = 8 (div_num0 = div_num - 1)
        });
        aon.work_meas_num()
            .modify(|_, w| unsafe { w.touch_meas_num0().bits(500) });
        aon.freq0_scan_para().modify(|_, w| unsafe {
            w.touch_freq0_dcap_lpf()
                .bits(1)
                .touch_freq0_dres_lpf()
                .bits(1)
                .touch_freq0_drv_ls()
                .bits(0)
                .touch_freq0_drv_hs()
                .bits(3)
                .touch_freq0_dbias()
                .bits(5)
        });

        // 3. Hardware IIR filter + benchmark tracker: `TOUCH_BM_IIR_FILTER_16` (`mode = 3`)
        //    keeps benchmark steady across brief 20 ms full-screen QSPI bursts while tracking
        //    slow thermal/humidity drift cleanly.
        aon.filter1().modify(|_, w| unsafe {
            w.touch_filter_en()
                .set_bit()
                .touch_filter_mode()
                .bits(3) // TOUCH_BM_IIR_FILTER_16
                .touch_jitter_step()
                .bits(4)
                .touch_noise_thres()
                .bits(2) // denoise_lvl = 1 -> 3 - 1 = 2
                .touch_nn_thres()
                .bits(2)
                .touch_nn_limit()
                .bits(5)
                .touch_smooth_lvl()
                .bits(1) // TOUCH_SMOOTH_IIR_FILTER_2
                .touch_hysteresis()
                .bits(2)
                .touch_debounce_limit()
                .bits(2)
        });
        aon.filter2().modify(|_, w| unsafe {
            w.touch_outen()
                .bits(chan_mask)
                .touch_bypass_noise_thres()
                .clear_bit()
                .touch_bypass_nn_thres()
                .clear_bit()
        });

        // 4. Program active threshold (`TOUCH_BUTTON_THRESHOLD = 500`) on channels 4..=7.
        aon.pad4_th0()
            .write(|w| unsafe { w.touch_pad4_th0().bits(TOUCH_ACTIVE_THRESHOLD) });
        aon.pad5_th0()
            .write(|w| unsafe { w.touch_pad5_th0().bits(TOUCH_ACTIVE_THRESHOLD) });
        aon.pad6_th0()
            .write(|w| unsafe { w.touch_pad6_th0().bits(TOUCH_ACTIVE_THRESHOLD) });
        aon.pad7_th0()
            .write(|w| unsafe { w.touch_pad7_th0().bits(TOUCH_ACTIVE_THRESHOLD) });

        // 5. Clear benchmark & status, then start continuous hardware timer scanning (~15 ms).
        aon.clr().write(|w| unsafe {
            w.touch_channel_clr()
                .bits(chan_mask)
                .touch_status_clr()
                .set_bit()
        });
        touch.int_clr().write(|w| unsafe { w.bits(0x7F) });
        // ~15 ms interval on 136 kHz LP RC_SLOW_CLK (~65 Hz scan rate; prevents 20 ms QSPI
        // bursts from pulling the benchmark down while keeping ~30 ms finger response).
        pmu.touch_pwr_ctrl()
            .modify(|_, w| unsafe { w.touch_sleep_cycles().bits(2048) });
        aon.mux0().modify(|_, w| {
            w.touch_fsm_en()
                .set_bit()
                .touch_done_force()
                .clear_bit()
                .touch_start_force()
                .clear_bit()
        });
        pmu.touch_pwr_ctrl()
            .modify(|_, w| w.touch_force_done().set_bit());
        delay.delay_micros(10);
        pmu.touch_pwr_ctrl()
            .modify(|_, w| w.touch_force_done().clear_bit());
        pmu.touch_pwr_ctrl()
            .modify(|_, w| w.touch_sleep_timer_en().set_bit());
        // Schedule a post-warmup benchmark sync once the first ~200 scan cycles settle.
        self.recal_at_ms = Some(now_ms().saturating_add(250));
    }

    #[inline]
    fn active_channels(&self) -> u16 {
        if self.active_mask == 0 {
            return 0;
        }
        // SAFETY: Read-only hardware status register.
        let touch = unsafe { esp32s31::LP_TOUCH::steal() };
        touch.chn_status().read().pad_active().bits() & self.active_mask
    }

    /// Read `(smooth, benchmark)` for a touch channel `4..=7` for live telemetry diagnostics.
    fn read_channel_pair(&self, ch: u8) -> (u16, u16) {
        if (self.active_mask & (1u16 << ch)) == 0 {
            return (0, 0);
        }
        // SAFETY: Select read mux in `LP_TOUCH_AON` and read channel data register in `LP_TOUCH`.
        let aon = unsafe { esp32s31::LP_TOUCH_AON::steal() };
        let touch = unsafe { esp32s31::LP_TOUCH::steal() };
        let read_sel = |sel: u8| -> u16 {
            aon.mux0()
                .modify(|_, w| unsafe { w.touch_freq_sel().bits(0).touch_data_sel().bits(sel) });
            match ch {
                4 => touch.status_4().read().pad4_data().bits(),
                5 => touch.status_5().read().pad5_data().bits(),
                6 => touch.status_6().read().pad6_data().bits(),
                7 => touch.status_7().read().pad7_data().bits(),
                _ => 0,
            }
        };
        (read_sel(3), read_sel(2))
    }
}

/// Hardware pin bundle routed to the Left (`H2`) and Right (`H1`) 2x10P expansion headers.
pub struct SubboardPins {
    /// Left slot AT24C02 A0 (`GPIO14`, driven LOW -> `0x50`; reused as `DVP_D4` while Camera streams).
    pub left_addr: AnyPin<'static>,
    /// Right slot AT24C02 A0 (`GPIO39`, driven HIGH -> `0x51`).
    pub right_addr: AnyPin<'static>,
    /// Hardware RMT peripheral + TX channel shared between WS2812 RGB LEDs and 38 kHz IR NEC TX.
    pub rmt: RMT<'static>,
    pub rmt_tx_ch: RMT_CH0<'static>,
    /// Left slot (`H2`) WS2812 data (`GPIO15`, shared with `DVP_D1`).
    pub left_ws2812: AnyPin<'static>,
    /// Right slot (`H1`) WS2812 data (`GPIO38`).
    pub right_ws2812: AnyPin<'static>,
    /// Left slot (`H2`) Interaction `KEY_L` (`GPIO13`/`DVP_D7`), `KEY_R` (`GPIO12`/`DVP_D5`), `PIR` (`GPIO4`/`DVP_D3`).
    pub left_key_l: AnyPin<'static>,
    pub left_key_r: AnyPin<'static>,
    pub left_pir: AnyPin<'static>,
    /// Right slot (`H1`) Interaction `KEY_L` (`GPIO11`), `KEY_R` (`GPIO10`), `PIR` (`GPIO5`).
    pub right_key_l: AnyPin<'static>,
    pub right_key_r: AnyPin<'static>,
    pub right_pir: AnyPin<'static>,
    /// Right slot (`H1`) Interaction IR NEC TX (`GPIO47`, AO3400A MOSFET gate).
    pub right_ir: AnyPin<'static>,
    /// Left slot (`H2`) GL5506 photoresistor (`ADC2_CH3` = `GPIO53`; reused as `CAM_RESET` on Camera).
    pub adc2: ADC2<'static>,
    pub left_ldr: GPIO53<'static>,
    /// Right slot (`H1`) GL5506 photoresistor (`ADC1_CH4` = `GPIO46`).
    pub adc1: ADC1<'static>,
    pub right_ldr: GPIO46<'static>,
    /// `H2` Camera supplemental Flash LED (`GPIO34`, active-low open-drain).
    pub cam_flash: AnyPin<'static>,
    /// `H2` Camera `PWDN` (`GPIO48`, active-high; reused as `H2` Interaction IR NEC TX).
    pub left_ir_or_pwdn: AnyPin<'static>,
    /// Dedicated `H2` Camera DVP pins (`D0=16, D2=33, D6=18, PCLK=17, VSYNC=55, DE=19`) + `LCD_CAM` + `DMA_AXI_CH1`.
    pub cam_d0: AnyPin<'static>,
    pub cam_d2: AnyPin<'static>,
    pub cam_d6: AnyPin<'static>,
    pub cam_pclk: AnyPin<'static>,
    pub cam_vsync: AnyPin<'static>,
    pub cam_de: AnyPin<'static>,
    pub lcd_cam: LCD_CAM<'static>,
    pub dma_cam: DMA_AXI_CH1<'static>,
    pub cam_dma_buf: &'static mut [u8],
}

/// Flex-pin GPIO group for one Interaction slot, kept completely floating (`Pull::None`, no
/// digital pull-up/down) so `LP_TOUCH` analog pads and Camera DVP lines are never biased.
struct SlotGpioInputs {
    key_l: Flex<'static>,
    key_r: Flex<'static>,
    pir: Flex<'static>,
}

impl SlotGpioInputs {
    fn new(key_l: AnyPin<'static>, key_r: AnyPin<'static>, pir: AnyPin<'static>) -> Self {
        let mut this = Self {
            key_l: Flex::new(key_l),
            key_r: Flex::new(key_r),
            pir: Flex::new(pir),
        };
        this.set_mode_floating();
        this
    }

    /// Leave all three pins completely floating (neither pulled nor driven).
    fn set_mode_floating(&mut self) {
        let float_cfg = InputConfig::default().with_pull(Pull::None);
        for p in [&mut self.key_l, &mut self.key_r, &mut self.pir] {
            p.set_output_enable(false);
            p.apply_input_config(&float_cfg);
            p.set_input_enable(false);
        }
    }

    /// Configure `KEY_L`/`KEY_R` as pure floating analog pads for `LP_TOUCH` (no pull-up!) and
    /// `PIR` as pulled-down digital input for the active-high AS312 PIR sensor.
    fn set_mode_interaction(&mut self) {
        let analog_cfg = InputConfig::default().with_pull(Pull::None);
        for p in [&mut self.key_l, &mut self.key_r] {
            p.set_output_enable(false);
            p.apply_input_config(&analog_cfg);
            p.set_input_enable(false);
        }
        let pir_cfg = InputConfig::default().with_pull(Pull::Down);
        self.pir.set_output_enable(false);
        self.pir.apply_input_config(&pir_cfg);
        self.pir.set_input_enable(true);
    }

    /// Configure `H2` shared pins (`GPIO13=D7`, `GPIO12=D5`, `GPIO4=D3`) as floating digital inputs for DVP.
    fn set_mode_camera_dvp(&mut self) {
        let dvp_cfg = InputConfig::default().with_pull(Pull::None);
        for p in [&mut self.key_l, &mut self.key_r, &mut self.pir] {
            p.set_output_enable(false);
            p.apply_input_config(&dvp_cfg);
            p.set_input_enable(true);
        }
    }

    #[inline]
    fn pir_motion(&self) -> bool {
        self.pir.is_high()
    }
}

pub struct SubboardManager {
    bus: SlotBus,
    /// Left slot AT24C02 A0 (`GPIO14`, driven LOW -> `0x50`; released as input during Camera DVP).
    left_addr_sel: Flex<'static>,
    /// Right slot AT24C02 A0 (`GPIO39`, driven HIGH -> `0x51`).
    _right_addr_sel: Output<'static>,
    rmt: Rmt<'static, Blocking>,
    rmt_tx_ch: RMT_CH0<'static>,
    left_ws2812: AnyPin<'static>,
    right_ws2812: AnyPin<'static>,
    /// Right slot (`H1`) Interaction IR TX (`GPIO47`, AO3400A MOSFET gate; kept LOW when idle).
    right_ir: AnyPin<'static>,
    /// Left slot (`H2`) shared `GPIO48` (`CAM_PWDN` on Camera, IR TX on Interaction).
    left_ir_or_pwdn: AnyPin<'static>,
    left_gpio: SlotGpioInputs,
    right_gpio: SlotGpioInputs,
    touch_pads: LpTouchPads,
    adc1: Option<Adc<'static, ADC1<'static>, Blocking>>,
    _right_ldr: AdcPin<GPIO46<'static>, ADC1<'static>>,
    adc2: Option<Adc<'static, ADC2<'static>, Blocking>>,
    left_ldr: AdcPin<GPIO53<'static>, ADC2<'static>>,
    /// Camera supplemental Flash LED (`GPIO34`, open-drain active-low: HIGH = OFF, LOW = ON).
    cam_flash: Output<'static>,
    /// Live 8-bit DVP camera driver (`H2` left slot only).
    camera: DvpCamera,
    /// Tracks whether `probe_slots` early-stopped the camera on a transient `0x50` miss
    /// so recovery re-invokes `apply_slot_pin_modes()` even when debouncer state did not flip.
    camera_early_stopped: bool,
    suspended: bool,
    left: SlotDebouncer<SlotModuleKind>,
    right: SlotDebouncer<SlotModuleKind>,
    last_probe_ms: u64,
    probe_right_next: bool,
    last_poll_ms: u64,
    last_ldr_ms: u64,
    last_env_ms: u64,
    env_pending: EnvPending,
    prev_keys_mask: u8,
    slot_ctl: SlotControl,
    led_dirty: bool,
    last_ldr_raw: u16,
    ldr_filtered_q8: i32,
    ldr_filter_valid: bool,
}

const INTERACT_KEYS: [(u8, PhysicalKey); 2] =
    [(0, PhysicalKey::ArrowLeft), (1, PhysicalKey::ArrowRight)];

impl SubboardManager {
    pub fn new(bus: SlotBus, pins: SubboardPins) -> Self {
        let mut left_addr_sel = Flex::new(pins.left_addr);
        left_addr_sel.apply_output_config(&OutputConfig::default());
        left_addr_sel.set_low();
        left_addr_sel.set_output_enable(true);

        let right_addr_sel = Output::new(pins.right_addr, Level::High, OutputConfig::default());
        let cam_flash = Output::new(
            pins.cam_flash,
            Level::High,
            OutputConfig::default().with_drive_mode(DriveMode::OpenDrain),
        );

        let rmt = Rmt::new(pins.rmt, RmtConfig::default()).expect("RMT init");

        // Keep right IR MOSFET gate LOW (OFF) at boot so the IR LED never floats ON.
        let mut right_ir = pins.right_ir;
        {
            let mut f = Flex::new(right_ir.reborrow());
            f.apply_output_config(&OutputConfig::default());
            f.set_low();
            f.set_output_enable(true);
        }
        // Keep left GPIO48 floating until EEPROM identifies Camera vs Interaction.
        let mut left_ir_or_pwdn = pins.left_ir_or_pwdn;
        {
            let mut f = Flex::new(left_ir_or_pwdn.reborrow());
            f.set_output_enable(false);
            f.set_input_enable(false);
        }

        let left_gpio = SlotGpioInputs::new(pins.left_key_l, pins.left_key_r, pins.left_pir);
        let right_gpio = SlotGpioInputs::new(pins.right_key_l, pins.right_key_r, pins.right_pir);

        // SAFETY: `left_ws2812` (`GPIO15`) is exclusively owned by `SubboardManager` on Core 0.
        // `DVP_D1` is strictly a read-only input mux active only when `H2 == Camera`, while RMT
        // WS2812 only drives `GPIO15` when `H2 == Interaction | LedMatrix`.
        let cam_d1_in = Flex::new(unsafe { pins.left_ws2812.clone_unchecked() }).peripheral_input();

        // Route all 11 DVP input signals into `LCD_CAM` (pure GPIO input-matrix mux;
        // `apply_slot_pin_modes()` immediately configures shared pins for the mounted module).
        let cam_signals = CameraInputSignals {
            pclk: Flex::new(pins.cam_pclk).peripheral_input(),
            vsync: Flex::new(pins.cam_vsync).peripheral_input(),
            h_enable: Flex::new(pins.cam_de).peripheral_input(),
            d0: Flex::new(pins.cam_d0).peripheral_input(),
            d1: cam_d1_in,
            d2: Flex::new(pins.cam_d2).peripheral_input(),
            d3: left_gpio.pir.peripheral_input(),
            d4: left_addr_sel.peripheral_input(),
            d5: left_gpio.key_r.peripheral_input(),
            d6: Flex::new(pins.cam_d6).peripheral_input(),
            d7: left_gpio.key_l.peripheral_input(),
        };
        let camera = DvpCamera::new(pins.lcd_cam, pins.dma_cam, cam_signals, pins.cam_dma_buf);

        let mut adc1_cfg = AdcConfig::new();
        let right_ldr = adc1_cfg.enable_pin(pins.right_ldr, Attenuation::_11dB);
        let adc1 = Adc::new(pins.adc1, adc1_cfg).ok();

        let mut adc2_cfg = AdcConfig::new();
        let left_ldr = adc2_cfg.enable_pin(pins.left_ldr, Attenuation::_11dB);
        let adc2 = Adc::new(pins.adc2, adc2_cfg).ok();
        // Work around upstream esp-hal leaving `rtc_pre_charge = 1` on ESP32-S31 SAR refgen.
        fix_s31_adc_refgen();

        // Let AT24C02 A0 pins settle before the initial boot probe.
        Delay::new().delay_millis(2);
        let mut this = Self {
            bus,
            left_addr_sel,
            _right_addr_sel: right_addr_sel,
            rmt,
            rmt_tx_ch: pins.rmt_tx_ch,
            left_ws2812: pins.left_ws2812,
            right_ws2812: pins.right_ws2812,
            right_ir,
            left_ir_or_pwdn,
            left_gpio,
            right_gpio,
            touch_pads: LpTouchPads::new(),
            adc1,
            _right_ldr: right_ldr,
            adc2,
            left_ldr,
            cam_flash,
            camera,
            camera_early_stopped: false,
            suspended: false,
            left: SlotDebouncer::new(SlotModuleKind::Empty),
            right: SlotDebouncer::new(SlotModuleKind::Empty),
            last_probe_ms: 0,
            probe_right_next: false,
            last_poll_ms: 0,
            last_ldr_ms: 0,
            last_env_ms: 0,
            env_pending: EnvPending::None,
            prev_keys_mask: 0,
            slot_ctl: SlotControl {
                camera_mirror: true,
                ..SlotControl::default()
            },
            led_dirty: true,
            last_ldr_raw: 0,
            ldr_filtered_q8: 0,
            ldr_filter_valid: false,
        };
        let _ = this.probe_slot_left();
        let _ = this.probe_slot_right();
        this.apply_slot_pin_modes();
        this.flush_ws2812_if_needed();
        this
    }

    pub fn summary(&self) -> (SlotModuleKind, u16, SlotModuleKind, u16) {
        let (lk, lid) = self.left.current();
        let (rk, rid) = self.right.current();
        (lk, lid, rk, rid)
    }

    pub fn last_ldr_raw(&self) -> u16 {
        self.last_ldr_raw
    }

    /// Return `(active_mask, key_l_smooth, key_l_bench, key_r_smooth, key_r_bench)` for diagnostics.
    pub fn touch_diag(&self) -> (u16, u16, u16, u16, u16) {
        let (lk, _) = self.left.current();
        let (rk, _) = self.right.current();
        let mask = self.touch_pads.active_channels();
        if rk == SlotModuleKind::Interaction {
            let (sl, bl) = self.touch_pads.read_channel_pair(TOUCH_CH_H1_KEY_L);
            let (sr, br) = self.touch_pads.read_channel_pair(TOUCH_CH_H1_KEY_R);
            (mask, sl, bl, sr, br)
        } else if lk == SlotModuleKind::Interaction {
            let (sl, bl) = self.touch_pads.read_channel_pair(TOUCH_CH_H2_KEY_L);
            let (sr, br) = self.touch_pads.read_channel_pair(TOUCH_CH_H2_KEY_R);
            (mask, sl, bl, sr, br)
        } else {
            (0, 0, 0, 0, 0)
        }
    }

    pub fn camera_diag(&self) -> CameraStats {
        self.camera.stats()
    }

    /// Bounded one-shot boot diagnostic scanning the dedicated subboard `I2C1` bus
    /// (`0x08..=0x77`) with fail-fast abort on the first bus fault or 60 ms time budget.
    pub fn boot_diagnostic(&mut self) -> String {
        let mut out = String::new();
        if self.bus.is_dedicated() {
            out.push_str("i2c1@100k=[");
            let mut first = true;
            let scan_start = now_ms();
            for addr in 0x08u8..=0x77u8 {
                if now_ms().saturating_sub(scan_start) >= 60 {
                    if !first {
                        out.push(',');
                    }
                    let _ = write!(out, "budget@0x{addr:02x}");
                    break;
                }
                match self.bus.probe_addr(addr) {
                    I2cProbeResult::Ack => {
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        let _ = write!(out, "0x{addr:02x}");
                    }
                    I2cProbeResult::Nack => {}
                    I2cProbeResult::BusFault => {
                        if !first {
                            out.push(',');
                        }
                        let _ = write!(out, "fault@0x{addr:02x}");
                        break;
                    }
                }
            }
            out.push_str("] ");
        } else {
            out.push_str("i2c0_shared ");
        }
        self.append_eeprom_diag(&mut out);
        out
    }

    /// Fast reconnect diagnostic probing only the two AT24C02 slot addresses (`0x50`/`0x51`).
    pub fn slot_diagnostic(&mut self) -> String {
        let mut out = String::new();
        self.append_eeprom_diag(&mut out);
        out
    }

    fn append_eeprom_diag(&mut self, out: &mut String) {
        for (label, addr) in [("L@0x50", EEPROM_LEFT_ADDR), ("R@0x51", EEPROM_RIGHT_ADDR)] {
            let mut raw = [0u8; 0x36];
            if self.read_eeprom_image(addr, &mut raw) {
                let valid = parse_mosaico_eeprom_v1(&raw);
                let name = extract_eeprom_board_name(&raw);
                let _ = write!(
                    out,
                    "{label}=ok(hdr={:02x}{:02x}{:02x} type=0x{:02x} id=0x{:04x} crc={} name='{}') ",
                    raw[0],
                    raw[1],
                    raw[2],
                    raw[0x03],
                    u16::from_le_bytes([raw[0x04], raw[0x05]]),
                    valid.is_some() as u8,
                    name,
                );
            } else {
                let _ = write!(out, "{label}=nack ");
            }
        }
    }

    /// Suspend or resume expansion-slot peripherals cleanly when the host enters/leaves
    /// `PowerLevel::Standby` or `PowerLevel::DeepSleep` (stops DVP camera, extinguishes
    /// `CAM_FLASH`, pauses `LP_TOUCH`, and blanks WS2812 LEDs while sleeping).
    pub fn set_suspended(&mut self, suspended: bool) {
        if self.suspended == suspended {
            return;
        }
        self.suspended = suspended;
        if suspended {
            self.cam_flash.set_high();
            let (lk, _) = self.left.current();
            let (rk, _) = self.right.current();
            // Keep `GPIO48` (`H2` IR MOSFET gate) actively driven LOW when `H2 == Interaction`.
            if lk != SlotModuleKind::Interaction {
                let mut reset = Flex::new(self.left_ldr.pin.reborrow());
                let mut pwdn = Flex::new(self.left_ir_or_pwdn.reborrow());
                self.camera.stop(
                    &mut reset,
                    &mut pwdn,
                    &mut self.left_addr_sel,
                    lk == SlotModuleKind::Camera,
                );
            }
            self.camera_early_stopped = false;
            self.touch_pads.configure_mask(0);
            if let Some(count) = Self::led_count_for(lk) {
                self.transmit_ws2812_on_slot(true, count, [0, 0, 0]);
            }
            if let Some(count) = Self::led_count_for(rk) {
                self.transmit_ws2812_on_slot(false, count, [0, 0, 0]);
            }
        } else {
            self.apply_slot_pin_modes();
            self.led_dirty = true;
            self.flush_ws2812_if_needed();
        }
    }

    fn apply_slot_pin_modes(&mut self) {
        let (lk, _) = self.left.current();
        let (rk, _) = self.right.current();

        // Float `GPIO15` (`left_ws2812` / `DVP_D1`) whenever `H2` is not an LED/Interaction board
        // so `Empty` or idle `Camera` never holds `GPIO15` push-pull LOW across hot-plugs.
        if lk != SlotModuleKind::Interaction && lk != SlotModuleKind::LedMatrix {
            let mut d1 = Flex::new(self.left_ws2812.reborrow());
            d1.set_output_enable(false);
            d1.apply_input_config(&InputConfig::default().with_pull(Pull::None));
            d1.set_input_enable(
                lk == SlotModuleKind::Camera && self.slot_ctl.camera_active && !self.suspended,
            );
        }

        // 1. Configure shared GPIO pin modes for both slots.
        if lk == SlotModuleKind::Interaction {
            self.left_gpio.set_mode_interaction();
        } else if lk == SlotModuleKind::Camera && self.slot_ctl.camera_active && !self.suspended {
            // Pause LP_TOUCH before DVP starts clocking so 12 MHz crosstalk on adjacent
            // `GPIO12/13` (`DVP_D5/D7`) cannot induce ghost touches on `GPIO11` (`TOUCH_CH5`).
            self.touch_pads.configure_mask(0);
            self.left_gpio.set_mode_camera_dvp();
        } else {
            self.left_gpio.set_mode_floating();
        }

        if rk == SlotModuleKind::Interaction {
            self.right_gpio.set_mode_interaction();
        } else {
            self.right_gpio.set_mode_floating();
        }

        // 2. Camera streaming & supplemental Flash LED (`GPIO34`, active-low open-drain).
        if lk == SlotModuleKind::Camera {
            if self.slot_ctl.camera_flash && !self.suspended {
                self.cam_flash.set_low();
            } else {
                self.cam_flash.set_high();
            }
            if self.slot_ctl.camera_active && !self.suspended {
                if !self.camera.is_streaming() {
                    let mut reset = Flex::new(self.left_ldr.pin.reborrow());
                    let mut pwdn = Flex::new(self.left_ir_or_pwdn.reborrow());
                    let _ = self.camera.start(
                        &mut self.bus,
                        &mut reset,
                        &mut pwdn,
                        &mut self.left_addr_sel,
                    );
                    if !self.camera.is_streaming() {
                        // Failed camera probe: revert shared DVP pins to pure floating state.
                        self.left_gpio.set_mode_floating();
                    }
                }
            } else {
                let mut reset = Flex::new(self.left_ldr.pin.reborrow());
                let mut pwdn = Flex::new(self.left_ir_or_pwdn.reborrow());
                self.camera
                    .stop(&mut reset, &mut pwdn, &mut self.left_addr_sel, true);
            }
        } else {
            self.cam_flash.set_high();
            let mut reset = Flex::new(self.left_ldr.pin.reborrow());
            let mut pwdn = Flex::new(self.left_ir_or_pwdn.reborrow());
            self.camera
                .stop(&mut reset, &mut pwdn, &mut self.left_addr_sel, false);
            if lk == SlotModuleKind::Interaction {
                // Keep `H2` IR MOSFET gate (`GPIO48`) LOW when idle; restore `GPIO53` as analog LDR.
                pwdn.apply_output_config(&OutputConfig::default());
                pwdn.set_low();
                pwdn.set_output_enable(true);
                reset.set_output_enable(false);
                reset.apply_input_config(&InputConfig::default().with_pull(Pull::None));
                reset.set_input_enable(false);
            }
        }

        // 3. Enable LP_TOUCH strictly on mounted Interaction slot(s) whenever awake and DVP is idle.
        let mut touch_mask = 0u16;
        if !self.suspended && !self.camera.is_streaming() {
            if lk == SlotModuleKind::Interaction {
                touch_mask |= (1 << TOUCH_CH_H2_KEY_L) | (1 << TOUCH_CH_H2_KEY_R);
            }
            if rk == SlotModuleKind::Interaction {
                touch_mask |= (1 << TOUCH_CH_H1_KEY_L) | (1 << TOUCH_CH_H1_KEY_R);
            }
        }
        self.touch_pads.configure_mask(touch_mask);
    }

    fn led_count_for(kind: SlotModuleKind) -> Option<usize> {
        match kind {
            SlotModuleKind::Interaction => Some(INTERACT_LED_COUNT),
            SlotModuleKind::LedMatrix => Some(MATRIX_LED_COUNT),
            _ => None,
        }
    }

    /// Shift out `led_count` WS2812 RGB pixels over hardware RMT @ 10 MHz (`100 ns`/tick)
    /// with zero heap allocation (`transmit_iter`).
    fn transmit_ws2812_on_slot(&mut self, left_slot: bool, led_count: usize, grb: [u8; 3]) {
        let bit1 = PulseCode::new(Level::High, 8, Level::Low, 4);
        let bit0 = PulseCode::new(Level::High, 4, Level::Low, 8);
        let reset = PulseCode::new(Level::Low, 600, Level::Low, 0);

        let tx_cfg = TxConfig::default()
            .with_tick_rate(Rate::from_mhz(10))
            .with_idle_level(Level::Low);
        let pin = if left_slot {
            self.left_ws2812.reborrow()
        } else {
            self.right_ws2812.reborrow()
        };
        if let Ok(ch) = self.rmt.tx_channel(self.rmt_tx_ch.reborrow(), tx_cfg) {
            let mut ch = ch.with_pin(pin);
            let total_bits = led_count * 24;
            let iter = (0..total_bits)
                .map(|i| {
                    let bit_in_led = i % 24;
                    let byte = grb[bit_in_led / 8];
                    let bit = (byte >> (7 - (bit_in_led & 7))) & 1;
                    if bit != 0 { bit1 } else { bit0 }
                })
                .chain(core::iter::once(reset));
            let _ = ch.transmit_iter(iter);
        }
    }

    /// Transmit one standard 38 kHz NEC IR frame (`address`, `command`) on an attached Interaction
    /// slot via hardware RMT @ 1 MHz with 38 kHz / 33% duty carrier modulation (zero heap alloc).
    fn transmit_ir_nec_on_slot(&mut self, left_slot: bool, address: u8, command: u8) {
        let frame = encode_ir_nec_frame(address, command);
        let carrier = CarrierConfig::default()
            .with_frequency(Rate::from_khz(38))
            .with_duty_percent(33)
            .with_level(Level::High);
        let tx_cfg = TxConfig::default()
            .with_tick_rate(Rate::from_mhz(1))
            .with_idle_level(Level::Low)
            .with_carrier(carrier);
        let pin = if left_slot {
            self.left_ir_or_pwdn.reborrow()
        } else {
            self.right_ir.reborrow()
        };
        if let Ok(ch) = self.rmt.tx_channel(self.rmt_tx_ch.reborrow(), tx_cfg) {
            let mut ch = ch.with_pin(pin);
            let iter = frame
                .iter()
                .map(|&(hi, lo)| PulseCode::new(Level::High, hi, Level::Low, lo));
            let _ = ch.transmit_iter(iter);
        }
    }

    fn flush_ws2812_if_needed(&mut self) {
        if !self.led_dirty {
            return;
        }
        self.led_dirty = false;
        let grb = scale_ws2812_grb(
            self.slot_ctl.led_r,
            self.slot_ctl.led_g,
            self.slot_ctl.led_b,
            self.slot_ctl.led_brightness,
        );
        let (lk, _) = self.left.current();
        let (rk, _) = self.right.current();
        if let Some(count) = Self::led_count_for(lk) {
            self.transmit_ws2812_on_slot(true, count, grb);
        }
        if let Some(count) = Self::led_count_for(rk) {
            self.transmit_ws2812_on_slot(false, count, grb);
        }
    }

    /// Forward `MosaicoSlots` RGB LED, IR NEC TX, camera streaming, and camera flash state.
    pub fn sync_control(&mut self, ctl: SlotControl) {
        let led_changed = ctl.led_r != self.slot_ctl.led_r
            || ctl.led_g != self.slot_ctl.led_g
            || ctl.led_b != self.slot_ctl.led_b
            || ctl.led_brightness != self.slot_ctl.led_brightness;
        let cam_changed = ctl.camera_active != self.slot_ctl.camera_active
            || ctl.camera_flash != self.slot_ctl.camera_flash;
        let mirror_changed = ctl.camera_mirror != self.slot_ctl.camera_mirror;
        let ir_triggered = ctl.ir_tx_seq != 0 && ctl.ir_tx_seq != self.slot_ctl.ir_tx_seq;
        self.slot_ctl = ctl;

        if mirror_changed {
            self.camera.set_mirror(ctl.camera_mirror);
        }

        if led_changed {
            self.led_dirty = true;
            if !self.suspended {
                self.flush_ws2812_if_needed();
            }
        }
        if cam_changed {
            self.camera_early_stopped = false;
            self.apply_slot_pin_modes();
        }
        if ir_triggered && !self.suspended {
            let (lk, _) = self.left.current();
            let (rk, _) = self.right.current();
            if lk == SlotModuleKind::Interaction {
                self.transmit_ir_nec_on_slot(true, ctl.ir_addr, ctl.ir_cmd);
            }
            if rk == SlotModuleKind::Interaction {
                self.transmit_ir_nec_on_slot(false, ctl.ir_addr, ctl.ir_cmd);
            }
        }
    }

    /// Periodic hot-plug EEPROM scan (~2 Hz), Interaction LP_TOUCH / PIR / LDR polling, and
    /// non-blocking DVP camera frame publication.
    /// Returns `(emitted_inputs, slot_changed)`.
    pub fn poll(
        &mut self,
        telemetry: &mut MosaicoTelemetry,
        inputs: &mut [Option<MosaicoSlotInput>; 8],
    ) -> (usize, bool) {
        let now = now_ms();
        let mut emitted = 0usize;
        let mut slot_changed = false;

        // 1. Periodic hot-plug EEPROM presence scan: alternate LEFT and RIGHT every 250 ms
        //    (500 ms / 2 Hz per slot, matching the 2.5 s detach hysteresis and 500 ms camera
        //    hot-unplug guard) while keeping at most one EEPROM I2C read per render frame.
        if now.saturating_sub(self.last_probe_ms) >= 250 {
            self.last_probe_ms = now;
            let (changed, resync_pins) = self.probe_slots();
            slot_changed = changed;
            if changed {
                self.ldr_filter_valid = false;
                self.camera_early_stopped = false;
                self.apply_slot_pin_modes();
                self.led_dirty = true;
                self.flush_ws2812_if_needed();
            } else if resync_pins {
                self.apply_slot_pin_modes();
            }
        }

        let (lk, lid) = self.left.current();
        let (rk, rid) = self.right.current();
        telemetry.left_slot_kind = lk;
        telemetry.left_slot_id = lid;
        telemetry.right_slot_kind = rk;
        telemetry.right_slot_id = rid;

        // 2. Non-blocking DVP camera frame check (zero-copy Handle<Texture> -> MosaicoCameraFeed).
        if lk == SlotModuleKind::Camera
            && self.camera.is_streaming()
            && let Some(frame_handle) = self.camera.poll_frame()
            && emitted < inputs.len()
        {
            inputs[emitted] = Some(MosaicoSlotInput::CameraFrame(frame_handle));
            emitted += 1;
        }

        // 3. Hardware LP_TOUCH + PIR + LDR polling for mounted Multi-function Interaction Module(s).
        let left_interact = lk == SlotModuleKind::Interaction;
        let right_interact = rk == SlotModuleKind::Interaction;
        if !left_interact && !right_interact {
            telemetry.pir_motion = false;
            telemetry.ambient_light = 0;
            telemetry.key_left = false;
            telemetry.key_right = false;
            self.ldr_filter_valid = false;
            // Hot-unplug safety: release any held Interaction pads cleanly.
            if self.prev_keys_mask != 0 {
                let held = self.prev_keys_mask;
                self.prev_keys_mask = 0;
                for (bit, key) in INTERACT_KEYS {
                    if (held & (1 << bit)) != 0 && emitted < inputs.len() {
                        inputs[emitted] = Some(MosaicoSlotInput::Key {
                            key,
                            pressed: false,
                        });
                        emitted += 1;
                    }
                }
            }
        } else {
            if now.saturating_sub(self.last_poll_ms) >= 40 {
                self.last_poll_ms = now;
                self.touch_pads.tick(now);
                let pir_l = left_interact && self.left_gpio.pir_motion();
                let pir_r = right_interact && self.right_gpio.pir_motion();
                telemetry.pir_motion = pir_l || pir_r;

                let active = self.touch_pads.active_channels();
                let kl = (left_interact && (active & (1 << TOUCH_CH_H2_KEY_L)) != 0)
                    || (right_interact && (active & (1 << TOUCH_CH_H1_KEY_L)) != 0);
                let kr = (left_interact && (active & (1 << TOUCH_CH_H2_KEY_R)) != 0)
                    || (right_interact && (active & (1 << TOUCH_CH_H1_KEY_R)) != 0);
                telemetry.key_left = kl;
                telemetry.key_right = kr;

                let next_mask = (u8::from(kl)) | (u8::from(kr) << 1);
                let changed = next_mask ^ self.prev_keys_mask;
                if changed != 0 {
                    self.prev_keys_mask = next_mask;
                    for (bit, key) in INTERACT_KEYS {
                        if (changed & (1 << bit)) != 0 && emitted < inputs.len() {
                            let pressed = (next_mask & (1 << bit)) != 0;
                            inputs[emitted] = Some(MosaicoSlotInput::Key { key, pressed });
                            emitted += 1;
                        }
                    }
                }
            }

            // Sample GL5506 photoresistor (LDR) at 5 Hz (4-sample average + 4-tap IIR filter)
            // via direct ESP32-S31 oneshot reads (preserves `rtc_pre_charge = 0`, 0 µs refgen stall).
            if now.saturating_sub(self.last_ldr_ms) >= 200 {
                self.last_ldr_ms = now;
                let mut sum: u32 = 0;
                let mut count: u32 = 0;
                let mut n_side = false;
                if right_interact {
                    // `GPIO46` = `ADC1_CH4` (even channel -> N-side differential input).
                    n_side = true;
                    if self.adc1.is_some() {
                        for _ in 0..4 {
                            if let Some(raw) = s31_adc_oneshot(false, 4) {
                                sum += u32::from(raw);
                                count += 1;
                            }
                        }
                    }
                } else if left_interact {
                    // `GPIO53` = `ADC2_CH3` (odd channel -> P-side differential input).
                    if self.adc2.is_some() {
                        for _ in 0..4 {
                            if let Some(raw) = s31_adc_oneshot(true, 3) {
                                sum += u32::from(raw);
                                count += 1;
                            }
                        }
                    }
                }
                if let Some(avg_u32) = sum.checked_div(count) {
                    let avg = avg_u32 as u16;
                    self.last_ldr_raw = avg;
                    let target_q8 = i32::from(normalize_s31_ldr_adc(avg, n_side)) << 8;
                    if !self.ldr_filter_valid {
                        self.ldr_filtered_q8 = target_q8;
                        self.ldr_filter_valid = true;
                    } else {
                        self.ldr_filtered_q8 = (self.ldr_filtered_q8 * 3 + target_q8 + 2) / 4;
                    }
                    telemetry.ambient_light =
                        ((self.ldr_filtered_q8 + 128) >> 8).clamp(0, 1000) as u16;
                }
            }
        }

        // Joystick telemetry remains zeroed when no analog joystick module is attached.
        telemetry.joy_x = 0;
        telemetry.joy_y = 0;
        telemetry.joy_pressed = false;

        // 4. Non-blocking 2-phase AHT30 (0x38) / SHT4x (0x44) environment polling @ 1 Hz.
        if !self.has_any(&[SlotModuleKind::Environment]) {
            self.env_pending = EnvPending::None;
            telemetry.env_temp_c10 = 0;
            telemetry.env_humidity_p10 = 0;
        } else {
            match self.env_pending {
                EnvPending::Aht30(sent_at) => {
                    if now.saturating_sub(sent_at) >= 85 {
                        self.env_pending = EnvPending::None;
                        self.last_env_ms = now;
                        if let Some((temp_c10, hum_p10)) = self.read_aht30_result() {
                            telemetry.env_temp_c10 = temp_c10;
                            telemetry.env_humidity_p10 = hum_p10;
                        }
                    }
                }
                EnvPending::Sht4x(sent_at) => {
                    if now.saturating_sub(sent_at) >= 10 {
                        self.env_pending = EnvPending::None;
                        self.last_env_ms = now;
                        if let Some((temp_c10, hum_p10)) = self.read_sht4x_result() {
                            telemetry.env_temp_c10 = temp_c10;
                            telemetry.env_humidity_p10 = hum_p10;
                        }
                    }
                }
                EnvPending::None => {
                    if now.saturating_sub(self.last_env_ms) >= 1000 {
                        if self.bus.write(ENV_AHT30_ADDR, &[0xAC, 0x33, 0x00]) {
                            self.env_pending = EnvPending::Aht30(now);
                        } else if self.bus.write(ENV_SHT4X_ADDR, &[0xF6]) {
                            self.env_pending = EnvPending::Sht4x(now);
                        } else {
                            self.last_env_ms = now;
                        }
                    }
                }
            }
        }

        (emitted, slot_changed)
    }

    fn has_any(&self, kinds: &[SlotModuleKind]) -> bool {
        let (lk, _) = self.left.current();
        let (rk, _) = self.right.current();
        kinds.contains(&lk) || kinds.contains(&rk)
    }

    /// Lightweight presence check for an already-mounted slot: reads only 4 header bytes
    /// (`"ESP"` + `board_type`) with up to 2 retries on transient I2C glitches.
    fn probe_slot_smart(
        &mut self,
        addr: u8,
        current: (SlotModuleKind, u16),
    ) -> (SlotModuleKind, u16) {
        if current.0 != SlotModuleKind::Empty {
            let mut hdr = [0u8; 4];
            for attempt in 0..3 {
                if self.bus.write_read(addr, &[0x00], &mut hdr) {
                    if &hdr[0..3] == b"ESP" && u16::from(hdr[3]) == current.1 {
                        return current;
                    }
                    return self.probe_eeprom(addr);
                }
                if attempt < 2 {
                    Delay::new().delay_micros(500);
                }
            }
            return (SlotModuleKind::Empty, 0);
        }

        if self.bus.probe_addr(addr) != I2cProbeResult::Ack {
            return (SlotModuleKind::Empty, 0);
        }
        self.probe_eeprom(addr)
    }

    fn probe_slot_left(&mut self) -> (bool, bool) {
        let cur_l = self.left.current();
        let (lk, lid) = self.probe_slot_smart(EEPROM_LEFT_ADDR, cur_l);
        let mut resync_pins = false;
        // Hot-unplug / swap electrical guard: if Camera misses even one EEPROM presence poll,
        // release `GPIO48` (`CAM_PWDN` / `H2` IR MOSFET gate) and `GPIO53` (`CAM_RESET`)
        // immediately so swapping to an Interaction module cannot bias its IR LED ON, and
        // re-enable `H1` `LP_TOUCH` while camera streaming is paused.
        if cur_l.0 == SlotModuleKind::Camera && lk != SlotModuleKind::Camera {
            let mut reset = Flex::new(self.left_ldr.pin.reborrow());
            let mut pwdn = Flex::new(self.left_ir_or_pwdn.reborrow());
            self.camera
                .stop(&mut reset, &mut pwdn, &mut self.left_addr_sel, false);
            self.left_gpio.set_mode_floating();
            self.camera_early_stopped = true;
            // Re-enable `H1` LP_TOUCH immediately since DVP is no longer clocking.
            if !self.suspended && self.right.current().0 == SlotModuleKind::Interaction {
                self.touch_pads
                    .configure_mask((1 << TOUCH_CH_H1_KEY_L) | (1 << TOUCH_CH_H1_KEY_R));
            }
        } else if cur_l.0 == SlotModuleKind::Camera
            && lk == SlotModuleKind::Camera
            && self.camera_early_stopped
        {
            // Transient I2C glitch recovered before detach threshold: re-apply Camera pin modes.
            self.camera_early_stopped = false;
            resync_pins = true;
        }
        let (_, _, l_changed) = self.left.update(lk, lid);
        (l_changed, resync_pins)
    }

    fn probe_slot_right(&mut self) -> bool {
        let cur_r = self.right.current();
        let (rk, rid) = self.probe_slot_smart(EEPROM_RIGHT_ADDR, cur_r);
        let (_, _, r_changed) = self.right.update(rk, rid);
        r_changed
    }

    fn probe_slots(&mut self) -> (bool, bool) {
        // Alternate probing LEFT and RIGHT slots on consecutive 250 ms ticks (~500 ms / 2 Hz
        // per slot) so no single render frame stalls on two back-to-back 100 kHz EEPROM reads.
        let probe_right = self.probe_right_next;
        self.probe_right_next = !probe_right;
        if !probe_right {
            self.probe_slot_left()
        } else {
            (self.probe_slot_right(), false)
        }
    }

    /// Read the 54-byte (`0x36`) V1 AT24C02 descriptor in `<=16`-byte chunks (safe below
    /// ESP32-S31's 32-byte I2C hardware FIFO), retrying a transient chunk error once.
    fn read_eeprom_image(&mut self, addr: u8, raw: &mut [u8; 0x36]) -> bool {
        let mut offset = 0usize;
        while offset < raw.len() {
            let end = (offset + 16).min(raw.len());
            let mut ok = self
                .bus
                .write_read(addr, &[offset as u8], &mut raw[offset..end]);
            if !ok {
                Delay::new().delay_micros(500);
                ok = self
                    .bus
                    .write_read(addr, &[offset as u8], &mut raw[offset..end]);
            }
            if !ok {
                return false;
            }
            offset = end;
        }
        true
    }

    fn probe_eeprom(&mut self, addr: u8) -> (SlotModuleKind, u16) {
        let mut raw = [0u8; 0x36];
        if !self.read_eeprom_image(addr, &mut raw) {
            return (SlotModuleKind::Empty, 0);
        }
        if raw[0] == 0xFF && raw[1] == 0xFF {
            return (SlotModuleKind::Unknown, 0);
        }
        let board_type = if let Some((btype, _board_id)) = parse_mosaico_eeprom_v1(&raw) {
            btype
        } else if &raw[0..3] == b"ESP" {
            return (SlotModuleKind::Unknown, u16::from(raw[0x03]));
        } else {
            return (
                SlotModuleKind::Unknown,
                u16::from_le_bytes([raw[0], raw[1]]),
            );
        };
        let kind = match board_type {
            BOARD_TYPE_INTERACT | BOARD_TYPE_KEY_ARRAY | BOARD_TYPE_TOUCH_EXP => {
                SlotModuleKind::Interaction
            }
            BOARD_TYPE_HANDLE => SlotModuleKind::Joystick,
            BOARD_TYPE_ROTARY_KNOB => SlotModuleKind::Rotary,
            BOARD_TYPE_SENSOR | BOARD_TYPE_IR_ENV | BOARD_TYPE_TOF | BOARD_TYPE_THERMAL => {
                SlotModuleKind::Environment
            }
            BOARD_TYPE_MATRIX_LED | BOARD_TYPE_LIGHTING_CTRL => SlotModuleKind::LedMatrix,
            BOARD_TYPE_CAMERA => SlotModuleKind::Camera,
            _ => SlotModuleKind::Unknown,
        };
        (kind, u16::from(board_type))
    }

    fn read_aht30_result(&mut self) -> Option<(i16, u16)> {
        let mut raw = [0u8; 7];
        if !self.bus.read(ENV_AHT30_ADDR, &mut raw) {
            return None;
        }
        parse_aht30_sample(&raw)
    }

    fn read_sht4x_result(&mut self) -> Option<(i16, u16)> {
        let mut raw = [0u8; 6];
        if !self.bus.read(ENV_SHT4X_ADDR, &mut raw) {
            return None;
        }
        if sht4x_crc8(&raw[0..2]) != raw[2] || sht4x_crc8(&raw[3..5]) != raw[5] {
            return None;
        }
        let t_raw = u32::from(u16::from_be_bytes([raw[0], raw[1]]));
        let rh_raw = u32::from(u16::from_be_bytes([raw[3], raw[4]]));
        let temp_c10 = (-450 + ((t_raw * 1750) / 65535) as i32).clamp(-400, 1250) as i16;
        let hum_p10 = (-60 + ((rh_raw * 1250) / 65535) as i32).clamp(0, 1000) as u16;
        Some((temp_c10, hum_p10))
    }
}

pub fn format_slot_change(summary: (SlotModuleKind, u16, SlotModuleKind, u16)) -> String {
    let (lk, lid, rk, rid) = summary;
    format!("[SUBBOARD] slots={lk:?}#0x{lid:02x}/{rk:?}#0x{rid:02x}")
}
