//! Hardware-agnostic `mirui` extension crate for ESP-Mosaico boards.
//!
//! Pure `#![no_std]` + `alloc` with zero `esp-hal` dependency:
//! - Exposes a single nested host singleton model [`Mosaico`] (`display()`, `audio()`,
//!   `haptic()`, `board()`) registered automatically by [`MosaicoPlugin`].
//! - Delegates display sleep / wake cleanly to `mirui`'s system [`PowerLevel`] so
//!   there is only one sleep state machine across core `App`, `PersistencePlugin`,
//!   Studio previews, and hardware drivers.
//! - Exposes declarative [`HapticFeedback`] ECS component (`[HapticFeedback::Click]`)
//!   and standard [`SideButton`] entity notification event (`on SideButton(...)`).
//! - Exports [`MosaicoApi`] (`namespace = "mosaico"`) for `VmRuntime` and
//!   `LiveHost::export_api::<MosaicoApi>()`, enabling zero-special-casing Studio
//!   auto-discovery and offline `.mrapi` authoring.
#![no_std]

extern crate alloc;

use alloc::string::String;

use mirui::app::plugin::{Plugin, PluginContext};
use mirui::app::power::PowerLevel;
use mirui::app::{App, RendererFactory};
use mirui::ecs::{Entity, World};
use mirui::input::event::contract::{EntityNotification, EntitySource, Event};
use mirui::input::event::hit_test::hit_test;
use mirui::prelude::*;
use mirui::surface::{DisplayInfo, InputEvent, PointerButton, Surface};
use mirui::ui::{Parent, WidgetRoot};

/// Default hardware display brightness (`0..=255`).
pub const DEFAULT_BRIGHTNESS: u8 = 255;
/// Minimum non-black display brightness when active (`0..=255`).
pub const MIN_BRIGHTNESS: u8 = 12;
/// Default calibrated hardware speaker volume (`0..=100`).
pub const DEFAULT_VOLUME: u8 = 80;
/// Maximum single haptic pulse duration in milliseconds.
pub const MAX_HAPTIC_MS: u16 = 500;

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

/// Static board identity and side-button telemetry bound under `Mosaico::board()`.
#[model(export, namespace = "mosaico")]
pub struct MosaicoBoard {
    /// Hardware board revision label (e.g. `"v1.0"`, `"v1.2"`, or `"sim"`).
    #[observe]
    pub revision: String,
    /// Cumulative count of side-button short clicks since boot.
    #[observe]
    pub side_clicks: u32,
}

#[model]
impl MosaicoBoard {
    fn record_side_click(&mut self) {
        self.side_clicks = self.side_clicks.wrapping_add(1);
    }
}

/// Root host-singleton model for ESP-Mosaico hardware controls.
///
/// Scripts bind it declaratively via `model!(Mosaico)` in `#[compose]`, `#[preview]`,
/// `#[event]`, `#[system]`, or `#[timer]`.
#[model(export, singleton, namespace = "mosaico")]
pub struct Mosaico {
    pub display: model!(owned MosaicoDisplay),
    pub audio: model!(owned MosaicoAudio),
    pub haptic: model!(owned MosaicoHaptic),
    pub board: model!(owned MosaicoBoard),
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
            }
            .into(),
        }
    }
}

/// Internal state tracking the last display `awake` state synced to `App`'s
/// [`PowerLevel`] state machine.
struct MosaicoPowerSync {
    last_awake: bool,
}

/// Reconciles `MosaicoDisplay::awake` writes into `App`'s single [`PowerLevel`]
/// state machine through standard deferred `commands.set_power_level(...)`.
#[mirui::system(order = PreRender)]
fn sync_mosaico_power(
    dev: model!(Mosaico),
    sync: res!(mut MosaicoPowerSync),
    commands: commands!(),
) {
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
/// to a [`MosaicoBackend`], delegating display sleep/wake to [`PowerLevel`], and
/// triggering declarative [`HapticFeedback`] pulses on pointer press.
///
/// **Inserts**
/// - resource: `HostSingletonModel<Mosaico>`, `MosaicoPowerSync`
/// - system:   `sync_mosaico_power` (`PreRender`)
/// - hooks:    `build`, `on_tick`, `on_event`, `on_power_level`
pub struct MosaicoPlugin<B: MosaicoBackend> {
    backend: B,
    handle: Option<MosaicoHandle>,
    last_brightness: u8,
    last_volume: u8,
    last_muted: bool,
    last_pulse_seq: u32,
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
        self.last_volume = handle.audio().volume().min(100);
        self.last_muted = handle.audio().muted();
        self.last_pulse_seq = handle.haptic().pulse_seq();
        self.backend.set_brightness(self.last_brightness);
        self.backend.set_volume(self.last_volume);
        self.backend.set_muted(self.last_muted);
        app.add_resource(MosaicoPowerSync {
            last_awake: initial_awake,
        });
        app.add_system(sync_mosaico_power::system(handle.clone()));
        self.handle = Some(handle);
    }

    fn on_tick(&mut self, _world: &mut World) {
        self.sync_backend();
    }

    fn on_power_level(&mut self, world: &mut World, _old: PowerLevel, new: PowerLevel) {
        let awake = !new.is_suspended();
        if let Some(sync) = world.resource_mut::<MosaicoPowerSync>() {
            sync.last_awake = awake;
        }
        if let Some(handle) = self.handle.as_ref() {
            handle.display().sync_awake(awake);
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
            crate::SideButton,
        ];
        impls: [
            crate::HapticFeedback,
        ];
        components: [
            crate::HapticFeedback,
        ];
        events: [
            crate::SideButton,
        ];
        models: [
            crate::MosaicoDisplay,
            crate::MosaicoAudio,
            crate::MosaicoHaptic,
            crate::MosaicoBoard,
            crate::Mosaico,
        ];
    }
}

pub use native_api::MosaicoApi;
