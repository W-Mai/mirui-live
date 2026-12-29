//! Tier 3 left/right 2x10P magnetic expansion slots for ESP-Mosaico (ESP32-S31).
//!
//! Hardware architecture verified against `esp-mosaico/esp-mosaico-bsp` (`esp_mosaico.h`):
//! - v1.2 boards expose a dedicated `I2C1` bus (`SDA = GPIO0`, `SCL = GPIO1`, 400 kHz).
//! - v1.0 boards share the mainboard `I2C0` bus (`SDA = GPIO0`, `SCL = GPIO1`, 400 kHz).
//! - Each magnetic expansion module carries an AT24C02 I2C EEPROM:
//!   * Left slot (`H2`): `0x50` (camera modules are keyed exclusively to `0x50`)
//!   * Right slot (`H1`): `0x51`
//! - Standard interaction inputs (rotary encoder detents, D-pad / button keys) translate
//!   directly into standard `mirui` `InputEvent::Rotary` / `InputEvent::Key` via
//!   [`MosaicoSlotInput`].
//! - Module status, analog joystick, environment sensors, and RGB LED control flow through
//!   `MosaicoSlots` (`dev.slots()`).
//! - Camera frames flow over the zero-copy `Handle<Texture<'static>>` data plane
//!   (`MosaicoSlotInput::CameraFrame`) directly to `Image` widgets without copying pixels
//!   through the VM.

use esp_hal::{
    Blocking,
    gpio::AnyPin,
    i2c::master::{Config as I2cConfig, I2c, SoftwareTimeout},
    peripherals::I2C1,
    time::{Duration, Rate},
};
use mirui::input::event::input::PhysicalKey;
use mirui_live_esp32s31_mosaico::pure::sht4x_crc8;
use mirui_mosaico::{MosaicoSlotInput, MosaicoTelemetry, SlotControl, SlotModuleKind};

use crate::audio::SharedI2c;
use crate::board::now_ms;

const EEPROM_LEFT_ADDR: u8 = 0x50;
const EEPROM_RIGHT_ADDR: u8 = 0x51;

// Known ESP-Mosaico subboard EEPROM module type identifiers.
const MOD_ID_INTERACTION: u16 = 0x0016;
const MOD_ID_JOYSTICK: u16 = 0x0011;
const MOD_ID_ROTARY: u16 = 0x0012;
const MOD_ID_ENVIRONMENT: u16 = 0x0013;
const MOD_ID_LED_MATRIX: u16 = 0x0014;
const MOD_ID_CAMERA: u16 = 0x0015;

// Common I2C device addresses on ESP-Mosaico expansion modules.
const ENV_SHT4X_ADDR: u8 = 0x44;
const INTERACTION_MCU_ADDR: u8 = 0x24;

