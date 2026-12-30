//! Onboard I2C0 sensors for ESP-Mosaico (ESP32-S31):
//! - **BMI270** (`0x69`): 6-axis IMU with official Bosch config upload, complementary
//!   roll/pitch filter, and shake / knock impulse detectors
//! - **BQ27220** (`0x55`): battery fuel gauge (SOC %, voltage mV, current mA, temp 0.1°C)
//! - **Dual BMM150** (`0x11` Left, `0x12` Right): magnetometers for compass heading and
//!   near-field magnetic accessory presence detection

use esp_hal::delay::Delay;
use mirui::prelude::Fixed;
use mirui_live_esp32s31_mosaico::pure::{atan2_deg, isqrt_u32, pick_due_sensor_slot};
use mirui_mosaico::MosaicoTelemetry;

use crate::audio::SharedI2c;
use crate::board::now_ms;

const BMI270_ADDR: u8 = 0x69;
const BQ27220_ADDR: u8 = 0x55;
const BMM150_LEFT_ADDR: u8 = 0x11;
const BMM150_RIGHT_ADDR: u8 = 0x12;

/// Near-field magnetic attachment threshold with hysteresis (microtesla).
const MAGNET_ATTACH_UT: i32 = 220;
const MAGNET_DETACH_UT: i32 = 160;

/// Detected instantaneous motion gesture from BMI270.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImuGesture {
    Shake { intensity: u16 },
    Knock { axis: u8, intensity: u16 },
}

pub struct BoardSensors {
    i2c: SharedI2c,
    imu_ready: bool,
    imu_chip_id: u8,
    bq_ready: bool,
    bmm_left_ready: bool,
    bmm_right_ready: bool,

    // Complementary filter & gesture detector state (fixed-point, zero float bloat)
    roll_deg: Fixed,
    pitch_deg: Fixed,
    prev_ax_mg: i16,
    prev_ay_mg: i16,
    prev_az_mg: i16,
    last_imu_ms: u64,
    last_compass_ms: u64,
    last_battery_ms: u64,
    last_shake_ms: u64,
    last_knock_ms: u64,
    shake_energy: u32,

    left_magnet: bool,
    right_magnet: bool,
    last_bmm_left_xy: Option<(i32, i32)>,
    last_bmm_right_xy: Option<(i32, i32)>,
    next_bmm_right: bool,
    poll_cursor: u8,
}

impl BoardSensors {
    pub fn new(i2c: SharedI2c) -> Self {
        let (imu_chip_id, imu_ready) = init_bmi270(&i2c);
        let bq_ready = probe_bq27220(&i2c);
        let bmm_left_ready = init_bmm150(&i2c, BMM150_LEFT_ADDR);
        let bmm_right_ready = init_bmm150(&i2c, BMM150_RIGHT_ADDR);
        let now = now_ms();
        Self {
            i2c,
            imu_ready,
            imu_chip_id,
            bq_ready,
            bmm_left_ready,
            bmm_right_ready,
            roll_deg: Fixed::ZERO,
            pitch_deg: Fixed::ZERO,
            prev_ax_mg: 0,
            prev_ay_mg: 0,
            prev_az_mg: 1000,
            last_imu_ms: now,
            last_compass_ms: 0,
            last_battery_ms: 0,
            last_shake_ms: 0,
            last_knock_ms: 0,
            shake_energy: 0,
            left_magnet: false,
            right_magnet: false,
            last_bmm_left_xy: None,
            last_bmm_right_xy: None,
            next_bmm_right: false,
            poll_cursor: 0,
        }
    }

    pub fn summary(&self) -> (u8, bool, bool, bool, bool) {
        (
            self.imu_chip_id,
            self.imu_ready,
            self.bq_ready,
            self.bmm_left_ready,
            self.bmm_right_ready,
        )
    }

