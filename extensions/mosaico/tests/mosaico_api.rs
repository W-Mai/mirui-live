use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use mirui::api::{ApiCatalog, Caps, NativeApi};
use mirui::app::App;
use mirui::app::power::{PowerLevel, PowerPolicy};
use mirui::core::cache::Handle;
use mirui::input::event::input::{Key, PhysicalKey, Rotary};
use mirui::prelude::*;
use mirui::render::texture::{ColorFormat, Texture};
use mirui::surface::{InputEvent, PointerButton, PointerKind};
use mirui::ui::{
    Children, ComputedRect,
    widgets::{Image, ImageSource, Text},
};
use mirui_live::device::LiveHost;
use mirui_live::host::HostClient;
use mirui_live::manifest::DeviceManifest;
use mirui_live::wire::{API_FLAG_HAS_DESC, LinkError, LiveLink};
use mirui_mosaico::{
    CAMERA_TEXTURE_TOKEN, HapticFeedback, Knock, MagnetChanged, MicControl, Mosaico, MosaicoApi,
    MosaicoBackend, MosaicoCameraFeed, MosaicoPlugin, MosaicoSlotInput, MosaicoTelemetry,
    PowerAlert, Shake, SideButton, SlotChanged, SlotControl, SlotModuleKind, SlotSide,
};
use mirui_schema::api::wire::{DecodeLimits, decode_checked, encode};
use mirui_schema::api::{CallableRef, FieldFlags, ModelFlags};
use mirvm::native::{NativeCx, NativeDependency, NativeImport};
use mirvm::{Val, VmRuntime};

#[derive(Clone, Default)]
struct RecordingBackend {
    events: Rc<RefCell<Vec<String>>>,
}

impl RecordingBackend {
    fn events(&self) -> Vec<String> {
        self.events.borrow().clone()
    }
    fn clear(&self) {
        self.events.borrow_mut().clear();
    }
}

impl MosaicoBackend for RecordingBackend {
    fn board_revision(&self) -> &'static str {
        "v1.2"
    }
    fn set_brightness(&mut self, brightness: u8) {
        self.events.borrow_mut().push(format!("br:{brightness}"));
    }
    fn set_volume(&mut self, volume: u8) {
        self.events.borrow_mut().push(format!("vol:{volume}"));
    }
    fn set_muted(&mut self, muted: bool) {
        self.events.borrow_mut().push(format!("mute:{muted}"));
    }
    fn haptic_pulse(&mut self, duration_ms: u16) {
        self.events.borrow_mut().push(format!("hap:{duration_ms}"));
    }
}

fn collect_texts(world: &mirui::ecs::World, root: Entity) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(e) = stack.pop() {
        if let Some(t) = world.get::<Text>(e) {
            out.push(t.resolve(None).into_owned());
        }
        if let Some(c) = world.get::<Children>(e) {
            for &child in c.0.iter().rev() {
                stack.push(child);
            }
        }
    }
    out
}

#[mirui::event]
fn on_boost(dev: model!(Mosaico)) {
    dev.display().set_brightness(180);
    dev.audio().set_volume(95);
    dev.audio().toggle_muted();
    dev.haptic().confirm();
}

#[mirui::event]
fn on_sleep(dev: model!(Mosaico)) {
    dev.display().sleep();
}

#[mirui::event]
fn on_side(ev: event!(SideButton), dev: model!(Mosaico)) {
    dev.display().set_brightness(240);
    dev.haptic().warning();
    let _ = ev.clicks;
}

#[mirui::compose]
fn mosaico_screen(dev: model!(Mosaico)) -> Entity {
    ui! {
        Column (width: Dimension::FULL, height: Dimension::FULL, gap: 4) {
            Text (text: $ format!(
                "rev={} br={} awake={} vol={} muted={} clicks={}",
                dev.board().revision(),
                dev.display().brightness(),
                dev.display().awake(),
                dev.audio().volume(),
                dev.audio().muted(),
                dev.board().side_clicks()
            ))
            Button (id: "boost", width: 80, height: 32, "Boost")
                [HapticFeedback::Click]
                on Tap(on_boost::callback(dev))
            Button (id: "sleep", width: 80, height: 32, "Sleep")
                [HapticFeedback::Tick]
                on Tap(on_sleep::callback(dev))
            View (id: "hidden") [mirui::ui::Hidden]
                on SideButton::EVENT(on_side::callback(dev))
        } on SideButton::EVENT(on_side::callback(dev))
    }
}

#[test]
fn mosaico_mrapi_wire_encodes_decodes_checked_and_preserves_singleton_and_owned_child_flags() {
    let desc = MosaicoApi::description();
    assert_eq!(desc.namespace, "mosaico");
    assert_eq!(desc.version, 1);

    let root = desc
        .models
        .iter()
        .find(|m| m.name == "Mosaico")
        .expect("Mosaico root model");
    assert!(root.flags.contains(ModelFlags::HOST_SINGLETON));
    for child in [
        "display", "audio", "haptic", "board", "power", "imu", "compass", "mic", "slots",
    ] {
        let f = root
            .fields
            .iter()
            .find(|f| f.name == child)
            .unwrap_or_else(|| panic!("missing owned child field {child}"));
        assert!(f.flags.contains(FieldFlags::OWNED_CHILD));
    }
    for ev_name in [
        "SideButton",
        "Shake",
        "Knock",
        "MagnetChanged",
        "SlotChanged",
        "PowerAlert",
    ] {
        assert!(
            desc.events.iter().any(|e| e.name == ev_name),
            "missing exported event {ev_name}"
        );
    }

    let wire = encode(desc);
    let decoded = decode_checked(&wire, DecodeLimits::default()).expect("decode_checked .mrapi");
    assert_eq!(decoded.namespace, desc.namespace);
    assert_eq!(decoded.version, desc.version);
    assert_eq!(decoded.fingerprint, desc.fingerprint);
    assert_eq!(decoded.models.len(), desc.models.len());
    assert_eq!(decoded.components.len(), desc.components.len());
    assert_eq!(decoded.events.len(), desc.events.len());
}

