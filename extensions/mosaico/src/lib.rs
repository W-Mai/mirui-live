//! Hardware-agnostic `mirui` extension crate for ESP-Mosaico boards.
//!
//! Pure `#![no_std]` + `alloc` with zero `esp-hal` dependency:
//! - Exposes a single nested host singleton model [`Mosaico`] (`display()`, `audio()`,
//!   `haptic()`, `board()`, `power()`, `imu()`, `compass()`, `mic()`, `slots()`)
//!   registered automatically by [`MosaicoPlugin`].
//! - Delegates display sleep / wake and power-off cleanly to `mirui`'s system
//!   [`PowerLevel`] so there is only one sleep state machine across core `App`,
//!   `PersistencePlugin`, Studio previews, and hardware drivers.
//! - Exposes declarative [`HapticFeedback`] ECS component (`[HapticFeedback::Click]`)
//!   and entity notification events (`SideButton`, `Shake`, `Knock`, `MagnetChanged`,
//!   `SlotChanged`, `PowerAlert`).
//! - Maps Tier 3 2x10P pin-header expansion slot rotary encoders & buttons directly into
//!   standard `mirui` `InputEvent::Rotary` / `InputEvent::Key` events, and carries
//!   camera frames over a zero-copy `Handle<Texture<'static>>` data plane.
//! - Exports [`MosaicoApi`] (`namespace = "mosaico"`) for `VmRuntime` and
//!   `LiveHost::export_api::<MosaicoApi>()`, enabling zero-special-casing Studio
//!   auto-discovery and offline `.mrapi` authoring.
#![no_std]

extern crate alloc;

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

use mirui::app::plugin::{Plugin, PluginContext};
use mirui::app::power::PowerLevel;
use mirui::app::{App, RendererFactory};
use mirui::core::cache::Handle;
use mirui::ecs::{Entity, World};
use mirui::input::event::contract::{EntityNotification, EntitySource, Event};
use mirui::input::event::hit_test::hit_test;
use mirui::input::event::input::PhysicalKey;
use mirui::prelude::*;
use mirui::render::texture::Texture;
use mirui::surface::{DisplayInfo, InputEvent, PointerButton, Surface};
use mirui::ui::widgets::{Image, ImageSource};
use mirui::ui::{Parent, WidgetRoot};

/// Default hardware display brightness (`0..=255`).
pub const DEFAULT_BRIGHTNESS: u8 = 255;
/// Minimum non-black display brightness when active (`0..=255`).
pub const MIN_BRIGHTNESS: u8 = 12;
/// Default calibrated hardware speaker volume (`0..=100`).
pub const DEFAULT_VOLUME: u8 = 80;
/// Maximum single haptic pulse duration in milliseconds.
pub const MAX_HAPTIC_MS: u16 = 500;
/// Resource token used for zero-copy Tier 3 camera texture frames (`Image (src: dev.slots().camera_token())`).
pub const CAMERA_TEXTURE_TOKEN: &str = "mosaico.camera";

/// Dead-band threshold for IMU orientation updates (`0.5°`, prevents idle redraws).
pub const IMU_ANGLE_DEADBAND: Fixed = Fixed::from_ratio(1, 2);
/// Dead-band threshold for IMU linear acceleration (`25 mg`).
pub const IMU_ACCEL_DEADBAND_MG: i16 = 25;
/// Dead-band threshold for IMU angular rate (`2 deg/s`).
pub const IMU_GYRO_DEADBAND_DPS: i16 = 2;
/// Dead-band threshold for compass heading (`1.0°`).
pub const COMPASS_HEADING_DEADBAND: Fixed = Fixed::ONE;
/// Dead-band threshold for magnetometer field magnitude (`15 uT`).
pub const COMPASS_FIELD_DEADBAND_UT: i32 = 15;
/// Dead-band threshold for expansion-slot analog joystick (`15 / 1000`).
pub const SLOT_JOY_DEADBAND: i16 = 15;
/// Low-battery alert threshold percentage when discharging.
pub const LOW_BATTERY_PERCENT: u8 = 15;

/// Left (`H2`, `0x50`) or right (`H1`, `0x51`) 2x10P pin-header expansion slot side.
#[mirui::native(namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SlotSide {
    #[default]
    Left = 0,
    Right = 1,
}

/// Identified hardware module class read from a 2x10P expansion slot's AT24C02 EEPROM.
#[mirui::native(namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SlotModuleKind {
    #[default]
    Empty = 0,
    Unknown = 1,
    Joystick = 2,
    Rotary = 3,
    Interaction = 4,
    Environment = 5,
    LedMatrix = 6,
    Camera = 7,
}

/// Outbound microphone control state synced from `MosaicoMic` to firmware audio/I2S RX.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicControl {
    pub listening: bool,
    pub recording: bool,
    pub clear_seq: u32,
    pub play_seq: u32,
    pub play_rate: Fixed,
}

/// Outbound expansion-slot actuator state synced from `MosaicoSlots` to firmware subboard drivers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotControl {
    pub led_r: u8,
    pub led_g: u8,
    pub led_b: u8,
    pub led_brightness: u8,
    pub camera_active: bool,
    pub camera_flash: bool,
    /// Horizontal mirror for front-facing selfie mode (`true` = front/mirrored, `false` = rear/world).
    pub camera_mirror: bool,
    pub ir_tx_seq: u32,
    pub ir_addr: u8,
    pub ir_cmd: u8,
}

/// Snapshot of board sensor, fuel-gauge, magnetometer, mic, and 2x10P expansion-slot readings
/// passed into [`MosaicoPlugin::ingest_telemetry`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MosaicoTelemetry {
    pub battery_valid: bool,
    pub battery_percent: u8,
    pub battery_voltage_mv: u16,
    pub battery_current_ma: i16,
    pub battery_charging: bool,
    pub battery_temp_c10: i16,

    pub imu_ready: bool,
    pub roll_deg: Fixed,
    pub pitch_deg: Fixed,
    pub accel_x_mg: i16,
    pub accel_y_mg: i16,
    pub accel_z_mg: i16,
    pub gyro_x_dps: i16,
    pub gyro_y_dps: i16,
    pub gyro_z_dps: i16,

    pub compass_ready: bool,
    pub heading_deg: Fixed,
    pub left_field_ut: i32,
    pub right_field_ut: i32,
    pub left_magnet: bool,
    pub right_magnet: bool,

    pub mic_level: u8,
    pub mic_spectrum_packed: u64,
    pub mic_recorded_ms: u32,

    pub left_slot_kind: SlotModuleKind,
    pub left_slot_id: u16,
    pub right_slot_kind: SlotModuleKind,
    pub right_slot_id: u16,
    pub joy_x: i16,
    pub joy_y: i16,
    pub joy_pressed: bool,
    pub env_temp_c10: i16,
    pub env_humidity_p10: u16,
    /// AS312 PIR human motion sensor state on an attached Interaction module.
    pub pir_motion: bool,
    /// GL5506 photoresistor normalized ambient light (`0..=1000`) on an attached Interaction module.
    pub ambient_light: u16,
    /// Interaction module left `TOUCH & KEY` pad pressed state (capacitive touch or key-to-GND).
    pub key_left: bool,
    /// Interaction module right `TOUCH & KEY` pad pressed state (capacitive touch or key-to-GND).
    pub key_right: bool,
}