    /// Rate-limited non-blocking sensor poll (IMU 25 Hz, compass ~15 Hz staggered
    /// L/R across frames, battery 1 Hz). Uses round-robin selection across due
    /// sensors and performs at most one I2C sensor transaction per call so no
    /// single render frame stalls on back-to-back 400 kHz I2C bursts and no
    /// sensor can starve another.
    pub fn poll(&mut self, out: &mut MosaicoTelemetry) -> Option<ImuGesture> {
        let now = now_ms();
        let due = [
            self.imu_ready && now.saturating_sub(self.last_imu_ms) >= 40,
            (self.bmm_left_ready || self.bmm_right_ready)
                && now.saturating_sub(self.last_compass_ms) >= 33,
            self.bq_ready && now.saturating_sub(self.last_battery_ms) >= 1000,
        ];
        let (slot, next_cursor) = pick_due_sensor_slot(self.poll_cursor, due)?;
        self.poll_cursor = next_cursor;

        match slot {
            // 1. BMI270 6-axis IMU @ 25 Hz (40 ms)
            0 => {
                let mut gesture = None;
                let dt_ms = now.saturating_sub(self.last_imu_ms).clamp(1, 100) as i32;
                self.last_imu_ms = now;
                if let Some((ax, ay, az, gx, gy, gz)) = read_bmi270(&self.i2c) {
                    // ±4g range -> 8192 LSB/g => mg = raw * 1000 / 8192
                    let ax_mg = ((i32::from(ax) * 1000) >> 13).clamp(-16000, 16000) as i16;
                    let ay_mg = ((i32::from(ay) * 1000) >> 13).clamp(-16000, 16000) as i16;
                    let az_mg = ((i32::from(az) * 1000) >> 13).clamp(-16000, 16000) as i16;
                    // ±1000 dps range -> 32.768 LSB/dps => dps = raw * 1000 / 32768
                    let gx_dps = ((i32::from(gx) * 1000) >> 15).clamp(-2000, 2000) as i16;
                    let gy_dps = ((i32::from(gy) * 1000) >> 15).clamp(-2000, 2000) as i16;
                    let gz_dps = ((i32::from(gz) * 1000) >> 15).clamp(-2000, 2000) as i16;

                    // Complementary filter: 94% integrated gyro + 6% accelerometer tilt.
                    let acc_roll = atan2_deg(i32::from(ay_mg), i32::from(az_mg));
                    let horiz = isqrt_u32(
                        (i32::from(ay_mg) * i32::from(ay_mg) + i32::from(az_mg) * i32::from(az_mg))
                            as u32,
                    ) as i32;
                    let acc_pitch = atan2_deg(-i32::from(ax_mg), horiz.max(1));

                    let d_roll = Fixed::from_ratio(i32::from(gx_dps) * dt_ms, 1000);
                    let d_pitch = Fixed::from_ratio(i32::from(gy_dps) * dt_ms, 1000);
                    let pred_roll =
                        (self.roll_deg + d_roll).clamp(Fixed::from_int(-180), Fixed::from_int(180));
                    let pred_pitch =
                        (self.pitch_deg + d_pitch).clamp(Fixed::from_int(-90), Fixed::from_int(90));
                    self.roll_deg =
                        pred_roll + ((acc_roll - pred_roll) * Fixed::from_ratio(6, 100));
                    self.pitch_deg =
                        pred_pitch + ((acc_pitch - pred_pitch) * Fixed::from_ratio(6, 100));

                    // High-pass jerk detector for Knock & Shake.
                    let dx = i32::from(ax_mg).abs_diff(i32::from(self.prev_ax_mg));
                    let dy = i32::from(ay_mg).abs_diff(i32::from(self.prev_ay_mg));
                    let dz = i32::from(az_mg).abs_diff(i32::from(self.prev_az_mg));
                    self.prev_ax_mg = ax_mg;
                    self.prev_ay_mg = ay_mg;
                    self.prev_az_mg = az_mg;
                    let jerk_max = dx.max(dy).max(dz);
                    let jerk_sum = dx + dy + dz;

                    self.shake_energy = (self.shake_energy * 3 / 4).saturating_add(jerk_sum);
                    if jerk_max >= 2100 && now.saturating_sub(self.last_knock_ms) >= 280 {
                        self.last_knock_ms = now;
                        let axis = if dx >= dy && dx >= dz {
                            0
                        } else if dy >= dz {
                            1
                        } else {
                            2
                        };
                        gesture = Some(ImuGesture::Knock {
                            axis,
                            intensity: jerk_max.min(u32::from(u16::MAX)) as u16,
                        });
                    } else if self.shake_energy >= 5200
                        && now.saturating_sub(self.last_shake_ms) >= 650
                    {
                        self.last_shake_ms = now;
                        let intensity = self.shake_energy.min(u32::from(u16::MAX)) as u16;
                        self.shake_energy = 0;
                        gesture = Some(ImuGesture::Shake { intensity });
                    }

                    out.imu_ready = true;
                    out.roll_deg = self.roll_deg;
                    out.pitch_deg = self.pitch_deg;
                    out.accel_x_mg = ax_mg;
                    out.accel_y_mg = ay_mg;
                    out.accel_z_mg = az_mg;
                    out.gyro_x_dps = gx_dps;
                    out.gyro_y_dps = gy_dps;
                    out.gyro_z_dps = gz_dps;
                }
                gesture
            }
            // 2. Dual BMM150 magnetometers @ ~15 Hz each (alternating L/R every 33 ms so max 1 I2C read/frame)
            1 => {
                self.last_compass_ms = now;
                let read_right = if self.bmm_left_ready && self.bmm_right_ready {
                    let r = self.next_bmm_right;
                    self.next_bmm_right = !r;
                    r
                } else {
                    self.bmm_right_ready
                };
                if !read_right
                    && self.bmm_left_ready
                    && let Some((mx, my, mz)) = read_bmm150(&self.i2c, BMM150_LEFT_ADDR)
                {
                    let mag = field_mag_ut(mx, my, mz);
                    out.left_field_ut = mag;
                    self.left_magnet = update_magnet_hysteresis(self.left_magnet, mag);
                    out.left_magnet = self.left_magnet;
                    self.last_bmm_left_xy = Some((mx, my));
                } else if read_right
                    && self.bmm_right_ready
                    && let Some((mx, my, mz)) = read_bmm150(&self.i2c, BMM150_RIGHT_ADDR)
                {
                    let mag = field_mag_ut(mx, my, mz);
                    out.right_field_ut = mag;
                    self.right_magnet = update_magnet_hysteresis(self.right_magnet, mag);
                    out.right_magnet = self.right_magnet;
                    self.last_bmm_right_xy = Some((mx, my));
                }
                let (mut sum_x, mut sum_y, mut active) = (0i32, 0i32, 0i32);
                if let Some((x, y)) = self.last_bmm_left_xy {
                    sum_x += x;
                    sum_y += y;
                    active += 1;
                }
                if let Some((x, y)) = self.last_bmm_right_xy {
                    sum_x += x;
                    sum_y += y;
                    active += 1;
                }
                if active > 0 {
                    out.compass_ready = true;
                    let mut deg = atan2_deg(sum_y, sum_x);
                    if deg < Fixed::ZERO {
                        deg += Fixed::from_int(360);
                    }
                    out.heading_deg = deg;
                }
                None
            }
            // 3. BQ27220 battery fuel gauge @ 1 Hz (1000 ms)
            _ => {
                self.last_battery_ms = now;
                if let Some((pct, mv, ma, temp_c10)) = read_bq27220(&self.i2c) {
                    out.battery_valid = true;
                    out.battery_percent = pct;
                    out.battery_voltage_mv = mv;
                    out.battery_current_ma = ma;
                    out.battery_charging = ma > 20;
                    out.battery_temp_c10 = temp_c10;
                }
                None
            }
        }
    }
}