#[test]
fn mosaico_plugin_syncs_backend_power_level_haptic_feedback_and_side_button() {
    let backend = RecordingBackend::default();
    let mut app = App::headless(240, 240);
    app.set_power_policy(
        PowerPolicy::manual()
            .wake_on_input(true)
            .absorb_wake_tap(true),
    );
    app.add_plugin(MosaicoPlugin::new(backend.clone()));

    let dev = app.singleton_model::<Mosaico>().expect("Mosaico singleton");
    let root = app.spawn_root().id();
    app.compose(root, mosaico_screen(dev.clone()));
    app.step();
    app.render().unwrap();

    // Initial build synced defaults once, zero duplicate writes on idle ticks.
    assert_eq!(backend.events(), vec!["br:255", "vol:80", "mute:false"]);
    backend.clear();
    app.step();
    assert!(
        backend.events().is_empty(),
        "idle step must not rewrite hardware"
    );

    let texts0 = collect_texts(&app.world, root);
    assert!(
        texts0
            .iter()
            .any(|t| t == "rev=v1.2 br=255 awake=true vol=80 muted=false clicks=0"),
        "{texts0:?}"
    );

    // 1. Tap Boost button -> [HapticFeedback::Click] fires on PointerDown, Tap updates Mosaico -> backend syncs!
    let boost = app.world.find_by_id("boost").unwrap();
    let r = app.world.get::<ComputedRect>(boost).unwrap().0;
    let cx = r.x + r.w / Fixed::from_int(2);
    let cy = r.y + r.h / Fixed::from_int(2);
    app.send_input(InputEvent::PointerDown {
        kind: PointerKind::Touch,
        id: 0,
        x: cx,
        y: cy,
        button: PointerButton::Primary,
    });
    assert_eq!(backend.events(), vec!["hap:12"]);
    app.send_input(InputEvent::PointerUp {
        kind: PointerKind::Touch,
        id: 0,
        x: cx,
        y: cy,
        button: PointerButton::Primary,
    });
    app.step();
    assert_eq!(
        backend.events(),
        vec!["hap:12", "br:180", "vol:95", "mute:true", "hap:24"]
    );
    backend.clear();

    let texts1 = collect_texts(&app.world, root);
    assert!(
        texts1
            .iter()
            .any(|t| t == "rev=v1.2 br=180 awake=true vol=95 muted=true clicks=0"),
        "{texts1:?}"
    );

    // 2. Tap Sleep button -> [HapticFeedback::Tick] + delegates display.sleep() to PowerLevel::Standby!
    let sleep_btn = app.world.find_by_id("sleep").unwrap();
    let sr = app.world.get::<ComputedRect>(sleep_btn).unwrap().0;
    let sx = sr.x + sr.w / Fixed::from_int(2);
    let sy = sr.y + sr.h / Fixed::from_int(2);
    app.send_input(InputEvent::PointerDown {
        kind: PointerKind::Touch,
        id: 0,
        x: sx,
        y: sy,
        button: PointerButton::Primary,
    });
    app.send_input(InputEvent::PointerUp {
        kind: PointerKind::Touch,
        id: 0,
        x: sx,
        y: sy,
        button: PointerButton::Primary,
    });
    app.step();
    assert_eq!(app.power_level(), PowerLevel::Standby);
    assert!(!dev.display().awake());
    assert_eq!(backend.events(), vec!["hap:8"]);
    backend.clear();

    // 3. Absorbed wake tap on Boost while Standby wakes App WITHOUT triggering [HapticFeedback] or Tap!
    app.send_input(InputEvent::PointerDown {
        kind: PointerKind::Touch,
        id: 0,
        x: cx,
        y: cy,
        button: PointerButton::Primary,
    });
    app.send_input(InputEvent::PointerUp {
        kind: PointerKind::Touch,
        id: 0,
        x: cx,
        y: cy,
        button: PointerButton::Primary,
    });
    assert_eq!(app.power_level(), PowerLevel::Active);
    assert!(dev.display().awake());
    assert!(
        backend.events().is_empty(),
        "absorbed wake tap must not trigger button haptic or tap: {:?}",
        backend.events()
    );

    // 4. SideButton short click broadcasts ONLY to visible listener (hidden View skipped),
    // increments side_clicks, sets brightness 240 + warning haptic!
    let delivered = MosaicoPlugin::<RecordingBackend>::emit_side_button(&mut app);
    assert_eq!(delivered, 1);
    app.step();
    assert_eq!(backend.events(), vec!["br:240", "hap:45"]);
    let texts2 = collect_texts(&app.world, root);
    assert!(
        texts2
            .iter()
            .any(|t| t == "rev=v1.2 br=240 awake=true vol=95 muted=true clicks=1"),
        "{texts2:?}"
    );

    // 5. Disabling haptics silences both declarative [HapticFeedback] and imperative pulses.
    backend.clear();
    dev.haptic().set_enabled(false);
    dev.haptic().confirm();
    app.send_input(InputEvent::PointerDown {
        kind: PointerKind::Touch,
        id: 0,
        x: sx,
        y: sy,
        button: PointerButton::Primary,
    });
    app.step();
    assert!(backend.events().is_empty(), "{:?}", backend.events());
}

