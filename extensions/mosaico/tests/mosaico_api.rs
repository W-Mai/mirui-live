use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use mirui::api::{ApiCatalog, Caps, NativeApi};
use mirui::app::App;
use mirui::app::power::{PowerLevel, PowerPolicy};
use mirui::prelude::*;
use mirui::surface::{InputEvent, PointerButton, PointerKind};
use mirui::ui::{Children, ComputedRect, widgets::Text};
use mirui_live::device::LiveHost;
use mirui_live::host::HostClient;
use mirui_live::manifest::DeviceManifest;
use mirui_live::wire::{API_FLAG_HAS_DESC, LinkError, LiveLink};
use mirui_mosaico::{
    HapticFeedback, Mosaico, MosaicoApi, MosaicoBackend, MosaicoPlugin, SideButton,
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
    for child in ["display", "audio", "haptic", "board"] {
        let f = root
            .fields
            .iter()
            .find(|f| f.name == child)
            .unwrap_or_else(|| panic!("missing owned child field {child}"));
        assert!(f.flags.contains(FieldFlags::OWNED_CHILD));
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