fn init_bmi270(i2c: &SharedI2c) -> (u8, bool) {
    let delay = Delay::new();
    let mut chip_id = [0u8; 1];
    {
        let mut bus = i2c.borrow_mut();
        if bus.write_read(BMI270_ADDR, &[0x00], &mut chip_id).is_err() {
            return (0, false);
        }
    }
    if chip_id[0] != 0x24 {
        return (chip_id[0], false);
    }

    // Check if BMI270 ASIC config is already initialized (warm reboot without power cut).
    let mut internal = [0u8; 1];
    let already_init = i2c
        .borrow_mut()
        .write_read(BMI270_ADDR, &[0x21], &mut internal)
        .is_ok()
        && (internal[0] & 0x0F) == 0x01;

    if !already_init {
        // Mandatory Bosch BMI270 init sequence: soft reset -> adv_power_save=0 -> upload 8 KiB config.
        if i2c.borrow_mut().write(BMI270_ADDR, &[0x7E, 0xB6]).is_err() {
            return (chip_id[0], false);
        }
        delay.delay_millis(3);
        if i2c.borrow_mut().write(BMI270_ADDR, &[0x7C, 0x00]).is_err() {
            return (chip_id[0], false);
        }
        delay.delay_micros(500);
        if i2c.borrow_mut().write(BMI270_ADDR, &[0x59, 0x00]).is_err() {
            return (chip_id[0], false);
        }
        delay.delay_micros(500);

        // Upload 8 KiB Bosch config in 64-byte bursts (even length per BMI270 datasheet;
        // ~1.53 ms @ 400 kHz leaving ~3.47 ms margin under I2C0's 5 ms transaction timeout
        // during preemptive USB/audio IRQs) with 1 idempotent retry per chunk.
        let cfg = &bmi2::config::BMI270_CONFIG_FILE;
        let mut tx = [0u8; 65];
        tx[0] = 0x5E; // INIT_DATA
        let mut offset = 0usize;
        while offset < cfg.len() {
            let chunk = (cfg.len() - offset).min(64);
            let word_addr = (offset / 2) as u16;
            let addr_lo = (word_addr & 0x0F) as u8;
            let addr_hi = ((word_addr >> 4) & 0xFF) as u8;
            tx[1..1 + chunk].copy_from_slice(&cfg[offset..offset + chunk]);
            let mut ok = false;
            for _attempt in 0..2 {
                let mut bus = i2c.borrow_mut();
                if bus.write(BMI270_ADDR, &[0x5B, addr_lo, addr_hi]).is_ok()
                    && bus.write(BMI270_ADDR, &tx[..1 + chunk]).is_ok()
                {
                    ok = true;
                    break;
                }
            }
            if !ok {
                return (chip_id[0], false);
            }
            offset += chunk;
        }

        if i2c.borrow_mut().write(BMI270_ADDR, &[0x59, 0x01]).is_err() {
            return (chip_id[0], false);
        }
        delay.delay_millis(25);

        let ok = i2c
            .borrow_mut()
            .write_read(BMI270_ADDR, &[0x21], &mut internal)
            .is_ok()
            && (internal[0] & 0x0F) == 0x01;
        if !ok {
            return (chip_id[0], false);
        }
    }

    // Enable accel (100 Hz, ±4g) + gyro (200 Hz, ±1000 dps) in normal performance mode.
    const CONFIG_REGS: &[(u8, u8)] = &[
        (0x7D, 0x0E), // PWR_CTRL: acc_en | gyr_en | temp_en
        (0x40, 0xA8), // ACC_CONF: filter_perf=1, bwp=normal(2), odr=100Hz(8)
        (0x41, 0x01), // ACC_RANGE: ±4g
        (0x42, 0xE9), // GYR_CONF: filter_perf=1, noise_perf=1, bwp=normal(2), odr=200Hz(9)
        (0x43, 0x01), // GYR_RANGE: ±1000 dps
        (0x7C, 0x02), // PWR_CONF: fast_up=1, adv_power_save=0
    ];
    let mut bus = i2c.borrow_mut();
    for &(reg, val) in CONFIG_REGS {
        if bus.write(BMI270_ADDR, &[reg, val]).is_err() {
            return (chip_id[0], false);
        }
    }
    (chip_id[0], true)
}