struct TestHandles(Vec<Option<Rc<dyn std::any::Any>>>);

impl mirvm::native::NativeHandles for TestHandles {
    fn put(&mut self, value: Rc<dyn std::any::Any>) -> Result<Val, mirvm::native::Trap> {
        let id = self.0.len() as u32;
        self.0.push(Some(value));
        Ok(Val::u32(id))
    }

    fn get(&self, slot: Val) -> Result<&(dyn std::any::Any + 'static), mirvm::native::Trap> {
        let idx = slot
            .as_u32()
            .map_err(|_| mirvm::native::Trap::InvalidHandle)? as usize;
        self.0
            .get(idx)
            .and_then(|s| s.as_deref())
            .ok_or(mirvm::native::Trap::InvalidHandle)
    }

    fn get_mut(
        &mut self,
        slot: Val,
    ) -> Result<&mut (dyn std::any::Any + 'static), mirvm::native::Trap> {
        let idx = slot
            .as_u32()
            .map_err(|_| mirvm::native::Trap::InvalidHandle)? as usize;
        let entry = self
            .0
            .get_mut(idx)
            .and_then(Option::as_mut)
            .ok_or(mirvm::native::Trap::InvalidHandle)?;
        Rc::get_mut(entry).ok_or(mirvm::native::Trap::InvalidHandle)
    }

    fn share(&self, slot: Val) -> Result<Rc<dyn std::any::Any>, mirvm::native::Trap> {
        let idx = slot
            .as_u32()
            .map_err(|_| mirvm::native::Trap::InvalidHandle)? as usize;
        self.0
            .get(idx)
            .and_then(|s| s.as_ref())
            .cloned()
            .ok_or(mirvm::native::Trap::InvalidHandle)
    }

    fn take(&mut self, slot: Val) -> Result<Rc<dyn std::any::Any>, mirvm::native::Trap> {
        let idx = slot
            .as_u32()
            .map_err(|_| mirvm::native::Trap::InvalidHandle)? as usize;
        self.0
            .get_mut(idx)
            .and_then(Option::take)
            .ok_or(mirvm::native::Trap::InvalidHandle)
    }
}

#[test]
fn mosaico_vm_native_thunks_resolve_singleton_mutate_nested_models_and_sync_hardware() {
    let backend = RecordingBackend::default();
    let mut app = App::headless(240, 240);
    app.add_plugin(MosaicoPlugin::new(backend.clone()));
    app.step();
    backend.clear();

    let vm = VmRuntime::new()
        .with_native_api::<MosaicoApi>()
        .expect("register MosaicoApi");
    let reg = vm.registry.natives();
    let desc = MosaicoApi::description();
    let dep = NativeDependency {
        namespace: desc.namespace,
        version: desc.version,
        fingerprint: desc.fingerprint,
    };
    let link_one = |local_id: u16| -> u32 {
        reg.link(
            &[dep],
            &[NativeImport {
                dependency: 0,
                local_id,
            }],
        )
        .unwrap()[0]
    };

    let singleton_idx = link_one(
        reg.find_model_singleton("mosaico", "Mosaico")
            .unwrap()
            .id
            .unwrap(),
    );
    let audio_getter_idx = link_one(
        reg.find_callable(
            "mosaico",
            &mut |c| matches!(c, CallableRef::ModelGet { model, field } if model.name == "Mosaico" && field.name == "audio"),
        )
        .unwrap()
        .id
        .unwrap(),
    );
    let set_vol_idx = link_one(
        reg.find_callable(
            "mosaico",
            &mut |c| matches!(c, CallableRef::ModelMethod { model, item } if model.name == "MosaicoAudio" && item.name == "set_volume"),
        )
        .unwrap()
        .id
        .unwrap(),
    );
    let get_vol_idx = link_one(
        reg.find_callable(
            "mosaico",
            &mut |c| matches!(c, CallableRef::ModelGet { model, field } if model.name == "MosaicoAudio" && field.name == "volume"),
        )
        .unwrap()
        .id
        .unwrap(),
    );

    let mut handles = TestHandles(Vec::new());
    let all = Caps::READ_WORLD.union(Caps::WRITE_WORLD);
    let mut root_out = [Val::UNIT];
    let mut audio_out = [Val::UNIT];
    let mut vol_out = [Val::UNIT];
    {
        let mut cx = NativeCx::new(&mut app.world, all).with_handles(&mut handles);
        reg.call(singleton_idx, &mut cx, &[], &mut root_out)
            .unwrap();
        reg.call(audio_getter_idx, &mut cx, &root_out, &mut audio_out)
            .unwrap();
        reg.call(set_vol_idx, &mut cx, &[audio_out[0], Val::u32(64)], &mut [])
            .unwrap();
        reg.call(get_vol_idx, &mut cx, &audio_out, &mut vol_out)
            .unwrap();
    }
    assert_eq!(vol_out[0].as_u32(), Ok(64));
    app.step();
    assert_eq!(backend.events(), vec!["vol:64"]);
}

#[derive(Clone, Default)]
struct PipeSide {
    tx: Rc<RefCell<VecDeque<Vec<u8>>>>,
    rx: Rc<RefCell<VecDeque<Vec<u8>>>>,
}