/// Standard `mirui` input or zero-copy camera frame produced by a Tier 3 2x10P expansion slot.
#[derive(Clone)]
pub enum MosaicoSlotInput {
    /// Expansion rotary knob detent delta -> standard `InputEvent::Rotary`.
    Rotary { id: u8, delta: i16 },
    /// Expansion button / capacitive touch pad press or release -> standard `InputEvent::Key`.
    Key { key: PhysicalKey, pressed: bool },
    /// Zero-copy camera frame handle -> bound directly to `ImageSource::Handle` & [`MosaicoCameraFeed`].
    CameraFrame(Handle<Texture<'static>>),
}

/// Private marker component tagging `Image` widgets currently bound to the zero-copy
/// Tier 3 camera texture feed so late mounts, reactive re-evaluations, and stream stop
/// stay cleanly synchronized without pixel copies or fixed entity caps.
#[mirui::component]
#[derive(Clone, Copy, Debug, Default)]
struct MosaicoCameraBound;

/// ECS resource retaining the latest zero-copy camera `Handle<Texture<'static>>`
/// (zero pixel copies through VM or resource cache) plus a reusable entity scratch list
/// to guarantee zero per-frame heap allocations during camera binding sync.
pub struct MosaicoCameraFeed {
    latest: Option<Handle<Texture<'static>>>,
    scratch: Vec<Entity>,
}

impl MosaicoCameraFeed {
    fn new() -> Self {
        Self {
            latest: None,
            scratch: Vec::new(),
        }
    }

    /// Borrow the latest zero-copy camera frame handle if active.
    pub fn latest(&self) -> Option<&Handle<Texture<'static>>> {
        self.latest.as_ref()
    }
}

/// Hardware abstraction injected into [`MosaicoPlugin`] by board firmware or host mocks.
pub trait MosaicoBackend: 'static {
    /// Human-readable hardware board revision string (for example `"v1.0"` or `"v1.2"`).
    fn board_revision(&self) -> &'static str;

    /// Apply active AMOLED brightness (`12..=255`).
    fn set_brightness(&mut self, brightness: u8);

    /// Apply hardware codec speaker volume (`0..=100`, orthogonal to `AudioHandle` bus gains).
    fn set_volume(&mut self, volume: u8);

    /// Apply hardware speaker mute state (`true` = muted).
    fn set_muted(&mut self, muted: bool);

    /// Trigger a non-blocking haptic motor pulse for `duration_ms` milliseconds.
    fn haptic_pulse(&mut self, duration_ms: u16);

    /// Control onboard status LED (`GPIO3` active-low on v1.0; no-op on v1.2).
    fn set_led(&mut self, _on: bool) {}

    /// Request board power-off (SAM8108 `GPIO57` open-drain low) when `DeepSleep` is committed.
    fn request_power_off(&mut self) {}

    /// Apply on-demand microphone listening/recording/playback controls to ES8311 I2S RX.
    fn sync_mic(&mut self, _control: MicControl) {}

    /// Apply 2x10P expansion-slot RGB LED, IR TX, camera flash & stream state to subboard hardware.
    fn sync_slots(&mut self, _control: SlotControl) {}
}

/// Zero-cost no-op [`MosaicoBackend`] for headless previews and host tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullMosaicoBackend;

impl MosaicoBackend for NullMosaicoBackend {
    fn board_revision(&self) -> &'static str {
        "sim"
    }
    fn set_brightness(&mut self, _brightness: u8) {}
    fn set_volume(&mut self, _volume: u8) {}
    fn set_muted(&mut self, _muted: bool) {}
    fn haptic_pulse(&mut self, _duration_ms: u16) {}
}

/// Declarative tactile feedback preset attached to any interactive widget:
/// `Button ("Confirm") [HapticFeedback::Confirm] on Tap(...)`.
#[mirui::component]
#[mirui::native(component, namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HapticFeedback {
    #[default]
    Click,
    Tick,
    Confirm,
    Warning,
}

#[mirui::native(namespace = "mosaico")]
impl HapticFeedback {
    /// Pulse duration in milliseconds for this feedback preset.
    #[inline]
    pub const fn duration_ms(self) -> u16 {
        match self {
            Self::Click => 12,
            Self::Tick => 8,
            Self::Confirm => 24,
            Self::Warning => 45,
        }
    }
}

/// Notification delivered to visible UI nodes listening via `on SideButton(...)`
/// when the physical side button receives a short click while awake.
#[mirui::native(event(no_emit), namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SideButton {
    /// Cumulative count of side-button clicks since boot.
    pub clicks: u32,
}

impl Event for SideButton {
    type Route = EntityNotification;
    type Source = EntitySource;
    type Options = ();
}

/// Notification delivered when the BMI270 IMU detects a device shake gesture.
#[mirui::native(event(no_emit), namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shake {
    /// Peak shake acceleration magnitude in milli-g.
    pub intensity: u16,
}

impl Event for Shake {
    type Route = EntityNotification;
    type Source = EntitySource;
    type Options = ();
}

/// Notification delivered when the BMI270 IMU detects a sharp knock / tap impulse.
#[mirui::native(event(no_emit), namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Knock {
    /// Dominant axis (`0 = X`, `1 = Y`, `2 = Z`).
    pub axis: u8,
    /// Peak impulse magnitude in milli-g.
    pub intensity: u16,
}

impl Event for Knock {
    type Route = EntityNotification;
    type Source = EntitySource;
    type Options = ();
}

/// Notification delivered when a dual-BMM150 magnetometer detects magnetic attachment/detachment.
#[mirui::native(event(no_emit), namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MagnetChanged {
    pub side: SlotSide,
    pub present: bool,
    pub field_ut: i32,
}

impl Event for MagnetChanged {
    type Route = EntityNotification;
    type Source = EntitySource;
    type Options = ();
}

/// Notification delivered when a Tier 3 2x10P pin-header expansion module is attached or detached.
#[mirui::native(event(no_emit), namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotChanged {
    pub side: SlotSide,
    pub kind: SlotModuleKind,
    pub module_id: u16,
}

impl Event for SlotChanged {
    type Route = EntityNotification;
    type Source = EntitySource;
    type Options = ();
}

/// Notification delivered on low-battery or charger plug/unplug state transitions.
#[mirui::native(event(no_emit), namespace = "mosaico")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerAlert {
    pub percent: u8,
    pub charging: bool,
}

impl Event for PowerAlert {
    type Route = EntityNotification;
    type Source = EntitySource;
    type Options = ();
}

/// Display brightness and sleep controls bound under `Mosaico::display()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoDisplay {
    /// Hardware AMOLED brightness (`12..=255`).
    #[observe]
    pub brightness: u8,
    /// `true` while the display is awake (`Active` / `Dimmed` / `Ambient`), `false` in `Standby`/`DeepSleep`.
    #[observe]
    pub awake: bool,
}

#[model]
impl MosaicoDisplay {
    /// Set active hardware AMOLED brightness (clamped to `12..=255`).
    pub fn set_brightness(&mut self, value: u8) {
        self.brightness = value.max(MIN_BRIGHTNESS);
    }

    /// Set display awake state (`true` = `PowerLevel::Active`, `false` = `PowerLevel::Standby`).
    pub fn set_awake(&mut self, awake: bool) {
        self.awake = awake;
    }

    /// Put the device display to sleep by delegating to `PowerLevel::Standby`.
    pub fn sleep(&mut self) {
        self.awake = false;
    }

    /// Wake the device display by delegating to `PowerLevel::Active`.
    pub fn wake(&mut self) {
        self.awake = true;
    }

    /// Toggle display sleep (`PowerLevel::Standby` <-> `PowerLevel::Active`).
    pub fn toggle_sleep(&mut self) {
        self.awake = !self.awake;
    }

    fn sync_awake(&mut self, awake: bool) {
        if self.awake != awake {
            self.awake = awake;
        }
    }
}

