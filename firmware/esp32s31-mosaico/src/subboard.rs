//! Tier 3 left/right 2x10P magnetic expansion slots for ESP-Mosaico (ESP32-S31).
//!
//! Hardware architecture verified against `esp-mosaico/esp-mosaico-bsp`
//! (`subboard.c` + `mosaico_module_mgr.c`):
//! - v1.2 boards expose a dedicated `I2C1` bus (`SDA = GPIO0`, `SCL = GPIO1`, 100 kHz,
//!   internal pull-ups enabled, 7-cycle glitch filter).
//! - v1.0 boards share the mainboard `I2C0` bus (`SDA = GPIO0`, `SCL = GPIO1`).
//! - Each magnetic expansion module carries an AT24C02 I2C EEPROM addressed via A0:
//!   * Left slot (`H2`): `GPIO14 = LOW`  -> `0x50` (camera is hardwired to `0x50`)
//!   * Right slot (`H1`): `GPIO39 = HIGH` -> `0x51`
//! - Presence debouncing matches `mosaico_module_mgr` (`debounce_count = 3`): valid reads
//!   latch immediately, while 3 consecutive absent polls are required to report detach.
//! - Standard interaction inputs (rotary encoder detents, D-pad / button keys) translate
//!   directly into standard `mirui` `InputEvent::Rotary` / `InputEvent::Key` via
//!   [`MosaicoSlotInput`].

use alloc::format;
use alloc::string::String;
use core::fmt::Write;

use esp_hal::{
    Blocking,
    delay::Delay,
    gpio::{AnyPin, Level, Output, OutputConfig},
    i2c::master::{Config as I2cConfig, Error as I2cError, I2c, SoftwareTimeout},
    peripherals::I2C1,
    time::{Duration, Rate},
};
use mirui::input::event::input::PhysicalKey;
use mirui_live_esp32s31_mosaico::pure::{
    SlotDebouncer, extract_eeprom_board_name, parse_aht30_sample, parse_mosaico_eeprom_v1,
    sht4x_crc8,
};
use mirui_mosaico::{MosaicoSlotInput, MosaicoTelemetry, SlotControl, SlotModuleKind};

use crate::audio::SharedI2c;
use crate::board::now_ms;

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

// Common I2C device addresses on ESP-Mosaico expansion modules.
const ENV_AHT30_ADDR: u8 = 0x38;
const ENV_SHT4X_ADDR: u8 = 0x44;
const INTERACTION_MCU_ADDR: u8 = 0x24;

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
        // Match official `esp-mosaico-bsp` (`EEPROM_I2C_FREQ_HZ = 100000U`): magnetic pogo pins
        // have higher capacitance and contact resistance than onboard traces, so 100 kHz with
        // a 40 ms transaction timeout is dramatically more reliable than 400 kHz.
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

    fn write(&mut self, addr: u8, bytes: &[u8]) -> bool {
        match self {
            Self::Shared(i2c) => i2c.borrow_mut().write(addr, bytes).is_ok(),
            Self::Dedicated(i2c) => i2c.write(addr, bytes).is_ok(),
        }
    }

    fn read(&mut self, addr: u8, dst: &mut [u8]) -> bool {
        match self {
            Self::Shared(i2c) => i2c.borrow_mut().read(addr, dst).is_ok(),
            Self::Dedicated(i2c) => i2c.read(addr, dst).is_ok(),
        }
    }

    fn write_read(&mut self, addr: u8, tx: &[u8], rx: &mut [u8]) -> bool {
        match self {
            Self::Shared(i2c) => i2c.borrow_mut().write_read(addr, tx, rx).is_ok(),
            Self::Dedicated(i2c) => i2c.write_read(addr, tx, rx).is_ok(),
        }
    }
}

pub struct SubboardManager {
    bus: SlotBus,
    /// Left slot AT24C02 A0 (`GPIO14` driven LOW -> `0x50`).
    _left_addr_sel: Output<'static>,
    /// Right slot AT24C02 A0 (`GPIO39` driven HIGH -> `0x51`).
    _right_addr_sel: Output<'static>,
    left: SlotDebouncer<SlotModuleKind>,
    right: SlotDebouncer<SlotModuleKind>,
    last_probe_ms: u64,
    last_poll_ms: u64,
    last_env_ms: u64,
    env_pending: EnvPending,
    prev_keys_mask: u8,
    slot_ctl: SlotControl,
}