pub enum SlotBus {
    Shared(SharedI2c),
    Dedicated(I2c<'static, Blocking>),
}

impl SlotBus {
    pub fn dedicated_i2c1(i2c1: I2C1<'static>, sda: AnyPin<'static>, scl: AnyPin<'static>) -> Self {
        let bus = I2c::new(
            i2c1,
            I2cConfig::default()
                .with_frequency(Rate::from_khz(400))
                .with_software_timeout(SoftwareTimeout::Transaction(Duration::from_millis(4))),
        )
        .expect("I2C1 subboard init")
        .with_sda(sda)
        .with_scl(scl);
        Self::Dedicated(bus)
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
    left_kind: SlotModuleKind,
    left_id: u16,
    right_kind: SlotModuleKind,
    right_id: u16,
    last_probe_ms: u64,
    last_poll_ms: u64,
    last_env_ms: u64,
    env_measure_sent_ms: Option<u64>,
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
    pub fn new(bus: SlotBus) -> Self {
        let mut this = Self {
            bus,
            left_kind: SlotModuleKind::Empty,
            left_id: 0,
            right_kind: SlotModuleKind::Empty,
            right_id: 0,
            last_probe_ms: 0,
            last_poll_ms: 0,
            last_env_ms: 0,
            env_measure_sent_ms: None,
            prev_keys_mask: 0,
            slot_ctl: SlotControl::default(),
        };
        this.probe_slots();
        this
    }

    pub fn summary(&self) -> (SlotModuleKind, u16, SlotModuleKind, u16) {
        (self.left_kind, self.left_id, self.right_kind, self.right_id)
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
    pub fn poll(
        &mut self,
        telemetry: &mut MosaicoTelemetry,
        inputs: &mut [Option<MosaicoSlotInput>; 8],
    ) -> usize {
        let now = now_ms();
        let mut emitted = 0usize;

        // 1. Periodic hot-plug EEPROM scan (~4 Hz).
        if now.saturating_sub(self.last_probe_ms) >= 250 {
            self.last_probe_ms = now;
            self.probe_slots();
        }

        telemetry.left_slot_kind = self.left_kind;
        telemetry.left_slot_id = self.left_id;
        telemetry.right_slot_kind = self.right_kind;
        telemetry.right_slot_id = self.right_id;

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

        // 3. Non-blocking 2-phase SHT4x environment polling @ 1 Hz (zero Core 0 delay stalls).
        if !self.has_any(&[SlotModuleKind::Environment]) {
            self.env_measure_sent_ms = None;
            telemetry.env_temp_c10 = 0;
            telemetry.env_humidity_p10 = 0;
        } else if let Some(sent_at) = self.env_measure_sent_ms {
            if now.saturating_sub(sent_at) >= 10 {
                self.env_measure_sent_ms = None;
                self.last_env_ms = now;
                if let Some((temp_c10, hum_p10)) = self.read_sht4x_result() {
                    telemetry.env_temp_c10 = temp_c10;
                    telemetry.env_humidity_p10 = hum_p10;
                }
            }
        } else if now.saturating_sub(self.last_env_ms) >= 1000
            && self.bus.write(ENV_SHT4X_ADDR, &[0xF6])
        {
            self.env_measure_sent_ms = Some(now);
        }

        emitted
    }

    fn has_any(&self, kinds: &[SlotModuleKind]) -> bool {
        kinds.contains(&self.left_kind) || kinds.contains(&self.right_kind)
    }

    fn probe_slots(&mut self) {
        let (lk, lid) = self.probe_eeprom(EEPROM_LEFT_ADDR);
        self.left_kind = lk;
        self.left_id = lid;
        let (rk, rid) = self.probe_eeprom(EEPROM_RIGHT_ADDR);
        self.right_kind = rk;
        self.right_id = rid;
    }

    fn probe_eeprom(&mut self, addr: u8) -> (SlotModuleKind, u16) {
        let mut hdr = [0u8; 8];
        if !self.bus.write_read(addr, &[0x00], &mut hdr) {
            return (SlotModuleKind::Empty, 0);
        }
        // Parse ESP-Mosaico AT24C02 descriptor header: supports both compact 1-byte board type
        // (e.g. 0x16 Interaction at byte 0 or byte 2) and 16-bit LE module ID.
        let id = if hdr[0] == 0xFF && hdr[1] == 0xFF {
            return (SlotModuleKind::Unknown, 0);
        } else if hdr[0] == b'M' && hdr[1] == b'O' {
            u16::from_le_bytes([hdr[2], hdr[3]])
        } else if hdr[1] == 0x00 || hdr[1] == 0xFF {
            u16::from(hdr[0])
        } else {
            u16::from_le_bytes([hdr[0], hdr[1]])
        };
        let kind = match id {
            MOD_ID_INTERACTION => SlotModuleKind::Interaction,
            MOD_ID_JOYSTICK => SlotModuleKind::Joystick,
            MOD_ID_ROTARY => SlotModuleKind::Rotary,
            MOD_ID_ENVIRONMENT => SlotModuleKind::Environment,
            MOD_ID_LED_MATRIX => SlotModuleKind::LedMatrix,
            MOD_ID_CAMERA => SlotModuleKind::Camera,
            _ => SlotModuleKind::Unknown,
        };
        (kind, id)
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