/// Hardware audio codec volume and mute state bound under `Mosaico::audio()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoAudio {
    /// Calibrated hardware codec speaker volume (`0..=100`).
    #[observe]
    pub volume: u8,
    /// Hardware speaker mute state.
    #[observe]
    pub muted: bool,
}

#[model]
impl MosaicoAudio {
    /// Set hardware speaker volume (`0..=100`).
    pub fn set_volume(&mut self, value: u8) {
        self.volume = value.min(100);
    }

    /// Set hardware speaker mute state.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Toggle hardware speaker mute state.
    pub fn toggle_muted(&mut self) {
        self.muted = !self.muted;
    }
}

/// Haptic motor controls bound under `Mosaico::haptic()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoHaptic {
    /// Master enable switch for declarative `[HapticFeedback]` and imperative pulses.
    #[observe]
    pub enabled: bool,
    /// Monotonic counter incremented on every imperative haptic pulse request.
    #[observe]
    pub pulse_seq: u32,
    /// Duration in milliseconds of the most recent imperative haptic pulse.
    #[observe]
    pub last_pulse_ms: u16,
}

#[model]
impl MosaicoHaptic {
    /// Enable or disable haptic feedback globally.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Toggle global haptic feedback.
    pub fn toggle_enabled(&mut self) {
        self.enabled = !self.enabled;
    }

    /// Fire an imperative haptic pulse (`1..=500 ms`) when haptics are enabled.
    pub fn pulse(&mut self, duration_ms: u16) {
        if !self.enabled || duration_ms == 0 {
            return;
        }
        self.last_pulse_ms = duration_ms.min(MAX_HAPTIC_MS);
        self.pulse_seq = self.pulse_seq.wrapping_add(1);
    }

    /// Crisp 12 ms tactile click pulse.
    pub fn click(&mut self) {
        self.pulse(HapticFeedback::Click.duration_ms());
    }

    /// Subtle 8 ms rotary / stepper tick pulse.
    pub fn tick(&mut self) {
        self.pulse(HapticFeedback::Tick.duration_ms());
    }

    /// 24 ms confirmation pulse.
    pub fn confirm(&mut self) {
        self.pulse(HapticFeedback::Confirm.duration_ms());
    }

    /// 45 ms warning pulse.
    pub fn warning(&mut self) {
        self.pulse(HapticFeedback::Warning.duration_ms());
    }
}

/// Static board identity, status LED, and side-button telemetry bound under `Mosaico::board()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoBoard {
    /// Hardware board revision label (e.g. `"v1.0"`, `"v1.2"`, or `"sim"`).
    #[observe]
    pub revision: String,
    /// Cumulative count of side-button short clicks since boot.
    #[observe]
    pub side_clicks: u32,
    /// Onboard status LED (`GPIO3` active-low on v1.0; no-op on v1.2).
    #[observe]
    pub led: bool,
}

#[model]
impl MosaicoBoard {
    /// Set onboard status LED state.
    pub fn set_led(&mut self, on: bool) {
        self.led = on;
    }

    /// Toggle onboard status LED state.
    pub fn toggle_led(&mut self) {
        self.led = !self.led;
    }

    fn record_side_click(&mut self) {
        self.side_clicks = self.side_clicks.wrapping_add(1);
    }
}

/// BQ27220 battery fuel gauge telemetry and shutdown request bound under `Mosaico::power()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoPower {
    /// State of charge (`0..=100%`).
    #[observe]
    pub percent: u8,
    /// Battery terminal voltage in millivolts.
    #[observe]
    pub voltage_mv: u16,
    /// Signed battery current in milliamps (`> 0` charging, `< 0` discharging).
    #[observe]
    pub current_ma: i16,
    /// `true` while charging / external USB power is supplying current.
    #[observe]
    pub charging: bool,
    /// Battery / IC temperature in tenths of °C (e.g. `254` = `25.4 °C`).
    #[observe]
    pub temperature_c10: i16,
    /// `true` when discharging at or below [`LOW_BATTERY_PERCENT`].
    #[observe]
    pub low_battery: bool,
    /// `true` when a real BQ27220 fuel gauge responded on `I2C0`.
    #[observe]
    pub ready: bool,
    /// Monotonic counter bumped by [`Self::power_off`] to trigger `PowerLevel::DeepSleep`.
    #[observe]
    pub shutdown_seq: u32,
}

#[model]
impl MosaicoPower {
    /// Request deep sleep / power-off through `App`'s single [`PowerLevel`] state machine.
    pub fn power_off(&mut self) {
        self.shutdown_seq = self.shutdown_seq.wrapping_add(1);
    }

    fn sync_from_sample(
        &mut self,
        percent: u8,
        voltage_mv: u16,
        current_ma: i16,
        charging: bool,
        temp_c10: i16,
    ) {
        let clamped_pct = percent.min(100);
        let low = clamped_pct <= LOW_BATTERY_PERCENT && !charging;

        if !self.ready {
            self.ready = true;
        }
        if self.percent != clamped_pct {
            self.percent = clamped_pct;
        }
        if self.voltage_mv.abs_diff(voltage_mv) >= 15 || (voltage_mv != 0 && self.voltage_mv == 0) {
            self.voltage_mv = voltage_mv;
        }
        if self.current_ma.abs_diff(current_ma) >= 10 || (current_ma != 0 && self.current_ma == 0) {
            self.current_ma = current_ma;
        }
        if self.charging != charging {
            self.charging = charging;
        }
        if self.temperature_c10.abs_diff(temp_c10) >= 3
            || (temp_c10 != 0 && self.temperature_c10 == 0)
        {
            self.temperature_c10 = temp_c10;
        }
        if self.low_battery != low {
            self.low_battery = low;
        }
    }
}

/// BMI270 6-axis IMU orientation & motion telemetry bound under `Mosaico::imu()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoImu {
    /// Complementary-filtered roll angle in degrees.
    #[observe]
    pub roll_deg: Fixed,
    /// Complementary-filtered pitch angle in degrees.
    #[observe]
    pub pitch_deg: Fixed,
    /// Linear acceleration along X in milli-g.
    #[observe]
    pub accel_x_mg: i16,
    /// Linear acceleration along Y in milli-g.
    #[observe]
    pub accel_y_mg: i16,
    /// Linear acceleration along Z in milli-g.
    #[observe]
    pub accel_z_mg: i16,
    /// Angular rate around X in deg/s.
    #[observe]
    pub gyro_x_dps: i16,
    /// Angular rate around Y in deg/s.
    #[observe]
    pub gyro_y_dps: i16,
    /// Angular rate around Z in deg/s.
    #[observe]
    pub gyro_z_dps: i16,
    /// `true` when BMI270 responded on `I2C0 (0x69)`.
    #[observe]
    pub ready: bool,
}

#[model]
impl MosaicoImu {
    #[allow(clippy::too_many_arguments)]
    fn sync_from_sample(
        &mut self,
        ready: bool,
        roll: Fixed,
        pitch: Fixed,
        ax: i16,
        ay: i16,
        az: i16,
        gx: i16,
        gy: i16,
        gz: i16,
    ) {
        if self.ready != ready {
            self.ready = ready;
        }
        if !ready {
            return;
        }
        if (self.roll_deg - roll).abs() >= IMU_ANGLE_DEADBAND {
            self.roll_deg = roll;
        }
        if (self.pitch_deg - pitch).abs() >= IMU_ANGLE_DEADBAND {
            self.pitch_deg = pitch;
        }
        if self.accel_x_mg.abs_diff(ax) >= IMU_ACCEL_DEADBAND_MG as u16 {
            self.accel_x_mg = ax;
        }
        if self.accel_y_mg.abs_diff(ay) >= IMU_ACCEL_DEADBAND_MG as u16 {
            self.accel_y_mg = ay;
        }
        if self.accel_z_mg.abs_diff(az) >= IMU_ACCEL_DEADBAND_MG as u16 {
            self.accel_z_mg = az;
        }
        if self.gyro_x_dps.abs_diff(gx) >= IMU_GYRO_DEADBAND_DPS as u16 {
            self.gyro_x_dps = gx;
        }
        if self.gyro_y_dps.abs_diff(gy) >= IMU_GYRO_DEADBAND_DPS as u16 {
            self.gyro_y_dps = gy;
        }
        if self.gyro_z_dps.abs_diff(gz) >= IMU_GYRO_DEADBAND_DPS as u16 {
            self.gyro_z_dps = gz;
        }
    }
}