const KEY_MAP: [(u8, PhysicalKey); 6] = [
    (0, PhysicalKey::ArrowUp),
    (1, PhysicalKey::ArrowDown),
    (2, PhysicalKey::ArrowLeft),
    (3, PhysicalKey::ArrowRight),
    (4, PhysicalKey::Enter),
    (5, PhysicalKey::Escape),
];

impl SubboardManager {
    pub fn new(
        bus: SlotBus,
        left_addr_pin: AnyPin<'static>,
        right_addr_pin: AnyPin<'static>,
    ) -> Self {
        let left_addr_sel = Output::new(left_addr_pin, Level::Low, OutputConfig::default());
        let right_addr_sel = Output::new(right_addr_pin, Level::High, OutputConfig::default());
        // Let AT24C02 A0 pins settle before the initial boot probe.
        Delay::new().delay_millis(2);
        let mut this = Self {
            bus,
            _left_addr_sel: left_addr_sel,
            _right_addr_sel: right_addr_sel,
            left: SlotDebouncer::new(SlotModuleKind::Empty),
            right: SlotDebouncer::new(SlotModuleKind::Empty),
            last_probe_ms: 0,
            last_poll_ms: 0,
            last_env_ms: 0,
            env_pending: EnvPending::None,
            prev_keys_mask: 0,
            slot_ctl: SlotControl::default(),
        };
        this.probe_slots();
        this
    }

    pub fn summary(&self) -> (SlotModuleKind, u16, SlotModuleKind, u16) {
        let (lk, lid) = self.left.current();
        let (rk, rid) = self.right.current();
        (lk, lid, rk, rid)
    }

    /// Bounded one-shot boot diagnostic scanning the dedicated subboard `I2C1` bus
    /// (`0x08..=0x77`) with fail-fast abort on the first bus fault or 60 ms time budget
    /// (preventing a shorted/half-seated pogo pin from stalling Core 0), plus raw `0x50`/`0x51`
    /// AT24C02 headers.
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

    /// Fast reconnect diagnostic probing only the two AT24C02 slot addresses (`0x50`/`0x51`)
    /// without sweeping all 112 I2C addresses on Core 0.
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

    /// Forward `MosaicoSlots` RGB LED & camera stream state to mounted expansion modules.
    pub fn sync_control(&mut self, ctl: SlotControl) {
        let led_changed = ctl.led_r != self.slot_ctl.led_r
            || ctl.led_g != self.slot_ctl.led_g
            || ctl.led_b != self.slot_ctl.led_b
            || ctl.led_brightness != self.slot_ctl.led_brightness;
        self.slot_ctl = ctl;

        if led_changed && self.has_any(&[SlotModuleKind::Interaction, SlotModuleKind::LedMatrix]) {
            // Best-effort RGB register write on mounted Interaction / LED Matrix expansion module.
            let _ = self.bus.write(
                INTERACTION_MCU_ADDR,
                &[0x10, ctl.led_r, ctl.led_g, ctl.led_b, ctl.led_brightness],
            );
        }
    }