impl LiveLink for PipeSide {
    type Error = ();
    fn poll_frame<'a>(&mut self, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>, LinkError<()>> {
        let Some(frame) = self.rx.borrow_mut().pop_front() else {
            return Ok(None);
        };
        buf[..frame.len()].copy_from_slice(&frame);
        Ok(Some(&buf[..frame.len()]))
    }
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), LinkError<()>> {
        self.tx.borrow_mut().push_back(frame.to_vec());
        Ok(())
    }
    fn max_frame_bytes(&self) -> usize {
        300
    }
}

#[test]
fn live_host_exports_mosaico_api_with_has_desc_and_streams_valid_mrapi() {
    let h2d = Rc::new(RefCell::new(VecDeque::new()));
    let d2h = Rc::new(RefCell::new(VecDeque::new()));
    let dev_link = PipeSide {
        tx: Rc::clone(&d2h),
        rx: Rc::clone(&h2d),
    };
    let host_link = PipeSide {
        tx: Rc::clone(&h2d),
        rx: Rc::clone(&d2h),
    };

    let mut app = App::headless(240, 240);
    app.add_plugin(MosaicoPlugin::new(RecordingBackend::default()));
    app.add_resource(
        VmRuntime::new()
            .with_native_api::<MosaicoApi>()
            .expect("register MosaicoApi"),
    );

    let mut live = LiveHost::new(dev_link).export_api::<MosaicoApi>();
    live.attach(&mut app);

    let mut client = HostClient::new(host_link).with_poll_sleep(std::time::Duration::ZERO);
    let hello_seq = client
        .send(&mirui_live::wire::Hello {
            proto_version: mirui_live::wire::PROTOCOL_VERSION,
            max_frame: 300,
            window_size: 4,
        })
        .unwrap();
    live.poll(&mut app, 0);
    let mut evs = Vec::new();
    client.drain_events(&mut evs).unwrap();
    assert!(
        evs.iter()
            .any(|e| matches!(e, mirui_live::host::HostEvent::Welcome(_)))
    );

    let mut caps_buf = Vec::new();
    let mut offset = 0u32;
    loop {
        client
            .send(&mirui_live::wire::QueryCaps {
                hello_seq,
                token: 1,
                offset,
            })
            .unwrap();
        live.poll(&mut app, 10);
        let raw = d2h.borrow_mut().pop_front().expect("CapsManifest page");
        let (_, page) = mirui_live::wire::decode_message::<mirui_live::wire::CapsManifest>(&raw)
            .expect("decode CapsManifest");
        assert_eq!(page.offset, offset);
        caps_buf.extend_from_slice(page.data);
        offset += page.data.len() as u32;
        if offset >= page.total {
            break;
        }
    }
    let manifest = DeviceManifest::decode(&caps_buf).expect("decode DeviceManifest");
    let mosaico_entry = manifest
        .apis
        .iter()
        .find(|entry| entry.namespace == "mosaico")
        .expect("mosaico in CapsManifest");
    assert_ne!(mosaico_entry.flags & API_FLAG_HAS_DESC, 0);
    assert_eq!(
        mosaico_entry.fingerprint,
        MosaicoApi::description().fingerprint
    );

    let mut mrapi = Vec::new();
    let mut desc_off = 0u32;
    let total_crc = loop {
        client
            .send(&mirui_live::wire::QueryApiDesc {
                hello_seq,
                token: 2,
                namespace: "mosaico",
                offset: desc_off,
            })
            .unwrap();
        live.poll(&mut app, 20);
        let raw = d2h.borrow_mut().pop_front().expect("ApiDescPage");
        let (_, page) = mirui_live::wire::decode_message::<mirui_live::wire::ApiDescPage>(&raw)
            .expect("decode ApiDescPage");
        assert_eq!(page.offset, desc_off);
        mrapi.extend_from_slice(page.data);
        desc_off += page.data.len() as u32;
        if desc_off >= page.total {
            break page.crc32;
        }
    };
    assert_eq!(mirui_live::wire::crc32(&mrapi), total_crc);
    let decoded = decode_checked(&mrapi, DecodeLimits::default()).expect("valid streamed .mrapi");
    assert_eq!(decoded.namespace, "mosaico");
    assert_eq!(decoded.fingerprint, MosaicoApi::description().fingerprint);
}

#[derive(Clone, Default)]
struct FullRecordingBackend {
    events: Rc<RefCell<Vec<String>>>,
}

impl FullRecordingBackend {
    fn events(&self) -> Vec<String> {
        self.events.borrow().clone()
    }
    fn clear(&self) {
        self.events.borrow_mut().clear();
    }
}

impl MosaicoBackend for FullRecordingBackend {
    fn board_revision(&self) -> &'static str {
        "v1.0"
    }
    fn set_brightness(&mut self, brightness: u8) {
        self.events.borrow_mut().push(format!("br:{brightness}"));
    }
    fn set_volume(&mut self, volume: u8) {
        self.events.borrow_mut().push(format!("vol:{volume}"));
    }
    fn set_muted(&mut self, muted: bool) {
        self.events.borrow_mut().push(format!("mute:{muted}"));
    }
    fn haptic_pulse(&mut self, duration_ms: u16) {
        self.events.borrow_mut().push(format!("hap:{duration_ms}"));
    }
    fn set_led(&mut self, on: bool) {
        self.events.borrow_mut().push(format!("led:{on}"));
    }
    fn request_power_off(&mut self) {
        self.events.borrow_mut().push("power_off".into());
    }
    fn sync_mic(&mut self, control: MicControl) {
        self.events.borrow_mut().push(format!(
            "mic:l={},r={},c={},p={}",
            control.listening, control.recording, control.clear_seq, control.play_seq
        ));
    }
    fn sync_slots(&mut self, control: SlotControl) {
        self.events.borrow_mut().push(format!(
            "slots:rgb={}/{}/{},br={},cam={},flash={},mirror={},ir={}@{:02x}/{:02x}",
            control.led_r,
            control.led_g,
            control.led_b,
            control.led_brightness,
            control.camera_active,
            control.camera_flash,
            control.camera_mirror,
            control.ir_tx_seq,
            control.ir_addr,
            control.ir_cmd,
        ));
    }
}