/// Dual-BMM150 magnetometer heading and left/right near-field detection bound under `Mosaico::compass()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoCompass {
    /// Tilt-compensated heading in degrees (`0..360°`).
    #[observe]
    pub heading_deg: Fixed,
    /// Left magnetometer (`0x11`) total field magnitude in microtesla.
    #[observe]
    pub left_field_ut: i32,
    /// Right magnetometer (`0x12`) total field magnitude in microtesla.
    #[observe]
    pub right_field_ut: i32,
    /// `true` when a strong magnetic field (magnetic accessory) is near the left side.
    #[observe]
    pub left_magnet: bool,
    /// `true` when a strong magnetic field (magnetic accessory) is near the right side.
    #[observe]
    pub right_magnet: bool,
    /// `true` when at least one BMM150 responded on `I2C0`.
    #[observe]
    pub ready: bool,
}

#[model]
impl MosaicoCompass {
    fn sync_from_sample(
        &mut self,
        ready: bool,
        heading: Fixed,
        left_ut: i32,
        right_ut: i32,
        left_mag: bool,
        right_mag: bool,
    ) {
        if self.ready != ready {
            self.ready = ready;
        }
        if !ready {
            return;
        }
        let mut delta_deg = (self.heading_deg - heading).abs();
        if delta_deg > Fixed::from_int(180) {
            delta_deg = Fixed::from_int(360) - delta_deg;
        }
        if delta_deg >= COMPASS_HEADING_DEADBAND {
            self.heading_deg = heading;
        }
        if self.left_field_ut.abs_diff(left_ut) >= COMPASS_FIELD_DEADBAND_UT as u32 {
            self.left_field_ut = left_ut;
        }
        if self.right_field_ut.abs_diff(right_ut) >= COMPASS_FIELD_DEADBAND_UT as u32 {
            self.right_field_ut = right_ut;
        }
        if self.left_magnet != left_mag {
            self.left_magnet = left_mag;
        }
        if self.right_magnet != right_mag {
            self.right_magnet = right_mag;
        }
    }
}

/// On-demand ES8311 microphone spectrum, PSRAM recording, and pitch-shifted playback
/// controls bound under `Mosaico::mic()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoMic {
    /// Enable live microphone monitoring (I2S RX DMA only runs while `listening || recording`).
    #[observe]
    pub listening: bool,
    /// Capture microphone PCM into the bounded PSRAM circular recording buffer.
    #[observe]
    pub recording: bool,
    /// Duration of captured audio currently stored in the PSRAM recording buffer (ms).
    #[observe]
    pub recorded_ms: u32,
    /// Live envelope amplitude (`0..=255`).
    #[observe]
    pub level: u8,
    /// Low 4 frequency bands (`0..=3`, 1 byte per band).
    #[observe]
    pub spectrum_lo: u32,
    /// High 4 frequency bands (`4..=7`, 1 byte per band).
    #[observe]
    pub spectrum_hi: u32,
    /// Monotonic counter incremented by [`Self::clear_recording`].
    #[observe]
    pub clear_seq: u32,
    /// Monotonic counter incremented by [`Self::play_recording`].
    #[observe]
    pub play_seq: u32,
    /// Playback speed / pitch multiplier requested by [`Self::play_recording`].
    #[observe]
    pub play_rate: Fixed,
}

#[model]
impl MosaicoMic {
    /// Enable or disable live microphone listening.
    pub fn set_listening(&mut self, listening: bool) {
        self.listening = listening;
    }

    /// Enable or disable PSRAM microphone recording (also enables listening when started).
    pub fn set_recording(&mut self, recording: bool) {
        if recording {
            self.start_recording();
        } else {
            self.stop_recording();
        }
    }

    /// Start recording microphone audio into PSRAM (also enables RX capture).
    pub fn start_recording(&mut self) {
        self.listening = true;
        self.recording = true;
    }

    /// Stop recording while preserving the captured audio buffer in PSRAM.
    pub fn stop_recording(&mut self) {
        self.recording = false;
    }

    /// Clear the PSRAM recording buffer.
    pub fn clear_recording(&mut self) {
        self.recording = false;
        self.recorded_ms = 0;
        self.clear_seq = self.clear_seq.wrapping_add(1);
    }

    /// Play the captured PSRAM recording through `AudioMixer` at speed/pitch `rate`
    /// (for example `Fixed::from_ratio(3, 2)` for 1.5x chipmunk pitch shift).
    pub fn play_recording(&mut self, rate: Fixed) {
        self.play_rate = rate.clamp(Fixed::from_ratio(1, 4), Fixed::from_int(4));
        self.play_seq = self.play_seq.wrapping_add(1);
    }

    /// Read one of the 8 microphone spectrum bands (`0..=7`, clamped to `0..=255`).
    pub fn band(&self, index: u8) -> u8 {
        if index < 4 {
            ((self.spectrum_lo >> (u32::from(index) * 8)) & 0xFF) as u8
        } else if index < 8 {
            ((self.spectrum_hi >> (u32::from(index - 4) * 8)) & 0xFF) as u8
        } else {
            0
        }
    }

    fn sync_from_sample(&mut self, level: u8, spectrum_packed: u64, recorded_ms: u32) {
        if self.level.abs_diff(level) >= 3 || (level == 0 && self.level != 0) {
            self.level = level;
        }
        let lo = (spectrum_packed & 0xFFFF_FFFF) as u32;
        let hi = (spectrum_packed >> 32) as u32;
        if self.spectrum_lo != lo {
            self.spectrum_lo = lo;
        }
        if self.spectrum_hi != hi {
            self.spectrum_hi = hi;
        }
        if self.recorded_ms != recorded_ms {
            self.recorded_ms = recorded_ms;
        }
    }
}