fn read_bmi270(i2c: &SharedI2c) -> Option<(i16, i16, i16, i16, i16, i16)> {
    let mut raw = [0u8; 12];
    i2c.borrow_mut()
        .write_read(BMI270_ADDR, &[0x0C], &mut raw)
        .ok()?;
    let ax = i16::from_le_bytes([raw[0], raw[1]]);
    let ay = i16::from_le_bytes([raw[2], raw[3]]);
    let az = i16::from_le_bytes([raw[4], raw[5]]);
    let gx = i16::from_le_bytes([raw[6], raw[7]]);
    let gy = i16::from_le_bytes([raw[8], raw[9]]);
    let gz = i16::from_le_bytes([raw[10], raw[11]]);
    Some((ax, ay, az, gx, gy, gz))
}

fn probe_bq27220(i2c: &SharedI2c) -> bool {
    let mut buf = [0u8; 2];
    i2c.borrow_mut()
        .write_read(BQ27220_ADDR, &[0x08], &mut buf)
        .is_ok()
}

fn read_bq27220(i2c: &SharedI2c) -> Option<(u8, u16, i16, i16)> {
    let mut bus = i2c.borrow_mut();
    let mut raw = [0u8; 2];
    bus.write_read(BQ27220_ADDR, &[0x08], &mut raw).ok()?;
    let voltage_mv = u16::from_le_bytes(raw);
    bus.write_read(BQ27220_ADDR, &[0x0C], &mut raw).ok()?;
    let current_ma = i16::from_le_bytes(raw);
    bus.write_read(BQ27220_ADDR, &[0x06], &mut raw).ok()?;
    let temp_01k = u16::from_le_bytes(raw);
    let temp_c10 = (i32::from(temp_01k) - 2732).clamp(-400, 1250) as i16;
    bus.write_read(BQ27220_ADDR, &[0x2C], &mut raw).ok()?;
    let soc = u16::from_le_bytes(raw).min(100) as u8;
    Some((soc, voltage_mv, current_ma, temp_c10))
}