#[model]
struct EventLog {
    #[observe]
    pub shakes: u32,
    #[observe]
    pub knocks: u32,
    #[observe]
    pub magnets: u32,
    #[observe]
    pub slot_changes: u32,
    #[observe]
    pub power_alerts: u32,
    #[observe]
    pub rotary_delta: i32,
    #[observe]
    pub key_hits: u32,
}

#[model]
impl EventLog {
    fn add_shake(&mut self) {
        self.shakes += 1;
    }
    fn add_knock(&mut self) {
        self.knocks += 1;
    }
    fn add_magnet(&mut self) {
        self.magnets += 1;
    }
    fn add_slot(&mut self) {
        self.slot_changes += 1;
    }
    fn add_power_alert(&mut self) {
        self.power_alerts += 1;
    }
    fn add_rotary(&mut self, delta: i32) {
        self.rotary_delta += delta;
    }
    fn add_key(&mut self) {
        self.key_hits += 1;
    }
}

#[mirui::event]
fn on_shake(_ev: event!(Shake), log: model!(EventLog)) {
    log.add_shake();
}

#[mirui::event]
fn on_knock(_ev: event!(Knock), log: model!(EventLog)) {
    log.add_knock();
}

#[mirui::event]
fn on_magnet(ev: event!(MagnetChanged), log: model!(EventLog)) {
    if ev.side == SlotSide::Left {
        log.add_magnet();
    }
}

#[mirui::event]
fn on_slot_changed(ev: event!(SlotChanged), log: model!(EventLog)) {
    if ev.side == SlotSide::Left {
        log.add_slot();
    }
}

#[mirui::event]
fn on_power_alert(_ev: event!(PowerAlert), log: model!(EventLog)) {
    log.add_power_alert();
}

#[mirui::event]
fn on_rotary(ev: event!(Rotary), log: model!(EventLog)) {
    log.add_rotary(i32::from(ev.delta));
}

#[mirui::event]
fn on_key(ev: event!(Key), log: model!(EventLog)) {
    if ev.pressed {
        log.add_key();
    }
}

#[mirui::compose]
fn sensor_and_slot_screen(dev: model!(Mosaico), log: model!(EventLog)) -> Entity {
    ui! {
        Column (width: Dimension::FULL, height: Dimension::FULL, gap: 2) {
            Text (text: $ format!(
                "bat={}% imu={} heading={} mic={} cam={}",
                dev.power().percent(),
                dev.imu().ready(),
                dev.compass().heading_deg().to_int(),
                dev.mic().band(3),
                dev.slots().camera_frame_seq()
            ))
            Image (id: "cam", width: 64, height: 64, src: dev.slots().camera_token())
        }
            on Shake::EVENT(on_shake::callback(log))
            on Knock::EVENT(on_knock::callback(log))
            on MagnetChanged::EVENT(on_magnet::callback(log))
            on SlotChanged::EVENT(on_slot_changed::callback(log))
            on PowerAlert::EVENT(on_power_alert::callback(log))
    }
}