    /// Periodic hot-plug EEPROM scan (~4 Hz) + active slot input/sensor polling (~25 Hz).
    /// Standard rotary/key events are pushed into `inputs` (zero heap allocations).
    /// Returns `(emitted_inputs, slot_changed)`.
    pub fn poll(
        &mut self,
        telemetry: &mut MosaicoTelemetry,
        inputs: &mut [Option<MosaicoSlotInput>; 8],
    ) -> (usize, bool) {
        let now = now_ms();
        let mut emitted = 0usize;
        let mut slot_changed = false;

        // 1. Periodic hot-plug EEPROM scan (~4 Hz).
        if now.saturating_sub(self.last_probe_ms) >= 250 {
            self.last_probe_ms = now;
            slot_changed = self.probe_slots();
        }

        let (lk, lid) = self.left.current();
        let (rk, rid) = self.right.current();
        telemetry.left_slot_kind = lk;
        telemetry.left_slot_id = lid;
        telemetry.right_slot_kind = rk;
        telemetry.right_slot_id = rid;

        // 2. Active rotary / D-pad / joystick module polling (~25 Hz).
        let has_input_slot = self.has_any(&[
            SlotModuleKind::Rotary,
            SlotModuleKind::Joystick,
            SlotModuleKind::Interaction,
        ]);
        if !has_input_slot {
            // Hot-unplug safety: release any held D-pad/button keys cleanly.
            if self.prev_keys_mask != 0 {
                let held = self.prev_keys_mask;
                self.prev_keys_mask = 0;
                for (bit, key) in KEY_MAP {
                    if (held & (1 << bit)) != 0 && emitted < inputs.len() {
                        inputs[emitted] = Some(MosaicoSlotInput::Key {
                            key,
                            pressed: false,
                        });
                        emitted += 1;
                    }
                }
            }
        } else if now.saturating_sub(self.last_poll_ms) >= 40 {
            self.last_poll_ms = now;
            let mut pkt = [0u8; 8];
            if self.bus.write_read(INTERACTION_MCU_ADDR, &[0x01], &mut pkt) {
                let rotary_delta = pkt[0] as i8;
                if rotary_delta != 0 && emitted < inputs.len() {
                    inputs[emitted] = Some(MosaicoSlotInput::Rotary {
                        id: 0,
                        delta: i16::from(rotary_delta),
                    });
                    emitted += 1;
                }
                let keys_mask = pkt[1];
                let changed = keys_mask ^ self.prev_keys_mask;
                self.prev_keys_mask = keys_mask;
                for (bit, key) in KEY_MAP {
                    if (changed & (1 << bit)) != 0 && emitted < inputs.len() {
                        let pressed = (keys_mask & (1 << bit)) != 0;
                        inputs[emitted] = Some(MosaicoSlotInput::Key { key, pressed });
                        emitted += 1;
                    }
                }
                if self.has_any(&[SlotModuleKind::Joystick]) {
                    telemetry.joy_x = i16::from_le_bytes([pkt[2], pkt[3]]).clamp(-1000, 1000);
                    telemetry.joy_y = i16::from_le_bytes([pkt[4], pkt[5]]).clamp(-1000, 1000);
                    telemetry.joy_pressed = (pkt[6] & 0x01) != 0;
                }
            }
        }
        if !self.has_any(&[SlotModuleKind::Joystick]) {
            telemetry.joy_x = 0;
            telemetry.joy_y = 0;
            telemetry.joy_pressed = false;
        }

        // 3. Non-blocking 2-phase AHT30 (0x38) / SHT4x (0x44) environment polling @ 1 Hz.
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

    fn probe_slots(&mut self) -> bool {
        let (lk, lid) = self.probe_eeprom(EEPROM_LEFT_ADDR);
        let (_, _, l_changed) = self.left.update(lk, lid);
        let (rk, rid) = self.probe_eeprom(EEPROM_RIGHT_ADDR);
        let (_, _, r_changed) = self.right.update(rk, rid);
        l_changed || r_changed
    }

    /// Read the 54-byte (`0x36`) V1 AT24C02 descriptor in `<=16`-byte chunks (safe below
    /// ESP32-S31's 32-byte I2C hardware FIFO), retrying a transient chunk error once after
    /// the device has ACKed its address.
    fn read_eeprom_image(&mut self, addr: u8, raw: &mut [u8; 0x36]) -> bool {
        let mut offset = 0usize;
        while offset < raw.len() {
            let end = (offset + 16).min(raw.len());
            let mut ok = self
                .bus
                .write_read(addr, &[offset as u8], &mut raw[offset..end]);
            if !ok && offset > 0 {
                // Device already ACKed chunk 0; retry transient pogo-pin glitch once.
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
        // Official ESP-Mosaico V1 AT24C02 descriptor ("ESP" magic + CRC-16/MODBUS).
        let board_type = if let Some((btype, _board_id)) = parse_mosaico_eeprom_v1(&raw) {
            btype
        } else if &raw[0..3] == b"ESP" {
            // Unverified/custom "ESP" header with mismatched CRC still reports raw board_type as Unknown.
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
        // T(°C) = -45 + 175 * raw / 65535 => tenths of °C
        let temp_c10 = (-450 + ((t_raw * 1750) / 65535) as i32).clamp(-400, 1250) as i16;
        // RH(%) = -6 + 125 * raw / 65535 => tenths of %RH
        let hum_p10 = (-60 + ((rh_raw * 1250) / 65535) as i32).clamp(0, 1000) as u16;
        Some((temp_c10, hum_p10))
    }
}

/// Format a concise slot transition diagnostic string for live device logs.
pub fn format_slot_change(summary: (SlotModuleKind, u16, SlotModuleKind, u16)) -> String {
    let (lk, lid, rk, rid) = summary;
    format!("[SUBBOARD] slots={lk:?}#0x{lid:02x}/{rk:?}#0x{rid:02x}")
}