fn init_bmm150(i2c: &SharedI2c, addr: u8) -> bool {
    let delay = Delay::new();
    // Power control bit = 1 (suspend -> sleep) before reading chip ID.
    if i2c.borrow_mut().write(addr, &[0x4B, 0x01]).is_err() {
        return false;
    }
    delay.delay_millis(3);
    let mut id = [0u8; 1];
    if i2c.borrow_mut().write_read(addr, &[0x40], &mut id).is_err() || id[0] != 0x32 {
        return false;
    }
    let mut bus = i2c.borrow_mut();
    // Regular preset (REPXY=4, REPZ=14) + Normal operation mode 10 Hz (0x4C = 0x00).
    bus.write(addr, &[0x51, 0x04]).is_ok()
        && bus.write(addr, &[0x52, 0x0E]).is_ok()
        && bus.write(addr, &[0x4C, 0x00]).is_ok()
}

fn read_bmm150(i2c: &SharedI2c, addr: u8) -> Option<(i32, i32, i32)> {
    let mut raw = [0u8; 6];
    i2c.borrow_mut().write_read(addr, &[0x42], &mut raw).ok()?;
    // 13-bit signed X/Y (~0.3 uT/LSB), 15-bit signed Z (~0.15 uT/LSB).
    let x_raw = i32::from(i16::from_le_bytes([raw[0], raw[1]]) >> 3);
    let y_raw = i32::from(i16::from_le_bytes([raw[2], raw[3]]) >> 3);
    let z_raw = i32::from(i16::from_le_bytes([raw[4], raw[5]]) >> 1);
    Some((x_raw * 3 / 10, y_raw * 3 / 10, z_raw * 15 / 100))
}

#[inline]
fn field_mag_ut(x: i32, y: i32, z: i32) -> i32 {
    let sum =
        (i64::from(x) * i64::from(x) + i64::from(y) * i64::from(y) + i64::from(z) * i64::from(z))
            .min(i64::from(u32::MAX)) as u32;
    isqrt_u32(sum) as i32
}

#[inline]
fn update_magnet_hysteresis(current: bool, mag_ut: i32) -> bool {
    if current {
        mag_ut > MAGNET_DETACH_UT
    } else {
        mag_ut >= MAGNET_ATTACH_UT
    }
}