#[test]
fn mosaico_telemetry_deadband_events_controls_and_tier3_slot_inputs_work_end_to_end() {
    let backend = FullRecordingBackend::default();
    let mut app = App::headless(240, 240);
    app.set_power_policy(PowerPolicy::manual());
    app.add_plugin(MosaicoPlugin::new(backend.clone()));

    let dev = app.singleton_model::<Mosaico>().expect("Mosaico singleton");
    let log = app
        .add_model(EventLog {
            shakes: 0,
            knocks: 0,
            magnets: 0,
            slot_changes: 0,
            power_alerts: 0,
            rotary_delta: 0,
            key_hits: 0,
        })
        .finish();
    let root = app.spawn_root().id();
    app.on_event(Rotary::EVENT, on_rotary::callback(log.clone()));
    app.on_event(Key::EVENT, on_key::callback(log.clone()));
    app.compose(root, sensor_and_slot_screen(dev.clone(), log.clone()));
    app.step();
    app.render().unwrap();
    let boot_evs = backend.events();
    assert!(
        boot_evs.iter().any(|e| e == "mic:l=false,r=false,c=0,p=0"),
        "MosaicoPlugin::build must reset mic RX state on mount: {boot_evs:?}"
    );
    assert!(
        boot_evs
            .iter()
            .any(|e| e == "slots:rgb=0/0/0,br=128,cam=false,flash=false,mirror=true,ir=0@00/00"),
        "MosaicoPlugin::build must reset slot control state on mount: {boot_evs:?}"
    );
    backend.clear();

    // 1. Initial telemetry baseline populates power/imu/compass/mic/slots.
    let mut sample = MosaicoTelemetry {
        battery_valid: true,
        battery_percent: 82,
        battery_voltage_mv: 4050,
        battery_current_ma: -120,
        battery_charging: false,
        battery_temp_c10: 295,
        imu_ready: true,
        roll_deg: Fixed::from_int(12),
        pitch_deg: Fixed::from_int(-4),
        accel_x_mg: 100,
        accel_y_mg: -50,
        accel_z_mg: 980,
        gyro_x_dps: 0,
        gyro_y_dps: 0,
        gyro_z_dps: 0,
        compass_ready: true,
        heading_deg: Fixed::from_int(90),
        left_field_ut: 45,
        right_field_ut: 42,
        left_magnet: false,
        right_magnet: false,
        mic_level: 18,
        mic_spectrum_packed: u64::from_le_bytes([10, 20, 30, 77, 50, 60, 70, 80]),
        mic_recorded_ms: 0,
        left_slot_kind: SlotModuleKind::Empty,
        left_slot_id: 0,
        right_slot_kind: SlotModuleKind::Empty,
        right_slot_id: 0,
        joy_x: 0,
        joy_y: 0,
        joy_pressed: false,
        env_temp_c10: 0,
        env_humidity_p10: 0,
        pir_motion: false,
        ambient_light: 420,
        key_left: false,
        key_right: false,
    };
    MosaicoPlugin::<FullRecordingBackend>::ingest_telemetry(&mut app, &sample);
    assert_eq!(dev.power().percent(), 82);
    assert!(dev.power().ready());
    assert_eq!(dev.mic().band(3), 77);
    assert_eq!(dev.mic().band(8), 0);
    assert!(!dev.slots().pir_motion());
    assert_eq!(dev.slots().ambient_light(), 420);
    app.step();
    app.render().unwrap();

    // 2. Sub-deadband jitter must NOT trigger dirty updates or transition events.
    sample.roll_deg = Fixed::from_int(12) + Fixed::from_ratio(1, 4); // < 0.5 deg deadband
    sample.accel_x_mg = 110; // < 25 mg deadband
    sample.left_field_ut = 52; // < 15 uT deadband
    sample.battery_voltage_mv = 4055; // < 15 mV deadband
    sample.mic_level = 19; // < 3 deadband
    sample.ambient_light = 426; // < 12 deadband
    MosaicoPlugin::<FullRecordingBackend>::ingest_telemetry(&mut app, &sample);
    assert_eq!(dev.imu().roll_deg(), Fixed::from_int(12));
    assert_eq!(dev.imu().accel_x_mg(), 100);
    assert_eq!(dev.compass().left_field_ut(), 45);
    assert_eq!(dev.power().voltage_mv(), 4050);
    assert_eq!(dev.slots().ambient_light(), 420);
    sample.pir_motion = true;
    sample.ambient_light = 750;
    sample.key_left = true;
    sample.key_right = true;
    MosaicoPlugin::<FullRecordingBackend>::ingest_telemetry(&mut app, &sample);
    assert!(dev.slots().pir_motion());
    assert_eq!(dev.slots().ambient_light(), 750);
    assert!(dev.slots().key_left());
    assert!(dev.slots().key_right());
    assert_eq!(log.magnets(), 0);
    assert_eq!(log.slot_changes(), 0);
    assert_eq!(log.power_alerts(), 0);

    // Sub-deadband jitter around 360°/0° north wraparound must ALSO stay filtered (P2-3).
    sample.heading_deg = Fixed::from_ratio(3598, 10); // 359.8°
    MosaicoPlugin::<FullRecordingBackend>::ingest_telemetry(&mut app, &sample);
    assert_eq!(dev.compass().heading_deg(), Fixed::from_ratio(3598, 10));
    sample.heading_deg = Fixed::from_ratio(2, 10); // 0.2° (0.4° away across north < 1.0° deadband!)
    MosaicoPlugin::<FullRecordingBackend>::ingest_telemetry(&mut app, &sample);
    assert_eq!(
        dev.compass().heading_deg(),
        Fixed::from_ratio(3598, 10),
        "0.4° jitter across 360°/0° must stay dead-band filtered"
    );

    // 3. Significant transitions emit PowerAlert, MagnetChanged, SlotChanged, Shake, and Knock.
    sample.battery_percent = 12;
    sample.left_magnet = true;
    sample.left_field_ut = 310;
    sample.left_slot_kind = SlotModuleKind::Rotary;
    sample.left_slot_id = 0x0016;
    sample.joy_x = 450;
    MosaicoPlugin::<FullRecordingBackend>::ingest_telemetry(&mut app, &sample);
    assert_eq!(log.power_alerts(), 1);
    assert_eq!(log.magnets(), 1);
    assert_eq!(log.slot_changes(), 1);
    assert_eq!(dev.slots().left_kind(), SlotModuleKind::Rotary);
    assert_eq!(dev.slots().joy_x(), 450);

    MosaicoPlugin::<FullRecordingBackend>::emit_shake(&mut app, 2400);
    MosaicoPlugin::<FullRecordingBackend>::emit_knock(&mut app, 2, 1850);
    assert_eq!(log.shakes(), 1);
    assert_eq!(log.knocks(), 1);

    // 4. Tier 3 slot inputs dispatch directly into standard mirui Rotary / Key events
    //    and zero-copy Handle<Texture<'static>> camera frames.
    MosaicoPlugin::<FullRecordingBackend>::dispatch_slot_input(
        &mut app,
        MosaicoSlotInput::Rotary { id: 0, delta: 3 },
    );
    MosaicoPlugin::<FullRecordingBackend>::dispatch_slot_input(
        &mut app,
        MosaicoSlotInput::Key {
            key: PhysicalKey::Enter,
            pressed: true,
        },
    );
    app.step();
    assert_eq!(log.rotary_delta(), 3);
    assert_eq!(log.key_hits(), 1);

    static CAM_PIXELS_1: [u8; 4 * 4 * 4] = [0xAA; 4 * 4 * 4];
    static CAM_PIXELS_2: [u8; 4 * 4 * 4] = [0x55; 4 * 4 * 4];
    dev.slots().set_camera_active(true);
    app.step();

    let cam_h1 =
        Handle::new(Texture::from_static(&CAM_PIXELS_1, 4, 4, ColorFormat::RGBA8888).unwrap());
    MosaicoPlugin::<FullRecordingBackend>::dispatch_slot_input(
        &mut app,
        MosaicoSlotInput::CameraFrame(cam_h1.clone()),
    );
    assert_eq!(dev.slots().camera_frame_seq(), 1);
    assert_eq!(dev.slots().camera_token(), CAMERA_TEXTURE_TOKEN);
    let cam_entity = app.world.find_by_id("cam").expect("cam Image widget");
    assert!(
        matches!(
            &app.world.get::<Image>(cam_entity).expect("cam Image").src,
            ImageSource::Handle(h) if h.ptr_eq(&cam_h1)
        ),
        "frame 1 must bind zero-copy ImageSource::Handle directly"
    );

    // Multi-frame update replaces bound handle seamlessly.
    let cam_h2 =
        Handle::new(Texture::from_static(&CAM_PIXELS_2, 4, 4, ColorFormat::RGBA8888).unwrap());
    MosaicoPlugin::<FullRecordingBackend>::dispatch_slot_input(
        &mut app,
        MosaicoSlotInput::CameraFrame(cam_h2.clone()),
    );
    assert_eq!(dev.slots().camera_frame_seq(), 2);
    assert!(
        matches!(
            &app.world.get::<Image>(cam_entity).expect("cam Image").src,
            ImageSource::Handle(h) if h.ptr_eq(&cam_h2)
        ),
        "frame 2 must update ImageSource::Handle to new frame"
    );

    // Late-mounted Image widget binds latest handle automatically on app.step().
    let mut late_img = Image::default();
    late_img.src = ImageSource::from(CAMERA_TEXTURE_TOKEN);
    let late_cam = app.world.spawn((late_img,));
    app.step();
    assert!(
        matches!(
            &app.world.get::<Image>(late_cam).expect("late cam").src,
            ImageSource::Handle(h) if h.ptr_eq(&cam_h2)
        ),
        "late-mounted camera Image must sync on next tick"
    );

    // Turning camera_active off releases MosaicoCameraFeed handle and restores token.
    dev.slots().set_camera_active(false);
    app.step();
    assert!(
        app.world
            .resource::<MosaicoCameraFeed>()
            .and_then(MosaicoCameraFeed::latest)
            .is_none(),
        "stopping camera must drop retained texture handle"
    );
    assert!(matches!(
        &app.world.get::<Image>(cam_entity).expect("cam Image").src,
        ImageSource::Texture(tok) if tok.as_ref() == CAMERA_TEXTURE_TOKEN
    ));

    // 5. Outbound hardware controls: LED, mic listening/record/play, slot RGB/camera, and DeepSleep power-off.
    assert!(
        dev.slots().camera_mirror(),
        "front/selfie mirror must default to true"
    );
    backend.clear();
    dev.board().set_led(true);
    dev.mic().start_recording();
    dev.mic().play_recording(Fixed::from_ratio(3, 2));
    dev.slots().set_led_rgb(255, 64, 16);
    dev.slots().set_led_brightness(200);
    dev.slots().set_camera_active(true);
    dev.slots().set_camera_flash(true);
    dev.slots().set_camera_mirror(false);
    dev.slots().send_ir_nec(0x00, 0x45);
    app.step();
    let evs = backend.events();
    assert!(evs.iter().any(|e| e == "led:true"), "{evs:?}");
    assert!(
        evs.iter().any(|e| e == "mic:l=true,r=true,c=0,p=1"),
        "{evs:?}"
    );
    assert!(
        evs.iter()
            .any(|e| e == "slots:rgb=255/64/16,br=200,cam=true,flash=true,mirror=false,ir=1@00/45"),
        "{evs:?}"
    );
    dev.slots().toggle_camera_mirror();
    app.step();
    assert!(dev.slots().camera_mirror());
    assert!(
        backend
            .events()
            .iter()
            .any(|e| e == "slots:rgb=255/64/16,br=200,cam=true,flash=true,mirror=true,ir=1@00/45"),
    );

    backend.clear();
    dev.power().power_off();
    app.step();
    assert_eq!(app.power_level(), PowerLevel::DeepSleep);
    assert!(
        backend.events().iter().any(|e| e == "power_off"),
        "{:?}",
        backend.events()
    );
}