/// Tier 3 left (`H2`, `0x50`) / right (`H1`, `0x51`) 2x10P pin-header expansion slots
/// (I2C EEPROM auto-detection, Interaction touch/IR/PIR/LDR/RGB, analog joystick,
/// environment telemetry, and zero-copy DVP camera texture seam) bound under `Mosaico::slots()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoSlots {
    /// Detected module type on the `H2` (`0x50`) 2x10P expansion slot.
    #[observe]
    pub left_kind: SlotModuleKind,
    /// Raw EEPROM module ID on the `H2` (`0x50`) expansion slot (`0` when empty).
    #[observe]
    pub left_id: u16,
    /// Detected module type on the `H1` (`0x51`) 2x10P expansion slot.
    #[observe]
    pub right_kind: SlotModuleKind,
    /// Raw EEPROM module ID on the `H1` (`0x51`) expansion slot (`0` when empty).
    #[observe]
    pub right_id: u16,
    /// Analog joystick X axis (`-1000..=1000`, dead-band filtered).
    #[observe]
    pub joy_x: i16,
    /// Analog joystick Y axis (`-1000..=1000`, dead-band filtered).
    #[observe]
    pub joy_y: i16,
    /// Analog joystick center button state.
    #[observe]
    pub joy_pressed: bool,
    /// Expansion environment sensor temperature in tenths of °C.
    #[observe]
    pub env_temp_c10: i16,
    /// Expansion environment sensor relative humidity in tenths of `%RH`.
    #[observe]
    pub env_humidity_p10: u16,
    /// Interaction module AS312 PIR human motion detection (`true` = motion active).
    #[observe]
    pub pir_motion: bool,
    /// Interaction module GL5506 photoresistor ambient light (`0..=1000`).
    #[observe]
    pub ambient_light: u16,
    /// Interaction module left `TOUCH & KEY` pad pressed state.
    #[observe]
    pub key_left: bool,
    /// Interaction module right `TOUCH & KEY` pad pressed state.
    #[observe]
    pub key_right: bool,
    /// Expansion RGB LED red channel (`0..=255`).
    #[observe]
    pub led_r: u8,
    /// Expansion RGB LED green channel (`0..=255`).
    #[observe]
    pub led_g: u8,
    /// Expansion RGB LED blue channel (`0..=255`).
    #[observe]
    pub led_b: u8,
    /// Expansion RGB LED brightness (`0..=255`).
    #[observe]
    pub led_brightness: u8,
    /// Monotonic counter incremented by [`Self::send_ir_nec`].
    #[observe]
    pub ir_tx_seq: u32,
    /// Last 8-bit NEC IR address transmitted via [`Self::send_ir_nec`].
    #[observe]
    pub ir_last_addr: u8,
    /// Last 8-bit NEC IR command transmitted via [`Self::send_ir_nec`].
    #[observe]
    pub ir_last_cmd: u8,
    /// Enable zero-copy DVP camera capture when a camera module is mounted on the `H2` (`0x50`) slot.
    #[observe]
    pub camera_active: bool,
    /// Toggle the camera module supplemental flash LED (`GPIO34`, active-low open-drain).
    #[observe]
    pub camera_flash: bool,
    /// Horizontal mirror mode (`true` = front/selfie mirrored, `false` = rear/world un-mirrored).
    #[observe]
    pub camera_mirror: bool,
    /// Monotonic counter incremented whenever a new zero-copy camera frame is published.
    #[observe]
    pub camera_frame_seq: u32,
    /// Texture resource token (`"mosaico.camera"`) for binding zero-copy camera frames to `Image`.
    #[observe]
    pub camera_token: String,
}

#[model]
impl MosaicoSlots {
    /// Set RGB color on an attached LED / Interaction expansion module.
    pub fn set_led_rgb(&mut self, r: u8, g: u8, b: u8) {
        self.led_r = r;
        self.led_g = g;
        self.led_b = b;
    }

    /// Set red channel (`0..=255`) on an attached LED / Interaction expansion module.
    pub fn set_led_r(&mut self, r: u8) {
        self.led_r = r;
    }

    /// Set green channel (`0..=255`) on an attached LED / Interaction expansion module.
    pub fn set_led_g(&mut self, g: u8) {
        self.led_g = g;
    }

    /// Set blue channel (`0..=255`) on an attached LED / Interaction expansion module.
    pub fn set_led_b(&mut self, b: u8) {
        self.led_b = b;
    }

    /// Set overall LED brightness (`0..=255`) on an attached LED / Interaction expansion module.
    pub fn set_led_brightness(&mut self, brightness: u8) {
        self.led_brightness = brightness;
    }

    /// Transmit one standard 38 kHz NEC infrared frame (`address`, `command`) on an attached
    /// Interaction expansion module's IR LED (`GPIO48` on `H2` / `GPIO47` on `H1`).
    pub fn send_ir_nec(&mut self, address: u8, command: u8) {
        self.ir_last_addr = address;
        self.ir_last_cmd = command;
        self.ir_tx_seq = self.ir_tx_seq.wrapping_add(1);
    }

    /// Enable or disable zero-copy DVP camera capture on the `H2` (`0x50`) slot.
    pub fn set_camera_active(&mut self, active: bool) {
        self.camera_active = active;
    }

    /// Turn the camera module's supplemental flash LED (`GPIO34`) on or off.
    pub fn set_camera_flash(&mut self, on: bool) {
        self.camera_flash = on;
    }

    /// Select front-facing selfie mirror (`true`) vs rear/world un-mirrored (`false`) camera mode.
    pub fn set_camera_mirror(&mut self, mirror: bool) {
        self.camera_mirror = mirror;
    }

