use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use mirui_live::host::{BoxedLink, HostClient, HostEvent, OwnedWireVal, TransportRegistry};
use mirui_live::wire::{
    MAX_XRAY_BOXES, PointerEventKind, SelectPreview, StatusCode, WireMessage, WireVal,
    XRAY_FLAG_ALL_BOXES, XRAY_FLAG_ENABLED, XRAY_FLAG_SHOW_PADDING, XrayBox, XrayRect, XrayState,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tungstenite::{Message, WebSocket};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientCmd {
    Ping,
    RescanPort,
    ReleasePort,
    QueryCaps {
        session: u32,
        request: u32,
    },
    QueryApiDesc {
        session: u32,
        request: u32,
        namespace: String,
    },
    SetPowerLevel {
        level: u8,
    },
    PinModule {
        session: u32,
        request: u32,
        pin: bool,
    },
    UploadMirx {
        session: u32,
        request: u32,
        mirx_b64: String,
        #[serde(default)]
        preview_idx: u16,
        #[serde(default = "default_true")]
        dark: bool,
        #[serde(default)]
        theme: String,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        full: bool,
        #[serde(default)]
        token: String,
    },
    SelectPreview {
        session: u32,
        request: u32,
        index: u16,
    },
    SetTheme {
        dark: bool,
        #[serde(default)]
        theme: String,
    },
    SetColorToken {
        name: String,
        r: u8,
        g: u8,
        b: u8,
        #[serde(default = "default_alpha")]
        a: u8,
    },
    ResetColorTokens,
    SetLocale {
        tag: String,
    },
    SetXray {
        enabled: bool,
        #[serde(default = "default_true")]
        show_all: bool,
        #[serde(default = "default_true")]
        show_padding: bool,
        selected: Option<RectJson>,
        hovered: Option<RectJson>,
        #[serde(default)]
        pad: [u8; 4],
        #[serde(default)]
        boxes: Vec<BoxJson>,
    },
    Pointer {
        kind: String,
        x: i16,
        y: i16,
    },
    SetModelField {
        slot: u32,
        field_idx: u16,
        value: String,
        #[serde(default)]
        kind: String,
    },
    SetPlayback {
        paused: bool,
        time_scale: f32,
    },
    QueryLayout,
    QueryModels,
}

impl ClientCmd {
    fn matches_session(&self, active: u32) -> bool {
        match self {
            Self::QueryCaps { session, .. }
            | Self::QueryApiDesc { session, .. }
            | Self::PinModule { session, .. }
            | Self::UploadMirx { session, .. }
            | Self::SelectPreview { session, .. } => active != 0 && active == *session,
            _ => true,
        }
    }
}

fn manifest_message(session: u32, request: u32, result: Result<Vec<u8>, String>) -> String {
    let mut msg = json!({ "type": "caps_manifest", "session": session, "request": request });
    match result {
        Ok(bytes) => {
            msg["manifest_b64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
        Err(error) => msg["error"] = json!(error),
    }
    msg.to_string()
}

fn api_desc_message(
    session: u32,
    request: u32,
    namespace: &str,
    result: Result<Vec<u8>, String>,
) -> String {
    let mut msg = json!({
        "type": "api_desc",
        "session": session,
        "request": request,
        "namespace": namespace,
    });
    match result {
        Ok(bytes) => {
            msg["desc_b64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
        Err(error) => msg["error"] = json!(error),
    }
    msg.to_string()
}

fn default_true() -> bool {
    true
}
fn default_alpha() -> u8 {
    255
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
struct RectJson {
    x: i16,
    y: i16,
    w: u16,
    h: u16,
}

impl From<RectJson> for XrayRect {
    fn from(r: RectJson) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct BoxJson {
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    #[serde(default)]
    kind: u8,
}

type BroadcastList = Arc<Mutex<Vec<Sender<String>>>>;

fn broadcast(clients: &BroadcastList, msg: String) {
    if let Ok(mut list) = clients.lock() {
        list.retain(|tx| tx.send(msg.clone()).is_ok());
    }
}

fn owned_val_to_json(v: &OwnedWireVal) -> (&'static str, serde_json::Value) {
    match v {
        OwnedWireVal::Bool(b) => ("Bool", json!(b)),
        OwnedWireVal::I32(n) => ("I32", json!(n)),
        OwnedWireVal::FixedBits(bits) => ("Fixed", json!(f64::from(*bits) / 256.0)),
        OwnedWireVal::Str(s) => ("Str", json!(s)),
    }
}

fn parse_typed_wire_val<'a>(kind: &str, raw: &'a str) -> WireVal<'a> {
    let s = raw.trim();
    let k = kind.trim();
    if k.eq_ignore_ascii_case("string")
        || k.eq_ignore_ascii_case("str")
        || k.eq_ignore_ascii_case("textdocument")
        || k.eq_ignore_ascii_case("text_document")
    {
        return WireVal::Str(raw);
    }
    if k.eq_ignore_ascii_case("bool") {
        return WireVal::Bool(s == "true" || s == "1");
    }
    if k.eq_ignore_ascii_case("i8")
        || k.eq_ignore_ascii_case("i16")
        || k.eq_ignore_ascii_case("i32")
        || k.eq_ignore_ascii_case("isize")
    {
        return s
            .parse::<i32>()
            .map(WireVal::I32)
            .unwrap_or(WireVal::Str(s));
    }
    if k.eq_ignore_ascii_case("u8")
        || k.eq_ignore_ascii_case("u16")
        || k.eq_ignore_ascii_case("u32")
        || k.eq_ignore_ascii_case("usize")
    {
        return s
            .parse::<u32>()
            .ok()
            .and_then(|n| i32::try_from(n).ok())
            .map(WireVal::I32)
            .unwrap_or(WireVal::Str(s));
    }
    if k.eq_ignore_ascii_case("fixed") {
        return s
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| WireVal::FixedBits((f * 256.0).round() as i32))
            .unwrap_or(WireVal::Str(s));
    }
    if !k.is_empty() {
        // Explicit types such as `f32`, `color`, `enum`, etc. travel as trimmed Str
        // (matching `WireWriter.wireVal` in `wire.js` and `device/mirror/val.rs`).
        return WireVal::Str(s);
    }

    // Legacy untyped fallback (empty `kind` only): infer bool / i32 / fixed / str.
    if s == "true" {
        WireVal::Bool(true)
    } else if s == "false" {
        WireVal::Bool(false)
    } else if let Ok(n) = s.parse::<i32>() {
        WireVal::I32(n)
    } else if let Ok(f) = s.parse::<f64>()
        && f.is_finite()
    {
        WireVal::FixedBits((f * 256.0).round() as i32)
    } else {
        WireVal::Str(raw)
    }
}

// Compare the actual bytes. The wire checksum detects corruption but
// cannot identify which revision a browser asked to activate.
#[derive(PartialEq, Eq)]
struct Preview {
    bytes: Vec<u8>,
    index: u16,
    dark: bool,
    theme: String,
    token: String,
}

fn activation_message(
    session: u32,
    request: u32,
    index: u16,
    mut payload: serde_json::Value,
) -> String {
    payload["session"] = session.into();
    payload["request"] = request.into();
    payload["preview_idx"] = index.into();
    payload.to_string()
}

fn forward_host_event(clients: &BroadcastList, session: u32, event: HostEvent) {
    let payload = match event {
        HostEvent::Welcome(info) => json!({
            "type": "welcome",
            "session": session,
            "proto_version": info.proto_version,
            "device_name": info.device_name,
            "w": info.viewport_w,
            "h": info.viewport_h,
            "scale_q8": info.scale_q8,
            "scale": f64::from(info.scale_q8) / 256.0,
            "color_format": info.color_format as u8,
            "color_format_label": info.color_format.label(),
            "rotation": info.rotation,
            "safe_insets": info.safe_insets,
            "screen_insets": info.screen_insets,
            "screen_radius": info.screen_radius,
            "shell": info.shell.map(|s| json!({
                "kind": s.kind as u8,
                "bezel_insets": s.bezel_insets,
                "housing_radius": s.housing_radius,
                "ring_width": s.ring_width,
                "housing_rgba": s.housing_rgba,
                "accent_rgba": s.accent_rgba,
                "fittings": s.fittings.0,
            })),
            "max_frame": info.max_frame,
            "max_chunk": info.max_chunk,
            "max_module_bytes": info.max_module_bytes,
            "window_size": info.window_size,
            "caps": info.caps.0,
            "free_heap": info.free_heap,
            "active_mirx_len": info.active_mirx_len,
            "active_mirx_crc32": info.active_mirx_crc32,
            "runtime_mode": info.runtime_mode as u8,
            "fw_version": info.fw_version,
            "fw_build": info.fw_build,
        }),
        HostEvent::Pong {
            timestamp_ms,
            viewport_w,
            viewport_h,
            free_heap,
            fps_x10,
            reloads,
            xray_on,
        } => json!({
            "type": "pong",
            "seq": timestamp_ms,
            "w": viewport_w,
            "h": viewport_h,
            "free_heap": free_heap,
            "fps": f64::from(fps_x10) / 10.0,
            "reloads": reloads,
            "xray_on": xray_on,
        }),
        // Only the command waiting for this receipt can associate it
        // with a browser request. Ignore late unsolicited receipts.
        HostEvent::ModuleStatus { .. } => return,
        HostEvent::Telemetry {
            free_heap,
            fps_x10,
            reloads,
            last_frame_us,
            mirx_bytes,
            xray_on,
        } => json!({
            "type": "telemetry",
            "free_heap": free_heap,
            "fps": f64::from(fps_x10) / 10.0,
            "reloads": reloads,
            "last_frame_us": last_frame_us,
            "mirx_bytes": mirx_bytes,
            "xray_on": xray_on,
        }),
        HostEvent::RenderStatus { error } => json!({
            "type": "render_status",
            "session": session,
            "error": error,
        }),
        HostEvent::DisplayChanged(display) => json!({
            "type": "display_changed",
            "session": session,
            "w": display.logical_w,
            "h": display.logical_h,
            "scale_q8": display.scale_q8,
            "scale": f64::from(display.scale_q8) / 256.0,
            "color_format": display.color_format as u8,
            "color_format_label": display.color_format.label(),
            "rotation": display.rotation,
            "safe_insets": display.safe_insets,
            "screen_insets": display.screen_insets,
            "screen_radius": display.screen_radius,
        }),
        HostEvent::Log { level, msg } => json!({
            "type": "log",
            "session": session,
            "level": level,
            "msg": msg,
        }),
        HostEvent::LayoutSnapshot(snap) => json!({
            "type": "layout_snapshot",
            "w": snap.viewport_w,
            "h": snap.viewport_h,
            "nodes": snap.nodes.iter().map(|n| json!({
                "entity_id": n.entity_id,
                "parent_id": n.parent_id,
                "x": n.rect.x,
                "y": n.rect.y,
                "w": n.rect.w,
                "h": n.rect.h,
                "pad": n.pad,
                "kind": n.kind,
            })).collect::<Vec<_>>(),
        }),
        HostEvent::ModelDelta {
            slot,
            field_idx,
            value,
        } => {
            let (kind, val) = owned_val_to_json(&value);
            json!({
                "type": "model_delta",
                "slot": slot,
                "field_idx": field_idx,
                "kind": kind,
                "value": val,
            })
        }
        HostEvent::DevicePointer { kind, x, y } => json!({
            "type": "device_pointer",
            "kind": kind.as_str(),
            "x": x,
            "y": y,
        }),
        HostEvent::Custom { msg_id, seq, body } => json!({
            "type": "custom",
            "msg_id": msg_id,
            "seq": seq,
            "body_b64": base64::engine::general_purpose::STANDARD.encode(body),
        }),
    };
    broadcast(clients, payload.to_string());
}

fn transport_worker(cmd_rx: Receiver<ClientCmd>, clients: BroadcastList, transport_uri: String) {
    let registry = TransportRegistry::with_defaults();
    let mut client: Option<(HostClient<BoxedLink>, String)> = None;
    let mut paused_scan = transport_uri.eq_ignore_ascii_case("none");
    let mut last_scan = Instant::now() - Duration::from_secs(10);
    let mut session = 0u32;
    let mut ping_ts: u32 = 0;
    let mut loaded: Option<Preview> = None;
    let mut active_token_overrides: Vec<(String, [u8; 4])> = Vec::new();
    let mut event_buf: Vec<HostEvent> = Vec::new();
    let mut pending_cmds: Vec<ClientCmd> = Vec::new();

    let emit_status = |connected: bool, label: Option<&str>, error: Option<String>| {
        let msg = json!({
            "type": "serial_status",
            "connected": connected,
            "port": label,
            "error": error,
        })
        .to_string();
        broadcast(&clients, msg);
    };

    loop {
        // 1. Auto-connect transport every 1.5s when disconnected (unless released for WebSerial/WebHID/BLE)
        if !paused_scan && client.is_none() && last_scan.elapsed() >= Duration::from_millis(1500) {
            last_scan = Instant::now();
            match registry.open(&transport_uri) {
                Ok((link, label)) => {
                    eprintln!("[bridge] connected to {label}");
                    let mut hc = HostClient::new(link);
                    emit_status(true, Some(&label), None);
                    match hc.hello(Duration::from_millis(1200)) {
                        Ok(info) => {
                            session = session.wrapping_add(1).max(1);
                            eprintln!(
                                "[bridge] handshake ok: {} ({}x{}, chunk={}B, win={}, max={}KB)",
                                info.device_name,
                                info.viewport_w,
                                info.viewport_h,
                                info.max_chunk,
                                info.window_size,
                                info.max_module_bytes / 1024
                            );
                            forward_host_event(&clients, session, HostEvent::Welcome(info));
                        }
                        Err(err) => {
                            emit_status(false, None, Some(err.to_string()));
                            continue;
                        }
                    }
                    ping_ts = ping_ts.wrapping_add(1);
                    let _ = hc.ping(ping_ts);
                    client = Some((hc, label));
                    loaded = None;
                }
                Err(err) => {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        emit_status(false, None, Some(err.to_string()));
                    }
                }
            }
        }

        // 2. Drain incoming device events
        let mut disconnect_err: Option<String> = None;
        let mut had_activity = false;
        if let Some((hc, _)) = client.as_mut() {
            event_buf.clear();
            match hc.drain_events(&mut event_buf) {
                Ok(()) => {
                    if !event_buf.is_empty() {
                        had_activity = true;
                    }
                    for ev in event_buf.drain(..) {
                        forward_host_event(&clients, session, ev);
                    }
                }
                Err(err) => disconnect_err = Some(err.to_string()),
            }
        }

        // 3. Process incoming WebSocket commands (coalesce bursty X-Ray and UploadMirx)
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => pending_cmds.push(cmd),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if !pending_cmds.is_empty() {
            had_activity = true;
        }

        let mut last_xray_idx = None;
        let mut last_upload_idx = None;
        for (i, c) in pending_cmds.iter().enumerate() {
            if matches!(c, ClientCmd::SetXray { .. }) {
                last_xray_idx = Some(i);
            } else if matches!(c, ClientCmd::UploadMirx { .. }) && c.matches_session(session) {
                last_upload_idx = Some(i);
            }
        }

        for (i, cmd) in pending_cmds.drain(..).enumerate() {
            if matches!(cmd, ClientCmd::SetXray { .. }) && Some(i) != last_xray_idx {
                continue;
            }
            if matches!(cmd, ClientCmd::UploadMirx { .. }) && Some(i) != last_upload_idx {
                continue;
            }
            if matches!(cmd, ClientCmd::ReleasePort) {
                paused_scan = true;
                client = None;
                loaded = None;
                eprintln!("[bridge] released transport for direct browser mode");
                emit_status(false, None, None);
                continue;
            }
            if matches!(cmd, ClientCmd::RescanPort) {
                paused_scan = false;
                client = None;
                loaded = None;
                last_scan = Instant::now() - Duration::from_secs(10);
                emit_status(false, None, None);
                continue;
            }
            let Some((hc, label)) = client.as_mut() else {
                if matches!(cmd, ClientCmd::Ping) {
                    // A new WebSocket subscriber can reclaim a released port.
                    // An existing session stays open across page loads.
                    if paused_scan && !transport_uri.eq_ignore_ascii_case("none") {
                        paused_scan = false;
                        last_scan = Instant::now() - Duration::from_secs(10);
                    } else {
                        emit_status(false, None, Some("Device not connected".into()));
                    }
                }
                continue;
            };

            if !cmd.matches_session(session) {
                continue;
            }
            let res: Result<(), String> = match cmd {
                ClientCmd::Ping => {
                    ping_ts = ping_ts.wrapping_add(1);
                    emit_status(true, Some(label.as_str()), None);
                    if let Some(info) = hc.device_info().cloned() {
                        forward_host_event(&clients, session, HostEvent::Welcome(info));
                    }
                    hc.ping(ping_ts).map(|_| ()).map_err(|e| e.to_string())
                }
                ClientCmd::RescanPort | ClientCmd::ReleasePort => Ok(()),
                ClientCmd::QueryCaps { request, .. } => {
                    let result = hc
                        .query_caps(Duration::from_secs(4))
                        .map_err(|e| e.to_string());
                    broadcast(&clients, manifest_message(session, request, result));
                    Ok(())
                }
                ClientCmd::QueryApiDesc {
                    request, namespace, ..
                } => {
                    let result = hc
                        .query_api_desc(&namespace, Duration::from_secs(4))
                        .map_err(|e| e.to_string());
                    broadcast(
                        &clients,
                        api_desc_message(session, request, &namespace, result),
                    );
                    Ok(())
                }
                ClientCmd::SetPowerLevel { level } => hc
                    .set_power_level(level)
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                ClientCmd::PinModule { request, pin, .. } => {
                    let msg = match hc.pin_module_wait(pin, Duration::from_secs(6)) {
                        Ok((status, bytes)) if status.is_ok() => json!({
                            "type": "pin_status",
                            "session": session,
                            "request": request,
                            "ok": true,
                            "pinned": pin,
                            "bytes": bytes,
                        }),
                        Ok((status, _)) => json!({
                            "type": "pin_status",
                            "session": session,
                            "request": request,
                            "ok": false,
                            "error": format!("PinModule rejected ({status:?})"),
                        }),
                        Err(err) => json!({
                            "type": "pin_status",
                            "session": session,
                            "request": request,
                            "ok": false,
                            "error": err.to_string(),
                        }),
                    };
                    broadcast(&clients, msg.to_string());
                    Ok(())
                }
                ClientCmd::UploadMirx {
                    session: _,
                    request,
                    mirx_b64,
                    preview_idx,
                    dark,
                    theme,
                    force,
                    full,
                    token,
                } => {
                    let reply = |payload| {
                        broadcast(
                            &clients,
                            activation_message(session, request, preview_idx, payload),
                        )
                    };
                    let bytes = match base64::engine::general_purpose::STANDARD.decode(&mirx_b64) {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            reply(
                                json!({"type":"module_status", "ok":false, "msg":err.to_string()}),
                            );
                            continue;
                        }
                    };
                    if let Some(info) = hc.device_info()
                        && bytes.len() > info.max_module_bytes as usize
                    {
                        reply(json!({
                            "type": "module_status", "ok": false,
                            "msg": format!("Module is {} B, device limit is {} B", bytes.len(), info.max_module_bytes),
                        }));
                        continue;
                    }
                    let preview = Preview {
                        bytes,
                        index: preview_idx,
                        dark,
                        theme,
                        token: if token.is_empty() {
                            String::from("playground")
                        } else {
                            token
                        },
                    };
                    if !force && loaded.as_ref() == Some(&preview) {
                        reply(json!({"type":"module_status","ok":true,"load_ms":0}));
                        continue;
                    }
                    let t0 = Instant::now();
                    let result = if full {
                        hc.upload_module_full(
                            &preview.token,
                            &preview.bytes,
                            preview_idx,
                            dark,
                            &preview.theme,
                        )
                    } else {
                        hc.upload_module(
                            &preview.token,
                            &preview.bytes,
                            preview_idx,
                            dark,
                            &preview.theme,
                        )
                    };
                    let stats = hc.last_upload_stats();
                    match result {
                        Ok(HostEvent::ModuleStatus {
                            ok,
                            load_ms,
                            free_heap,
                            preview_count,
                            msg,
                        }) => {
                            let (upload_kind, wire_bytes) = match stats {
                                Some(s) => (
                                    match s.kind {
                                        mirui_live::host::UploadKind::Full => "full",
                                        mirui_live::host::UploadKind::DeltaFullBase => "delta_full",
                                        mirui_live::host::UploadKind::DeltaChunkBase => {
                                            "delta_chunks"
                                        }
                                    },
                                    s.wire_bytes,
                                ),
                                None => ("full", preview.bytes.len()),
                            };
                            eprintln!(
                                "[bridge] uploaded {}B .mirx via {upload_kind} ({wire_bytes}B wire, total={}ms, ok={ok})",
                                preview.bytes.len(),
                                t0.elapsed().as_millis()
                            );
                            if ok {
                                loaded = Some(preview);
                                for (name, rgba) in &active_token_overrides {
                                    let _ = hc.set_color_token(name, *rgba);
                                }
                            } else {
                                loaded = None;
                            }
                            reply(json!({
                                "type":"module_status", "ok":ok, "load_ms":load_ms,
                                "free_heap":free_heap, "preview_count":preview_count, "msg":msg,
                                "upload_kind":upload_kind, "wire_bytes":wire_bytes,
                            }));
                            Ok(())
                        }
                        Err(mirui_live::host::HostError::Transport(err)) => Err(err.to_string()),
                        other => {
                            loaded = None;
                            let reason = match other {
                                Err(err) => err.to_string(),
                                Ok(_) => String::from("Missing module receipt"),
                            };
                            reply(json!({"type":"module_status", "ok":false, "msg":reason}));
                            Ok(())
                        }
                    }
                }
                ClientCmd::SelectPreview { request, index, .. } => {
                    let result = hc.select_preview(index).and_then(|seq| {
                        hc.wait_ack(seq, SelectPreview::ID, Duration::from_secs(4))
                    });
                    let reply = |payload| {
                        broadcast(
                            &clients,
                            activation_message(session, request, index, payload),
                        )
                    };
                    match result {
                        Ok((StatusCode::Ok, selected)) if selected == u32::from(index) => {
                            if let Some(preview) = &mut loaded {
                                preview.index = index;
                            }
                            reply(json!({"type":"preview_status","ok":true}));
                            Ok(())
                        }
                        Err(mirui_live::host::HostError::Transport(err)) => Err(err.to_string()),
                        other => {
                            loaded = None;
                            let reason = match other {
                                Ok((status, selected)) => format!("{status:?}, index={selected}"),
                                Err(err) => err.to_string(),
                            };
                            reply(json!({
                                "type": "preview_status", "ok": false,
                                "msg": format!("Preview {index} failed: {reason}"),
                            }));
                            Ok(())
                        }
                    }
                }
                ClientCmd::SetTheme { dark, theme } => {
                    active_token_overrides.clear();
                    if let Some(preview) = &mut loaded {
                        preview.dark = dark;
                        preview.theme = theme.clone();
                    }
                    hc.set_theme(dark, &theme)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                ClientCmd::SetColorToken { name, r, g, b, a } => {
                    let rgba = [r, g, b, a];
                    if let Some(entry) = active_token_overrides.iter_mut().find(|(n, _)| n == &name)
                    {
                        entry.1 = rgba;
                    } else {
                        active_token_overrides.push((name.clone(), rgba));
                    }
                    hc.set_color_token(&name, rgba)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                ClientCmd::ResetColorTokens => {
                    active_token_overrides.clear();
                    hc.reset_color_tokens()
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                ClientCmd::SetLocale { tag } => {
                    hc.set_locale(&tag).map(|_| ()).map_err(|e| e.to_string())
                }
                ClientCmd::SetXray {
                    enabled,
                    show_all,
                    show_padding,
                    selected,
                    hovered,
                    pad,
                    boxes,
                } => {
                    let mut state = XrayState::empty();
                    if enabled {
                        state.flags |= XRAY_FLAG_ENABLED;
                    }
                    if show_all {
                        state.flags |= XRAY_FLAG_ALL_BOXES;
                    }
                    if show_padding {
                        state.flags |= XRAY_FLAG_SHOW_PADDING;
                    }
                    if let Some(sel) = selected {
                        state.selected = sel.into();
                    }
                    if let Some(hov) = hovered {
                        state.hovered = hov.into();
                    }
                    state.pad = pad;
                    let count = boxes.len().min(MAX_XRAY_BOXES);
                    state.box_count = count as u8;
                    for (idx, b) in boxes.into_iter().take(count).enumerate() {
                        state.boxes[idx] = XrayBox {
                            rect: XrayRect {
                                x: b.x,
                                y: b.y,
                                w: b.w,
                                h: b.h,
                            },
                            kind: b.kind,
                        };
                    }
                    hc.set_xray(&state).map(|_| ()).map_err(|e| e.to_string())
                }
                ClientCmd::Pointer { kind, x, y } => {
                    let k = match kind.as_str() {
                        "down" => PointerEventKind::Down,
                        "move" => PointerEventKind::Move,
                        _ => PointerEventKind::Up,
                    };
                    hc.send_pointer(k, x, y)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                ClientCmd::SetModelField {
                    slot,
                    field_idx,
                    value,
                    kind,
                } => {
                    let wval = parse_typed_wire_val(&kind, &value);
                    hc.set_model_field(slot, field_idx, wval)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                ClientCmd::SetPlayback { paused, time_scale } => hc
                    .set_playback(paused, time_scale)
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                ClientCmd::QueryLayout => hc.query_layout().map(|_| ()).map_err(|e| e.to_string()),
                ClientCmd::QueryModels => hc.query_models().map(|_| ()).map_err(|e| e.to_string()),
            };

            if let Err(err) = res {
                disconnect_err = Some(err);
                break;
            }
        }

        if let Some(err) = disconnect_err {
            eprintln!("[bridge] transport disconnected: {err}");
            client = None;
            loaded = None;
            emit_status(false, None, Some(err));
        }

        // Block on incoming WebSocket commands instead of busy-sleeping:
        // - Disconnected + paused: sleep until a WS command arrives (0% CPU).
        // - Disconnected + auto-scan: sleep until the next 1.5s scan or a WS command.
        // - Connected: wake immediately on WS commands, or poll device RX every 1ms (active) / 5ms (idle).
        if client.is_none() {
            if paused_scan {
                match cmd_rx.recv() {
                    Ok(cmd) => pending_cmds.push(cmd),
                    Err(_) => return,
                }
            } else {
                let wait = Duration::from_millis(1500).saturating_sub(last_scan.elapsed());
                if !wait.is_zero() {
                    match cmd_rx.recv_timeout(wait) {
                        Ok(cmd) => pending_cmds.push(cmd),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        } else {
            let poll_wait = if had_activity {
                Duration::from_millis(1)
            } else {
                Duration::from_millis(5)
            };
            match cmd_rx.recv_timeout(poll_wait) {
                Ok(cmd) => pending_cmds.push(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

fn handle_ws_client(stream: TcpStream, cmd_tx: Sender<ClientCmd>, clients: BroadcastList) {
    let mut ws: WebSocket<TcpStream> = match tungstenite::accept(stream) {
        Ok(ws) => ws,
        Err(_) => return,
    };
    const ACTIVE_TIMEOUT: Duration = Duration::from_millis(2);
    const IDLE_TIMEOUT: Duration = Duration::from_millis(15);
    const IDLE_AFTER: Duration = Duration::from_millis(250);

    let _ = ws.get_ref().set_read_timeout(Some(ACTIVE_TIMEOUT));
    let mut is_idle = false;
    let mut last_activity = Instant::now();

    let (tx, rx) = mpsc::channel::<String>();
    if let Ok(mut list) = clients.lock() {
        list.push(tx);
    }
    let _ = cmd_tx.send(ClientCmd::Ping);

    loop {
        let mut flushed = false;
        while let Ok(text) = rx.try_recv() {
            flushed = true;
            if ws.send(Message::Text(text)).is_err() {
                return;
            }
        }
        if flushed {
            last_activity = Instant::now();
            if is_idle {
                let _ = ws.get_ref().set_read_timeout(Some(ACTIVE_TIMEOUT));
                is_idle = false;
            }
        }

        match ws.read() {
            Ok(Message::Text(text)) => {
                last_activity = Instant::now();
                if is_idle {
                    let _ = ws.get_ref().set_read_timeout(Some(ACTIVE_TIMEOUT));
                    is_idle = false;
                }
                match serde_json::from_str::<ClientCmd>(&text) {
                    Ok(cmd) => {
                        if cmd_tx.send(cmd).is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        eprintln!("[bridge] bad WS JSON: {err}");
                    }
                }
            }
            Ok(Message::Ping(p)) => {
                last_activity = Instant::now();
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if !is_idle && last_activity.elapsed() >= IDLE_AFTER {
                    let _ = ws.get_ref().set_read_timeout(Some(IDLE_TIMEOUT));
                    is_idle = true;
                }
            }
            Err(_) => return,
        }
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

const WS_PORT: u16 = 4174;

fn handle_http(mut stream: TcpStream, web_root: &Path) {
    let mut req = [0u8; 2048];
    let n = match stream.read(&mut req) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req_str = String::from_utf8_lossy(&req[..n]);
    let raw_path = req_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let clean_path = raw_path.split('?').next().unwrap_or("/");
    let rel = if clean_path == "/" {
        "index.html"
    } else {
        clean_path.trim_start_matches('/')
    };

    if rel.contains("..") {
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\n\r\nForbidden");
        return;
    }

    let file_path = web_root.join(rel);
    match std::fs::read(&file_path) {
        Ok(body) => {
            let ct = content_type(&file_path);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nMirui-Live-Bridge: {WS_PORT}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            if !req_str.starts_with("HEAD ") {
                let _ = stream.write_all(&body);
            }
        }
        Err(_) => {
            let _ =
                stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nNot Found");
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let transport_uri = args
        .windows(2)
        .find(|w| w[0] == "--transport" || w[0] == "--port")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| String::from("auto"));

    let explicit_web = args
        .windows(2)
        .find(|w| w[0] == "--web")
        .map(|w| PathBuf::from(&w[1]));

    let web_root = explicit_web
        .or_else(|| std::env::var_os("MIRUI_LIVE_WEB").map(PathBuf::from))
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("web")))
                .filter(|p| p.join("index.html").is_file())
        })
        .or_else(|| {
            let cwd = PathBuf::from("web");
            cwd.join("index.html").is_file().then_some(cwd)
        })
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("web")
        });

    let clients: BroadcastList = Arc::new(Mutex::new(Vec::new()));
    let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>();

    let worker_clients = Arc::clone(&clients);
    let worker_uri = transport_uri.clone();
    thread::spawn(move || transport_worker(cmd_rx, worker_clients, worker_uri));

    let ws_listener = TcpListener::bind(("127.0.0.1", WS_PORT)).expect("bind local WebSocket");
    let ws_clients = Arc::clone(&clients);
    thread::spawn(move || {
        for incoming in ws_listener.incoming().flatten() {
            let tx = cmd_tx.clone();
            let cl = Arc::clone(&ws_clients);
            thread::spawn(move || handle_ws_client(incoming, tx, cl));
        }
    });

    let http_listener = TcpListener::bind("127.0.0.1:4173").expect("bind HTTP 127.0.0.1:4173");
    eprintln!("========================================================");
    eprintln!("  mirui-live Studio Bridge (v0.2 · mirui-live extension)");
    eprintln!("  Web UI    : http://127.0.0.1:4173");
    eprintln!("  WS API    : ws://127.0.0.1:{WS_PORT}");
    eprintln!("  Transport : {transport_uri}");
    eprintln!("  Static    : {}", web_root.display());
    eprintln!("========================================================");

    for incoming in http_listener.incoming().flatten() {
        let root = web_root.clone();
        thread::spawn(move || handle_http(incoming, &root));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_can_discover_the_websocket_port_without_downloading_the_page() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_http(stream, Path::new("../studio"));
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"HEAD / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        server.join().unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK"));
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Mirui-Live-Bridge: {WS_PORT}"))
        );
        assert!(body.is_empty());
    }

    #[test]
    fn device_logs_keep_the_session_and_mirui_level() {
        let (tx, rx) = mpsc::channel();
        let clients = Arc::new(Mutex::new(vec![tx]));
        let msg = "[sensor] 温度过高".to_string();
        let expected = json!({"type":"log", "session": 37, "level": 2, "msg": msg});
        forward_host_event(&clients, 37, HostEvent::Log { level: 2, msg });
        let event: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(event, expected);
    }

    #[test]
    fn render_errors_and_recovery_share_the_device_session() {
        let (tx, rx) = mpsc::channel();
        let clients = Arc::new(Mutex::new(vec![tx]));
        for error in [Some("device diagnostic".to_string()), None] {
            let expected = json!({"type":"render_status", "session": 37, "error": error});
            forward_host_event(&clients, 37, HostEvent::RenderStatus { error });
            let event: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(event, expected);
        }
    }

    #[test]
    fn delayed_device_commands_are_bound_to_the_current_handshake() {
        for payload in [
            json!({"type":"query_caps","session":42,"request":9}),
            json!({"type":"upload_mirx","session":42,"request":11,"mirx_b64":"AQID"}),
            json!({"type":"select_preview","session":42,"request":12,"index":0}),
        ] {
            let cmd: ClientCmd = serde_json::from_value(payload).unwrap();
            assert!(cmd.matches_session(42));
            assert!(!cmd.matches_session(0));
            assert!(!cmd.matches_session(43));
        }
        assert!(
            serde_json::from_value::<ClientCmd>(json!({"type":"upload_mirx","mirx_b64":"AA=="}))
                .is_err()
        );
    }

    #[test]
    fn activation_receipts_echo_the_requested_session_request_and_entry() {
        for kind in ["module_status", "preview_status"] {
            let msg = activation_message(51, 27, 500, json!({"type":kind,"ok":false,"msg":"busy"}));
            let got: serde_json::Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(
                got,
                json!({"type":kind,"ok":false,"msg":"busy","session":51,"request":27,"preview_idx":500})
            );
        }
    }

    #[test]
    fn manifest_reply_preserves_all_fingerprint_bits_and_echoes_request() {
        let fingerprint = 0xb2b882e988e7d7b3u64.to_le_bytes();
        let reply = manifest_message(17, 23, Ok(fingerprint.to_vec()));
        let value: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(value["session"], 17);
        assert_eq!(value["request"], 23);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value["manifest_b64"].as_str().unwrap())
            .unwrap();
        assert_eq!(bytes, fingerprint);
        let err = manifest_message(17, 24, Err("incomplete".into()));
        let value: serde_json::Value = serde_json::from_str(&err).unwrap();
        assert_eq!(value["error"], "incomplete");
        assert!(value.get("manifest_b64").is_none());
    }

    #[test]
    fn typed_wire_values_preserve_strings_and_match_studio_wire_codec() {
        // Explicit string / text document kinds must NEVER be mis-encoded as numbers or booleans,
        // and must preserve leading/trailing whitespace verbatim.
        for kind in [
            "String",
            "string",
            "Str",
            "str",
            "TextDocument",
            "text_document",
        ] {
            assert_eq!(parse_typed_wire_val(kind, "123"), WireVal::Str("123"));
            assert_eq!(parse_typed_wire_val(kind, "true"), WireVal::Str("true"));
            assert_eq!(parse_typed_wire_val(kind, "false"), WireVal::Str("false"));
            assert_eq!(parse_typed_wire_val(kind, "3.14"), WireVal::Str("3.14"));
            assert_eq!(
                parse_typed_wire_val(kind, "  Ada  "),
                WireVal::Str("  Ada  ")
            );
        }

        // Booleans (mixed-case and lowercase)
        assert_eq!(parse_typed_wire_val("Bool", "true"), WireVal::Bool(true));
        assert_eq!(parse_typed_wire_val("bool", "false"), WireVal::Bool(false));
        assert_eq!(parse_typed_wire_val("bool", "1"), WireVal::Bool(true));

        // Signed integers
        assert_eq!(parse_typed_wire_val("i8", "-12"), WireVal::I32(-12));
        assert_eq!(parse_typed_wire_val("i16", "-32000"), WireVal::I32(-32000));
        assert_eq!(parse_typed_wire_val("i32", "4800"), WireVal::I32(4800));
        assert_eq!(parse_typed_wire_val("I32", " 42 "), WireVal::I32(42));
        assert_eq!(parse_typed_wire_val("isize", "-7"), WireVal::I32(-7));

        // Unsigned integers: fit i32 -> I32; > i32::MAX -> Str (decoded as u32 on device)
        assert_eq!(parse_typed_wire_val("u8", "200"), WireVal::I32(200));
        assert_eq!(parse_typed_wire_val("u16", "50000"), WireVal::I32(50000));
        assert_eq!(
            parse_typed_wire_val("u32", "2147483647"),
            WireVal::I32(i32::MAX)
        );
        assert_eq!(
            parse_typed_wire_val("u32", "3000000000"),
            WireVal::Str("3000000000")
        );

        // Fixed-point vs f32 / Color / Enum
        assert_eq!(
            parse_typed_wire_val("Fixed", "1.5"),
            WireVal::FixedBits(384)
        );
        assert_eq!(
            parse_typed_wire_val("fixed", "-0.25"),
            WireVal::FixedBits(-64)
        );
        assert_eq!(parse_typed_wire_val("f32", "3.25"), WireVal::Str("3.25"));
        assert_eq!(
            parse_typed_wire_val("Color", "#ff4080cc"),
            WireVal::Str("#ff4080cc")
        );
        assert_eq!(
            parse_typed_wire_val("color", "#112233ff"),
            WireVal::Str("#112233ff")
        );
        assert_eq!(parse_typed_wire_val("enum", "#2"), WireVal::Str("#2"));
        assert_eq!(parse_typed_wire_val("enum", "2"), WireVal::Str("2"));

        // Untyped fallback (empty kind only)
        assert_eq!(parse_typed_wire_val("", "true"), WireVal::Bool(true));
        assert_eq!(parse_typed_wire_val("", "false"), WireVal::Bool(false));
        assert_eq!(parse_typed_wire_val("", "42"), WireVal::I32(42));
        assert_eq!(parse_typed_wire_val("", "1.5"), WireVal::FixedBits(384));
        assert_eq!(parse_typed_wire_val("", "hello"), WireVal::Str("hello"));
        assert_eq!(parse_typed_wire_val("", "NaN"), WireVal::Str("NaN"));
    }
}