#[derive(Clone, Default)]
struct MemPinStore(Rc<RefCell<Option<Vec<u8>>>>);

impl mirui_live::device::ModulePinStore for MemPinStore {
    fn save_pinned(&mut self, mirx_bytes: &[u8]) -> Result<(), mirui_live::wire::StatusCode> {
        *self.0.borrow_mut() = Some(mirx_bytes.to_vec());
        Ok(())
    }
    fn clear_pinned(&mut self) -> Result<(), mirui_live::wire::StatusCode> {
        *self.0.borrow_mut() = None;
        Ok(())
    }
    fn load_pinned(&mut self) -> Result<Option<Vec<u8>>, mirui_live::wire::StatusCode> {
        Ok(self.0.borrow().clone())
    }
}

#[test]
fn live_host_advertises_pin_module_capability_and_round_trips_pin_clear() {
    let h2d = Rc::new(RefCell::new(VecDeque::new()));
    let d2h = Rc::new(RefCell::new(VecDeque::new()));
    let dev_link = PipeSide {
        tx: Rc::clone(&d2h),
        rx: Rc::clone(&h2d),
    };
    let host_link = PipeSide {
        tx: Rc::clone(&h2d),
        rx: Rc::clone(&d2h),
    };

    let pin_store = MemPinStore::default();
    let mut app = App::headless(240, 240);
    app.add_plugin(MosaicoPlugin::new(RecordingBackend::default()));
    app.add_resource(
        VmRuntime::new()
            .with_native_api::<MosaicoApi>()
            .expect("register MosaicoApi"),
    );

    let mut live = LiveHost::new(dev_link)
        .with_pin_store(pin_store.clone())
        .export_api::<MosaicoApi>();
    live.attach(&mut app);

    // No module pinned initially -> mount_pinned returns Ok(false).
    assert_eq!(live.mount_pinned(&mut app), Ok(false));

    let mut client = HostClient::new(host_link).with_poll_sleep(std::time::Duration::ZERO);
    client
        .send(&mirui_live::wire::Hello {
            proto_version: mirui_live::wire::PROTOCOL_VERSION,
            max_frame: 300,
            window_size: 4,
        })
        .unwrap();
    live.poll(&mut app, 0);
    let mut evs = Vec::new();
    client.drain_events(&mut evs).unwrap();
    let welcome = evs
        .iter()
        .find_map(|e| match e {
            mirui_live::host::HostEvent::Welcome(info) => Some(info),
            _ => None,
        })
        .expect("Welcome with CAP_PIN_MODULE");
    assert!(welcome.caps.contains(mirui_live::wire::Caps::PIN_MODULE));

    // Pin without active module returns NotFound cleanly.
    client.pin_module(true).unwrap();
    live.poll(&mut app, 10);
    let raw = d2h.borrow_mut().pop_front().expect("PinModule Ack");
    let (_, ack) =
        mirui_live::wire::decode_message::<mirui_live::wire::Ack>(&raw).expect("decode Ack");
    assert_eq!(ack.status, mirui_live::wire::StatusCode::NotFound);

    // Clear pinned succeeds even when empty.
    client.pin_module(false).unwrap();
    live.poll(&mut app, 20);
    let raw = d2h.borrow_mut().pop_front().expect("Clear PinModule Ack");
    let (_, ack) =
        mirui_live::wire::decode_message::<mirui_live::wire::Ack>(&raw).expect("decode Ack");
    assert_eq!(ack.status, mirui_live::wire::StatusCode::Ok);
    assert!(pin_store.0.borrow().is_none());
}