    /// Toggle between front-facing (mirrored) and rear-facing (un-mirrored) camera orientation.
    pub fn toggle_camera_mirror(&mut self) {
        self.camera_mirror = !self.camera_mirror;
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_from_sample(
        &mut self,
        left_kind: SlotModuleKind,
        left_id: u16,
        right_kind: SlotModuleKind,
        right_id: u16,
        joy_x: i16,
        joy_y: i16,
        joy_pressed: bool,
        env_temp_c10: i16,
        env_humidity_p10: u16,
        pir_motion: bool,
        ambient_light: u16,
        key_left: bool,
        key_right: bool,
    ) {
        if self.left_kind != left_kind {
            self.left_kind = left_kind;
        }
        if self.left_id != left_id {
            self.left_id = left_id;
        }
        if self.right_kind != right_kind {
            self.right_kind = right_kind;
        }
        if self.right_id != right_id {
            self.right_id = right_id;
        }
        let jx = joy_x.clamp(-1000, 1000);
        let jy = joy_y.clamp(-1000, 1000);
        if self.joy_x.abs_diff(jx) >= SLOT_JOY_DEADBAND as u16 || (jx == 0 && self.joy_x != 0) {
            self.joy_x = jx;
        }
        if self.joy_y.abs_diff(jy) >= SLOT_JOY_DEADBAND as u16 || (jy == 0 && self.joy_y != 0) {
            self.joy_y = jy;
        }
        if self.joy_pressed != joy_pressed {
            self.joy_pressed = joy_pressed;
        }
        if self.env_temp_c10.abs_diff(env_temp_c10) >= 2
            || (env_temp_c10 != 0 && self.env_temp_c10 == 0)
        {
            self.env_temp_c10 = env_temp_c10;
        }
        if self.env_humidity_p10.abs_diff(env_humidity_p10) >= 5
            || (env_humidity_p10 != 0 && self.env_humidity_p10 == 0)
        {
            self.env_humidity_p10 = env_humidity_p10;
        }
        if self.pir_motion != pir_motion {
            self.pir_motion = pir_motion;
        }
        let light = ambient_light.min(1000);
        if self.ambient_light.abs_diff(light) >= 12
            || (light == 0 && self.ambient_light != 0)
            || (light > 0 && self.ambient_light == 0)
        {
            self.ambient_light = light;
        }
        if self.key_left != key_left {
            self.key_left = key_left;
        }
        if self.key_right != key_right {
            self.key_right = key_right;
        }
    }

    fn bump_camera_frame(&mut self) {
        self.camera_frame_seq = self.camera_frame_seq.wrapping_add(1);
    }
}

/// Root host-singleton model for ESP-Mosaico hardware controls and sensors.
///
/// Scripts bind it declaratively via `model!(Mosaico)` in `#[compose]`, `#[preview]`,
/// `#[event]`, `#[system]`, or `#[timer]`.
#[model(export, singleton, namespace = "mosaico")]
pub struct Mosaico {
    pub display: model!(owned MosaicoDisplay),
    pub audio: model!(owned MosaicoAudio),
    pub haptic: model!(owned MosaicoHaptic),
    pub board: model!(owned MosaicoBoard),
    pub power: model!(owned MosaicoPower),
    pub imu: model!(owned MosaicoImu),
    pub compass: model!(owned MosaicoCompass),
    pub mic: model!(owned MosaicoMic),
    pub slots: model!(owned MosaicoSlots),
}

#[model]
impl Mosaico {}

impl Mosaico {
    /// Construct initial root state from a board revision string.
    pub fn new(revision: &str) -> Self {
        Self {
            display: MosaicoDisplay {
                brightness: DEFAULT_BRIGHTNESS,
                awake: true,
            }
            .into(),
            audio: MosaicoAudio {
                volume: DEFAULT_VOLUME,
                muted: false,
            }
            .into(),
            haptic: MosaicoHaptic {
                enabled: true,
                pulse_seq: 0,
                last_pulse_ms: 0,
            }
            .into(),
            board: MosaicoBoard {
                revision: String::from(revision),
                side_clicks: 0,
                led: false,
            }
            .into(),
            power: MosaicoPower {
                percent: 100,
                voltage_mv: 0,
                current_ma: 0,
                charging: false,
                temperature_c10: 0,
                low_battery: false,
                ready: false,
                shutdown_seq: 0,
            }
            .into(),
            imu: MosaicoImu {
                roll_deg: Fixed::ZERO,
                pitch_deg: Fixed::ZERO,
                accel_x_mg: 0,
                accel_y_mg: 0,
                accel_z_mg: 0,
                gyro_x_dps: 0,
                gyro_y_dps: 0,
                gyro_z_dps: 0,
                ready: false,
            }
            .into(),
            compass: MosaicoCompass {
                heading_deg: Fixed::ZERO,
                left_field_ut: 0,
                right_field_ut: 0,
                left_magnet: false,
                right_magnet: false,
                ready: false,
            }
            .into(),
            mic: MosaicoMic {
                listening: false,
                recording: false,
                recorded_ms: 0,
                level: 0,
                spectrum_lo: 0,
                spectrum_hi: 0,
                clear_seq: 0,
                play_seq: 0,
                play_rate: Fixed::ONE,
            }
            .into(),
            slots: MosaicoSlots {
                left_kind: SlotModuleKind::Empty,
                left_id: 0,
                right_kind: SlotModuleKind::Empty,
                right_id: 0,
                joy_x: 0,
                joy_y: 0,
                joy_pressed: false,
                env_temp_c10: 0,
                env_humidity_p10: 0,
                pir_motion: false,
                ambient_light: 0,
                key_left: false,
                key_right: false,
                led_r: 0,
                led_g: 0,
                led_b: 0,
                led_brightness: 128,
                ir_tx_seq: 0,
                ir_last_addr: 0,
                ir_last_cmd: 0,
                camera_active: false,
                camera_flash: false,
                camera_mirror: true,
                camera_frame_seq: 0,
                camera_token: String::from(CAMERA_TEXTURE_TOKEN),
            }
            .into(),
        }
    }
}

/// Internal state tracking the last display `awake` and `power_off` state synced to `App`'s
/// [`PowerLevel`] state machine.
struct MosaicoPowerSync {
    last_awake: bool,
    last_shutdown_seq: u32,
}

/// Reconciles `MosaicoDisplay::awake` and `MosaicoPower::power_off()` writes into `App`'s
/// single [`PowerLevel`] state machine through standard deferred `commands.set_power_level(...)`.
#[mirui::system(order = PreRender)]
fn sync_mosaico_power(
    dev: model!(Mosaico),
    sync: res!(mut MosaicoPowerSync),
    commands: commands!(),
) {
    let shutdown_seq = dev.power().shutdown_seq();
    if shutdown_seq != sync.last_shutdown_seq {
        sync.last_shutdown_seq = shutdown_seq;
        sync.last_awake = false;
        commands.set_power_level(PowerLevel::DeepSleep);
        return;
    }
    let awake = dev.display().awake();
    if awake != sync.last_awake {
        sync.last_awake = awake;
        commands.set_power_level(if awake {
            PowerLevel::Active
        } else {
            PowerLevel::Standby
        });
    }
}

/// Plugin installing the [`Mosaico`] host singleton, syncing its reactive controls
/// to a [`MosaicoBackend`], delegating display sleep/wake and power-off to [`PowerLevel`],
/// triggering declarative [`HapticFeedback`] pulses on pointer press, and providing
/// zero-copy camera frame binding for Tier 3 expansion slots.
///
/// **Inserts**
/// - resource: `HostSingletonModel<Mosaico>`, `MosaicoPowerSync`, `MosaicoCameraFeed`
/// - system:   `sync_mosaico_power` (`PreRender`)
/// - hooks:    `build`, `on_tick`, `on_event`, `on_power_level`
pub struct MosaicoPlugin<B: MosaicoBackend> {
    backend: B,
    handle: Option<MosaicoHandle>,
    last_brightness: u8,
    last_volume: u8,
    last_muted: bool,
    last_pulse_seq: u32,
    last_led: bool,
    last_mic: MicControl,
    last_slots: SlotControl,
}

impl<B: MosaicoBackend> MosaicoPlugin<B> {
    /// Create a plugin backed by `backend`.
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            handle: None,
            last_brightness: DEFAULT_BRIGHTNESS,
            last_volume: DEFAULT_VOLUME,
            last_muted: false,
            last_pulse_seq: 0,
            last_led: false,
            last_mic: MicControl {
                play_rate: Fixed::ONE,
                ..MicControl::default()
            },
            last_slots: SlotControl {
                led_brightness: 128,
                camera_mirror: true,
                ..SlotControl::default()
            },
        }
    }

    /// Wake `app` from `Standby` if `MosaicoDisplay::awake` was set back to `true`
    /// while suspended (for example via a remote Live-Link `SetModelField` edit).
    pub fn sync_wake_if_suspended<S, F>(app: &mut App<S, F>)
    where
        S: Surface,
        F: RendererFactory<S>,
    {
        if app.is_suspended()
            && app
                .singleton_model::<Mosaico>()
                .is_some_and(|dev| dev.display().awake())
        {
            app.wake();
        }
    }

    /// Record a physical side-button short click on `app` and broadcast [`SideButton`]
    /// to every live, visible UI node listening for it.
    pub fn emit_side_button<S, F>(app: &mut App<S, F>) -> usize
    where
        S: Surface,
        F: RendererFactory<S>,
    {
        let clicks = app
            .singleton_model::<Mosaico>()
            .map(|dev| {
                let board = dev.board();
                board.record_side_click();
                board.side_clicks()
            })
            .unwrap_or(1);
        app.broadcast_entity_event(SideButton { clicks })
    }

    /// Broadcast a [`Shake`] event to visible UI listeners.
    pub fn emit_shake<S, F>(app: &mut App<S, F>, intensity: u16) -> usize
    where
        S: Surface,
        F: RendererFactory<S>,
    {
        app.broadcast_entity_event(Shake { intensity })
    }

    /// Broadcast a [`Knock`] event to visible UI listeners.
    pub fn emit_knock<S, F>(app: &mut App<S, F>, axis: u8, intensity: u16) -> usize
    where
        S: Surface,
        F: RendererFactory<S>,
    {
        app.broadcast_entity_event(Knock { axis, intensity })
    }

    /// Apply a hardware telemetry snapshot into [`Mosaico`] with strict dead-band filtering
    /// (zero dirty frames during idle jitter) and broadcast transition events
    /// ([`PowerAlert`], [`MagnetChanged`], [`SlotChanged`]).
    pub fn ingest_telemetry<S, F>(app: &mut App<S, F>, sample: &MosaicoTelemetry)
    where
        S: Surface,
        F: RendererFactory<S>,
    {
        let Some(dev) = app.singleton_model::<Mosaico>() else {
            return;
        };

        let power_alert = if sample.battery_valid {
            let pwr = dev.power();
            let was_ready = pwr.ready();
            let prev_low = pwr.low_battery();
            let prev_charging = pwr.charging();
            pwr.sync_from_sample(
                sample.battery_percent,
                sample.battery_voltage_mv,
                sample.battery_current_ma,
                sample.battery_charging,
                sample.battery_temp_c10,
            );
            let now_low = pwr.low_battery();
            let now_charging = pwr.charging();
            was_ready && ((now_low && !prev_low) || (now_charging != prev_charging))
        } else {
            false
        };

        dev.imu().sync_from_sample(
            sample.imu_ready,
            sample.roll_deg,
            sample.pitch_deg,
            sample.accel_x_mg,
            sample.accel_y_mg,
            sample.accel_z_mg,
            sample.gyro_x_dps,
            sample.gyro_y_dps,
            sample.gyro_z_dps,
        );

        let (left_mag_changed, right_mag_changed) = {
            let compass = dev.compass();
            let was_ready = compass.ready();
            let prev_l = compass.left_magnet();
            let prev_r = compass.right_magnet();
            compass.sync_from_sample(
                sample.compass_ready,
                sample.heading_deg,
                sample.left_field_ut,
                sample.right_field_ut,
                sample.left_magnet,
                sample.right_magnet,
            );
            (
                was_ready && sample.compass_ready && prev_l != sample.left_magnet,
                was_ready && sample.compass_ready && prev_r != sample.right_magnet,
            )
        };

        dev.mic().sync_from_sample(
            sample.mic_level,
            sample.mic_spectrum_packed,
            sample.mic_recorded_ms,
        );

        let (left_slot_changed, right_slot_changed) = {
            let slots = dev.slots();
            let prev_lk = slots.left_kind();
            let prev_li = slots.left_id();
            let prev_rk = slots.right_kind();
            let prev_ri = slots.right_id();
            slots.sync_from_sample(
                sample.left_slot_kind,
                sample.left_slot_id,
                sample.right_slot_kind,
                sample.right_slot_id,
                sample.joy_x,
                sample.joy_y,
                sample.joy_pressed,
                sample.env_temp_c10,
                sample.env_humidity_p10,
                sample.pir_motion,
                sample.ambient_light,
                sample.key_left,
                sample.key_right,
            );
            (
                prev_lk != sample.left_slot_kind || prev_li != sample.left_slot_id,
                prev_rk != sample.right_slot_kind || prev_ri != sample.right_slot_id,
            )
        };

        if power_alert {
            app.broadcast_entity_event(PowerAlert {
                percent: sample.battery_percent.min(100),
                charging: sample.battery_charging,
            });
        }
        if left_mag_changed {
            app.broadcast_entity_event(MagnetChanged {
                side: SlotSide::Left,
                present: sample.left_magnet,
                field_ut: sample.left_field_ut,
            });
        }
        if right_mag_changed {
            app.broadcast_entity_event(MagnetChanged {
                side: SlotSide::Right,
                present: sample.right_magnet,
                field_ut: sample.right_field_ut,
            });
        }
        if left_slot_changed {
            app.broadcast_entity_event(SlotChanged {
                side: SlotSide::Left,
                kind: sample.left_slot_kind,
                module_id: sample.left_slot_id,
            });
        }
        if right_slot_changed {
            app.broadcast_entity_event(SlotChanged {
                side: SlotSide::Right,
                kind: sample.right_slot_kind,
                module_id: sample.right_slot_id,
            });
        }
    }

    /// Dispatch a Tier 3 2x10P expansion-slot input directly into standard `mirui`
    /// `InputEvent::Rotary` / `InputEvent::Key` events, or publish a zero-copy camera
    /// `Handle<Texture<'static>>` frame into [`MosaicoCameraFeed`] and [`CAMERA_TEXTURE_TOKEN`].
    pub fn dispatch_slot_input<S, F>(app: &mut App<S, F>, input: MosaicoSlotInput)
    where
        S: Surface,
        F: RendererFactory<S>,
    {
        match input {
            MosaicoSlotInput::Rotary { id, delta } => {
                if delta != 0 {
                    app.send_input(InputEvent::Rotary { id, delta });
                }
            }
            MosaicoSlotInput::Key { key, pressed } => {
                app.send_input(InputEvent::Key {
                    code: key as u32,
                    physical: Some(key),
                    pressed,
                    modifiers: None,
                    repeat: Some(false),
                });
            }
            MosaicoSlotInput::CameraFrame(handle) => {
                Self::publish_camera_frame(app, handle);
            }
        }
    }

    /// Publish a zero-copy camera frame `Handle<Texture<'static>>` for both native
    /// `MosaicoCameraFeed` readers and VM `Image (src: dev.slots().camera_token())` widgets.
    ///
    /// Binds `ImageSource::Handle(handle.clone())` directly onto matching `Image` widgets
    /// with zero pixel copies, and keeps late-mounted or reactively refreshed `Image`
    /// widgets synchronized automatically on `on_tick`.
    pub fn publish_camera_frame<S, F>(app: &mut App<S, F>, handle: Handle<Texture<'static>>)
    where
        S: Surface,
        F: RendererFactory<S>,
    {
        if let Some(dev) = app.singleton_model::<Mosaico>() {
            dev.slots().bump_camera_frame();
        }
        if let Some(feed) = app.world.resource_mut::<MosaicoCameraFeed>() {
            feed.latest = Some(handle);
        }
        Self::sync_camera_images(&mut app.world);
    }

    fn sync_camera_images(world: &mut World) {
        let (latest, mut to_update) = match world.resource_mut::<MosaicoCameraFeed>() {
            Some(feed) => {
                let latest = feed.latest.clone();
                let mut scratch = core::mem::take(&mut feed.scratch);
                scratch.clear();
                (latest, scratch)
            }
            None => (None, Vec::new()),
        };
        match latest {
            Some(handle) => {
                world.for_each_stable::<Image>(|w, entity| {
                    let is_bound = w.get::<MosaicoCameraBound>(entity).is_some();
                    let needs_bind = match w.get::<Image>(entity).map(|img| &img.src) {
                        Some(ImageSource::Texture(token)) => token.as_ref() == CAMERA_TEXTURE_TOKEN,
                        Some(ImageSource::Handle(cur)) => is_bound && !cur.ptr_eq(&handle),
                        _ => false,
                    };
                    if needs_bind {
                        to_update.push(entity);
                    }
                });
                for &entity in &to_update {
                    if let Some(img) = world.get_mut::<Image>(entity) {
                        img.src = ImageSource::Handle(handle.clone());
                    }
                    if world.get::<MosaicoCameraBound>(entity).is_none() {
                        world.insert(entity, MosaicoCameraBound);
                    }
                    world.mark_subtree_dirty(entity);
                }
            }
            None => {
                world.for_each_stable::<MosaicoCameraBound>(|_w, entity| {
                    to_update.push(entity);
                });
                for &entity in &to_update {
                    if let Some(img) = world.get_mut::<Image>(entity) {
                        img.src = ImageSource::Texture(Cow::Borrowed(CAMERA_TEXTURE_TOKEN));
                    }
                    world.remove::<MosaicoCameraBound>(entity);
                    world.mark_subtree_dirty(entity);
                }
            }
        }
        to_update.clear();
        if let Some(feed) = world.resource_mut::<MosaicoCameraFeed>() {
            feed.scratch = to_update;
        }
    }

    fn sync_backend(&mut self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let display = handle.display();
        let brightness = display.brightness().max(MIN_BRIGHTNESS);
        if brightness != self.last_brightness {
            self.last_brightness = brightness;
            self.backend.set_brightness(brightness);
        }

        let audio = handle.audio();
        let volume = audio.volume().min(100);
        if volume != self.last_volume {
            self.last_volume = volume;
            self.backend.set_volume(volume);
        }
        let muted = audio.muted();
        if muted != self.last_muted {
            self.last_muted = muted;
            self.backend.set_muted(muted);
        }

        let haptic = handle.haptic();
        let seq = haptic.pulse_seq();
        if seq != self.last_pulse_seq {
            self.last_pulse_seq = seq;
            if haptic.enabled() {
                let ms = haptic.last_pulse_ms().min(MAX_HAPTIC_MS);
                if ms > 0 {
                    self.backend.haptic_pulse(ms);
                }
            }
        }

        let led = handle.board().led();
        if led != self.last_led {
            self.last_led = led;
            self.backend.set_led(led);
        }

        let mic = handle.mic();
        let mic_ctl = MicControl {
            listening: mic.listening(),
            recording: mic.recording(),
            clear_seq: mic.clear_seq(),
            play_seq: mic.play_seq(),
            play_rate: mic.play_rate(),
        };
        if mic_ctl != self.last_mic {
            self.last_mic = mic_ctl;
            self.backend.sync_mic(mic_ctl);
        }

        let slots = handle.slots();
        let slot_ctl = SlotControl {
            led_r: slots.led_r(),
            led_g: slots.led_g(),
            led_b: slots.led_b(),
            led_brightness: slots.led_brightness(),
            camera_active: slots.camera_active(),
            camera_flash: slots.camera_flash(),
            camera_mirror: slots.camera_mirror(),
            ir_tx_seq: slots.ir_tx_seq(),
            ir_addr: slots.ir_last_addr(),
            ir_cmd: slots.ir_last_cmd(),
        };
        if slot_ctl != self.last_slots {
            self.last_slots = slot_ctl;
            self.backend.sync_slots(slot_ctl);
        }
    }

    fn find_haptic_feedback(world: &World, start: Entity) -> Option<HapticFeedback> {
        let mut cur = start;
        for _ in 0..256 {
            if let Some(&fb) = world.get::<HapticFeedback>(cur) {
                return Some(fb);
            }
            let Some(parent) = world.get::<Parent>(cur) else {
                break;
            };
            cur = parent.0;
        }
        None
    }
}