#[test]
fn mosaico_field_setters_drive_hardware_and_sync_wake_when_suspended() {
    let backend = FullRecordingBackend::default();
    let mut app = App::headless(240, 240);
    app.set_power_policy(PowerPolicy::manual());
    app.add_plugin(MosaicoPlugin::new(backend.clone()));
    let dev = app.singleton_model::<Mosaico>().expect("Mosaico singleton");
    app.step();
    backend.clear();

    // 1. set_awake(false) -> Standby, then set_awake(true) + sync_wake_if_suspended -> Active.
    dev.display().set_awake(false);
    app.step();
    assert_eq!(app.power_level(), PowerLevel::Standby);
    assert!(app.is_suspended());
    assert!(!dev.display().awake());

    dev.display().set_awake(true);
    assert!(app.is_suspended());
    MosaicoPlugin::<FullRecordingBackend>::sync_wake_if_suspended(&mut app);
    assert_eq!(app.power_level(), PowerLevel::Active);
    assert!(!app.is_suspended());

    // 2. set_recording(bool) and individual slot RGB setters sync cleanly to backend.
    dev.mic().set_recording(true);
    dev.slots().set_led_r(12);
    dev.slots().set_led_g(34);
    dev.slots().set_led_b(56);
    app.step();
    let evs = backend.events();
    assert!(
        evs.iter().any(|e| e == "mic:l=true,r=true,c=0,p=0"),
        "{evs:?}"
    );
    assert!(
        evs.iter()
            .any(|e| e == "slots:rgb=12/34/56,br=128,cam=false,flash=false,mirror=true,ir=0@00/00"),
        "{evs:?}"
    );

    backend.clear();
    dev.mic().set_recording(false);
    app.step();
    assert!(
        backend
            .events()
            .iter()
            .any(|e| e == "mic:l=true,r=false,c=0,p=0"),
        "{:?}",
        backend.events()
    );

    // 3. Verify MosaicoApi exports the generic set_<field> methods for LiveHost mirroring.
    let desc = MosaicoApi::description();
    for (model_name, method_name) in [
        ("MosaicoDisplay", "set_brightness"),
        ("MosaicoDisplay", "set_awake"),
        ("MosaicoAudio", "set_volume"),
        ("MosaicoAudio", "set_muted"),
        ("MosaicoHaptic", "set_enabled"),
        ("MosaicoBoard", "set_led"),
        ("MosaicoMic", "set_listening"),
        ("MosaicoMic", "set_recording"),
        ("MosaicoSlots", "set_led_r"),
        ("MosaicoSlots", "set_led_g"),
        ("MosaicoSlots", "set_led_b"),
        ("MosaicoSlots", "set_led_brightness"),
        ("MosaicoSlots", "send_ir_nec"),
        ("MosaicoSlots", "set_camera_active"),
        ("MosaicoSlots", "set_camera_flash"),
        ("MosaicoSlots", "set_camera_mirror"),
        ("MosaicoSlots", "toggle_camera_mirror"),
    ] {
        let found = desc.callables().any(|(_, c)| {
            matches!(c, CallableRef::ModelMethod { model, item } if model.name == model_name && item.name == method_name)
        });
        assert!(found, "missing exported setter {model_name}::{method_name}");
    }
}