impl<B: MosaicoBackend> Plugin for MosaicoPlugin<B> {
    fn build(&mut self, app: &mut PluginContext<'_>) {
        let rev = self.backend.board_revision();
        let handle = if let Some(existing) = app.singleton_model::<Mosaico>() {
            existing
        } else {
            app.add_model(Mosaico::new(rev)).finish()
        };
        self.last_brightness = handle.display().brightness().max(MIN_BRIGHTNESS);
        let initial_awake = handle.display().awake();
        let initial_shutdown_seq = handle.power().shutdown_seq();
        self.last_volume = handle.audio().volume().min(100);
        self.last_muted = handle.audio().muted();
        self.last_pulse_seq = handle.haptic().pulse_seq();
        self.last_led = handle.board().led();
        self.last_mic = MicControl {
            listening: handle.mic().listening(),
            recording: handle.mic().recording(),
            clear_seq: handle.mic().clear_seq(),
            play_seq: handle.mic().play_seq(),
            play_rate: handle.mic().play_rate(),
        };
        self.last_slots = SlotControl {
            led_r: handle.slots().led_r(),
            led_g: handle.slots().led_g(),
            led_b: handle.slots().led_b(),
            led_brightness: handle.slots().led_brightness(),
            camera_active: handle.slots().camera_active(),
            camera_flash: handle.slots().camera_flash(),
            camera_mirror: handle.slots().camera_mirror(),
            ir_tx_seq: handle.slots().ir_tx_seq(),
            ir_addr: handle.slots().ir_last_addr(),
            ir_cmd: handle.slots().ir_last_cmd(),
        };
        self.backend.set_brightness(self.last_brightness);
        self.backend.set_volume(self.last_volume);
        self.backend.set_muted(self.last_muted);
        self.backend.set_led(self.last_led);
        self.backend.sync_mic(self.last_mic);
        self.backend.sync_slots(self.last_slots);
        app.add_resource(MosaicoPowerSync {
            last_awake: initial_awake,
            last_shutdown_seq: initial_shutdown_seq,
        });
        app.add_resource(MosaicoCameraFeed::new());
        app.add_system(sync_mosaico_power::system(handle.clone()));
        self.handle = Some(handle);
    }

    fn on_tick(&mut self, world: &mut World) {
        let was_camera_active = self.last_slots.camera_active;
        self.sync_backend();
        if was_camera_active && !self.last_slots.camera_active {
            if let Some(feed) = world.resource_mut::<MosaicoCameraFeed>() {
                feed.latest = None;
            }
            Self::sync_camera_images(world);
        } else if world
            .resource::<MosaicoCameraFeed>()
            .is_some_and(|feed| feed.latest.is_some())
        {
            Self::sync_camera_images(world);
        }
    }

    fn on_power_level(&mut self, world: &mut World, _old: PowerLevel, new: PowerLevel) {
        let awake = !new.is_suspended();
        if let Some(sync) = world.resource_mut::<MosaicoPowerSync>() {
            sync.last_awake = awake;
        }
        if let Some(handle) = self.handle.as_ref() {
            handle.display().sync_awake(awake);
        }
        if new == PowerLevel::DeepSleep {
            self.backend.request_power_off();
        }
    }

    fn on_event(&mut self, world: &mut World, event: &InputEvent) -> bool {
        let InputEvent::PointerDown {
            x,
            y,
            button: PointerButton::Primary,
            ..
        } = *event
        else {
            return false;
        };
        let Some(handle) = self.handle.as_ref() else {
            return false;
        };
        if !handle.haptic().enabled() {
            return false;
        }
        let Some(root) = world.resource::<WidgetRoot>().map(|r| r.0) else {
            return false;
        };
        let Some((width, height)) = world
            .resource::<DisplayInfo>()
            .map(|info| (info.width, info.height))
        else {
            return false;
        };
        if let Some(hit) = hit_test(world, root, x, y, width, height)
            && let Some(fb) = Self::find_haptic_feedback(world, hit)
        {
            self.backend.haptic_pulse(fb.duration_ms());
        }
        false
    }
}

/// Native API description and VM thunks for dynamic `.mirx` modules targeting ESP-Mosaico.
mod native_api {
    mirui::native_manifest! {
        pub MosaicoApi;
        namespace = "mosaico";
        version = 1;
        types: [
            crate::HapticFeedback,
            crate::SlotSide,
            crate::SlotModuleKind,
            crate::SideButton,
            crate::Shake,
            crate::Knock,
            crate::MagnetChanged,
            crate::SlotChanged,
            crate::PowerAlert,
        ];
        impls: [
            crate::HapticFeedback,
        ];
        components: [
            crate::HapticFeedback,
        ];
        events: [
            crate::SideButton,
            crate::Shake,
            crate::Knock,
            crate::MagnetChanged,
            crate::SlotChanged,
            crate::PowerAlert,
        ];
        models: [
            crate::MosaicoDisplay,
            crate::MosaicoAudio,
            crate::MosaicoHaptic,
            crate::MosaicoBoard,
            crate::MosaicoPower,
            crate::MosaicoImu,
            crate::MosaicoCompass,
            crate::MosaicoMic,
            crate::MosaicoSlots,
            crate::Mosaico,
        ];
    }
}

pub use native_api::MosaicoApi;
