use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use mirui_live_protocol::{
    MAX_CHUNK_BYTES, MAX_DECODED_FRAME, MAX_ENCODED_FRAME, MAX_XRAY_BOXES, MSG_ACK, MSG_LOG,
    MSG_MODULE_BEGIN, MSG_MODULE_CHUNK, MSG_MODULE_COMMIT, MSG_MODULE_STATUS, MSG_PING,
    MSG_POINTER, MSG_PONG, MSG_SELECT_PREVIEW, MSG_SET_MODEL_FIELD, MSG_SET_PLAYBACK,
    MSG_SET_THEME, MSG_SET_XRAY, MSG_TELEMETRY, POINTER_DOWN, POINTER_MOVE, POINTER_UP,
    XRAY_FLAG_ALL_BOXES, XRAY_FLAG_ENABLED, XRAY_FLAG_SHOW_PADDING, XrayBox, XrayRect, XrayState,
    cobs_decode_frame, cobs_encode_frame, crc32, encode_xray_payload,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tungstenite::{Message, WebSocket};

mod serial_posix;
use serial_posix::{SerialPort, find_esp_port};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientCmd {
    Ping,
    RescanPort,
    UploadMirx {
        mirx_b64: String,
        #[serde(default)]
        preview_idx: u8,
        #[serde(default = "default_true")]
        dark: bool,
        #[serde(default)]
        theme: String,
    },
    SelectPreview {
        index: u8,
    },
    SetTheme {
        dark: bool,
        #[serde(default)]
        theme: String,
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
    },
    SetPlayback {
        paused: bool,
        time_scale: f32,
    },
}

fn default_true() -> bool {
    true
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

struct SerialFraming {
    rx_raw: Vec<u8>,
}

impl SerialFraming {
    fn new() -> Self {
        Self {
            rx_raw: Vec::with_capacity(MAX_ENCODED_FRAME),
        }
    }

    fn feed(&mut self, bytes: &[u8], out: &mut VecDeque<(u8, Vec<u8>)>) {
        let mut decoded = [0u8; MAX_DECODED_FRAME];
        for &b in bytes {
            if b == 0x00 {
                if !self.rx_raw.is_empty() {
                    if let Some((msg_type, payload)) = cobs_decode_frame(&self.rx_raw, &mut decoded)
                    {
                        out.push_back((msg_type, payload.to_vec()));
                    }
                    self.rx_raw.clear();
                }
            } else if self.rx_raw.len() < MAX_ENCODED_FRAME {
                self.rx_raw.push(b);
            } else {
                self.rx_raw.clear();
            }
        }
    }
}

fn send_frame(port: &mut SerialPort, msg_type: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut encoded = [0u8; MAX_ENCODED_FRAME];
    let n = cobs_encode_frame(msg_type, payload, &mut encoded)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    port.write_all(&encoded[..n])
}

fn forward_device_frame(clients: &BroadcastList, msg_type: u8, payload: &[u8]) {
    let event = match msg_type {
        MSG_PONG if payload.len() >= 15 => json!({
            "type": "pong",
            "seq": u16::from_le_bytes([payload[0], payload[1]]),
            "w": u16::from_le_bytes([payload[2], payload[3]]),
            "h": u16::from_le_bytes([payload[4], payload[5]]),
            "free_heap": u32::from_le_bytes([payload[6], payload[7], payload[8], payload[9]]),
            "fps": f64::from(u16::from_le_bytes([payload[10], payload[11]])) / 10.0,
            "reloads": u16::from_le_bytes([payload[12], payload[13]]),
            "xray_on": payload[14] != 0,
        }),
        MSG_MODULE_STATUS if payload.len() >= 8 => json!({
            "type": "module_status",
            "ok": payload[0] != 0,
            "load_ms": u16::from_le_bytes([payload[1], payload[2]]),
            "free_heap": u32::from_le_bytes([payload[3], payload[4], payload[5], payload[6]]),
            "preview_count": payload[7],
            "msg": String::from_utf8_lossy(&payload[8..]),
        }),
        MSG_TELEMETRY if payload.len() >= 17 => json!({
            "type": "telemetry",
            "free_heap": u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]),
            "fps": f64::from(u16::from_le_bytes([payload[4], payload[5]])) / 10.0,
            "reloads": u16::from_le_bytes([payload[6], payload[7]]),
            "last_frame_us": u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]),
            "mirx_bytes": u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]),
            "xray_on": payload[16] != 0,
        }),
        MSG_LOG if !payload.is_empty() => json!({
            "type": "log",
            "level": payload[0],
            "msg": String::from_utf8_lossy(&payload[1..]),
        }),
        _ => return,
    };
    broadcast(clients, event.to_string());
}

enum WaitErr {
    Timeout(String),
    Io(String),
}

fn wait_for_ack(
    port: &mut SerialPort,
    framing: &mut SerialFraming,
    pending_rx: &mut VecDeque<(u8, Vec<u8>)>,
    clients: &BroadcastList,
    expected_kind: u8,
    timeout: Duration,
) -> Result<(u32, u8), WaitErr> {
    let deadline = Instant::now() + timeout;
    let mut tmp = [0u8; 256];
    loop {
        while let Some((mt, payload)) = pending_rx.pop_front() {
            if mt == MSG_ACK && payload.len() >= 6 && payload[0] == expected_kind {
                let arg = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
                let status = payload[5];
                return Ok((arg, status));
            }
            forward_device_frame(clients, mt, &payload);
        }
        if Instant::now() >= deadline {
            return Err(WaitErr::Timeout(format!(
                "timeout waiting for ACK kind={expected_kind:#x}"
            )));
        }
        match port.read_nonblocking(&mut tmp) {
            Ok(0) => thread::sleep(Duration::from_millis(1)),
            Ok(n) => framing.feed(&tmp[..n], pending_rx),
            Err(err) => return Err(WaitErr::Io(format!("serial read error: {err}"))),
        }
    }
}

fn wait_for_module_status(
    port: &mut SerialPort,
    framing: &mut SerialFraming,
    pending_rx: &mut VecDeque<(u8, Vec<u8>)>,
    clients: &BroadcastList,
    timeout: Duration,
) -> Result<bool, WaitErr> {
    let deadline = Instant::now() + timeout;
    let mut tmp = [0u8; 256];
    loop {
        while let Some((mt, payload)) = pending_rx.pop_front() {
            forward_device_frame(clients, mt, &payload);
            if mt == MSG_MODULE_STATUS && !payload.is_empty() {
                return Ok(payload[0] != 0);
            }
        }
        if Instant::now() >= deadline {
            return Err(WaitErr::Timeout(
                "timeout waiting for ESP32 MODULE_STATUS".into(),
            ));
        }
        match port.read_nonblocking(&mut tmp) {
            Ok(0) => thread::sleep(Duration::from_millis(2)),
            Ok(n) => framing.feed(&tmp[..n], pending_rx),
            Err(err) => return Err(WaitErr::Io(format!("serial read error: {err}"))),
        }
    }
}

fn serial_worker(
    cmd_rx: Receiver<ClientCmd>,
    clients: BroadcastList,
    explicit_port: Option<PathBuf>,
) {
    let mut port: Option<SerialPort> = None;
    let mut framing = SerialFraming::new();
    let mut rx_queue: VecDeque<(u8, Vec<u8>)> = VecDeque::new();
    let mut last_scan = Instant::now() - Duration::from_secs(10);
    let mut ping_seq: u16 = 0;
    let mut read_buf = [0u8; 512];
    let mut loaded_sig: Option<(u32, usize, u8, bool, String)> = None;

    let emit_status = |connected: bool, path: Option<&Path>, error: Option<String>| {
        let msg = json!({
            "type": "serial_status",
            "connected": connected,
            "port": path.map(|p| p.display().to_string()),
            "error": error,
        })
        .to_string();
        broadcast(&clients, msg);
    };

    loop {
        // 1. Auto-connect serial port every 1.5s when disconnected
        if port.is_none() && last_scan.elapsed() >= Duration::from_millis(1500) {
            last_scan = Instant::now();
            let candidate = explicit_port.clone().or_else(find_esp_port);
            if let Some(p) = candidate {
                match SerialPort::open(&p) {
                    Ok(mut sp) => {
                        eprintln!("[bridge] connected to {}", p.display());
                        emit_status(true, Some(&p), None);
                        ping_seq = ping_seq.wrapping_add(1);
                        let _ = sp.write_all(&[0x00]);
                        let _ = send_frame(&mut sp, MSG_PING, &ping_seq.to_le_bytes());
                        port = Some(sp);
                        framing = SerialFraming::new();
                        rx_queue.clear();
                        loaded_sig = None;
                    }
                    Err(err) => {
                        emit_status(false, Some(&p), Some(err.to_string()));
                    }
                }
            }
        }

        // 2. Drain incoming serial bytes
        let mut disconnect_err: Option<String> = None;
        if let Some(sp) = port.as_mut() {
            match sp.read_nonblocking(&mut read_buf) {
                Ok(n) if n > 0 => framing.feed(&read_buf[..n], &mut rx_queue),
                Ok(_) => {}
                Err(err) => disconnect_err = Some(err.to_string()),
            }
        }
        while let Some((mt, payload)) = rx_queue.pop_front() {
            forward_device_frame(&clients, mt, &payload);
        }

        // 3. Process incoming WebSocket commands (coalesce consecutive SetXray/PointerMove)
        let mut pending_cmds: Vec<ClientCmd> = Vec::new();
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => pending_cmds.push(cmd),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        // Coalesce bursty X-Ray updates AND redundant UploadMirx commands in a batch
        let mut last_xray_idx = None;
        let mut last_upload_idx = None;
        for (i, c) in pending_cmds.iter().enumerate() {
            if matches!(c, ClientCmd::SetXray { .. }) {
                last_xray_idx = Some(i);
            } else if matches!(c, ClientCmd::UploadMirx { .. }) {
                last_upload_idx = Some(i);
            }
        }

        for (i, cmd) in pending_cmds.into_iter().enumerate() {
            if matches!(cmd, ClientCmd::SetXray { .. }) && Some(i) != last_xray_idx {
                continue;
            }
            if matches!(cmd, ClientCmd::UploadMirx { .. }) && Some(i) != last_upload_idx {
                continue;
            }
            if matches!(cmd, ClientCmd::RescanPort) {
                port = None;
                loaded_sig = None;
                last_scan = Instant::now() - Duration::from_secs(10);
                emit_status(false, None, None);
                continue;
            }
            let Some(sp) = port.as_mut() else {
                if matches!(cmd, ClientCmd::Ping) {
                    emit_status(false, None, Some("ESP32 serial port not connected".into()));
                }
                continue;
            };

            let res: Result<(), String> = match cmd {
                ClientCmd::Ping => {
                    ping_seq = ping_seq.wrapping_add(1);
                    let path = sp.path().to_path_buf();
                    emit_status(true, Some(&path), None);
                    send_frame(sp, MSG_PING, &ping_seq.to_le_bytes()).map_err(|e| e.to_string())
                }
                ClientCmd::RescanPort => Ok(()),
                ClientCmd::UploadMirx {
                    mirx_b64,
                    preview_idx,
                    dark,
                    theme,
                } => {
                    let t0 = Instant::now();
                    match base64::engine::general_purpose::STANDARD.decode(&mirx_b64) {
                        Err(err) => {
                            eprintln!("[bridge] base64 decode error: {err}");
                            Ok(())
                        }
                        Ok(bytes) => {
                            let total_len = bytes.len() as u32;
                            let checksum = crc32(&bytes);
                            let sig = (checksum, bytes.len(), preview_idx, dark, theme.clone());
                            if loaded_sig.as_ref() == Some(&sig) {
                                Ok(())
                            } else {
                                let mut begin = [0u8; 8];
                                begin[0..4].copy_from_slice(&total_len.to_le_bytes());
                                begin[4..8].copy_from_slice(&checksum.to_le_bytes());

                                // Resync COBS framing before beginning a new module upload
                                if let Err(err) = sp.write_all(&[0x00]) {
                                    Err(err.to_string())
                                } else if let Err(err) = send_frame(sp, MSG_MODULE_BEGIN, &begin) {
                                    Err(err.to_string())
                                } else {
                                    match wait_for_ack(
                                        sp,
                                        &mut framing,
                                        &mut rx_queue,
                                        &clients,
                                        MSG_MODULE_BEGIN,
                                        Duration::from_millis(2500),
                                    ) {
                                        Err(WaitErr::Io(err)) => Err(err),
                                        Err(WaitErr::Timeout(msg)) => {
                                            eprintln!("[bridge] {msg} (keeping serial open)");
                                            broadcast(
                                                &clients,
                                                json!({
                                                    "type": "module_status",
                                                    "ok": false,
                                                    "load_ms": 0,
                                                    "free_heap": 0,
                                                    "preview_count": 0,
                                                    "msg": msg
                                                })
                                                .to_string(),
                                            );
                                            Ok(())
                                        }
                                        Ok((_, status)) if status != 0 => {
                                            broadcast(
                                                &clients,
                                                json!({
                                                    "type": "module_status",
                                                    "ok": false,
                                                    "load_ms": 0,
                                                    "free_heap": 0,
                                                    "preview_count": 0,
                                                    "msg": format!("ESP32 rejected module (status={status}, {total_len}B)")
                                                })
                                                .to_string(),
                                            );
                                            Ok(())
                                        }
                                        Ok(_) => {
                                            let mut io_err: Option<String> = None;
                                            let mut proto_err: Option<String> = None;
                                            let mut offset = 0usize;
                                            let mut chunk_buf = [0u8; 4 + MAX_CHUNK_BYTES];
                                            while offset < bytes.len() {
                                                let end =
                                                    (offset + MAX_CHUNK_BYTES).min(bytes.len());
                                                let slice = &bytes[offset..end];
                                                chunk_buf[0..4].copy_from_slice(
                                                    &(offset as u32).to_le_bytes(),
                                                );
                                                chunk_buf[4..4 + slice.len()]
                                                    .copy_from_slice(slice);
                                                if let Err(err) = send_frame(
                                                    sp,
                                                    MSG_MODULE_CHUNK,
                                                    &chunk_buf[..4 + slice.len()],
                                                ) {
                                                    io_err = Some(err.to_string());
                                                    break;
                                                }
                                                match wait_for_ack(
                                                    sp,
                                                    &mut framing,
                                                    &mut rx_queue,
                                                    &clients,
                                                    MSG_MODULE_CHUNK,
                                                    Duration::from_millis(1200),
                                                ) {
                                                    Ok((_, 0)) => {}
                                                    Ok((_, st)) => {
                                                        proto_err =
                                                            Some(format!("chunk NACK status={st}"));
                                                        break;
                                                    }
                                                    Err(WaitErr::Timeout(msg)) => {
                                                        proto_err = Some(msg);
                                                        break;
                                                    }
                                                    Err(WaitErr::Io(err)) => {
                                                        io_err = Some(err);
                                                        break;
                                                    }
                                                }
                                                offset = end;
                                            }
                                            if let Some(err) = io_err {
                                                Err(err)
                                            } else if let Some(msg) = proto_err {
                                                eprintln!("[bridge] upload aborted: {msg}");
                                                broadcast(
                                                    &clients,
                                                    json!({
                                                        "type": "module_status",
                                                        "ok": false,
                                                        "load_ms": 0,
                                                        "free_heap": 0,
                                                        "preview_count": 0,
                                                        "msg": msg
                                                    })
                                                    .to_string(),
                                                );
                                                Ok(())
                                            } else {
                                                let theme_bytes = theme.as_bytes();
                                                let tlen = theme_bytes.len().min(64);
                                                let mut commit = Vec::with_capacity(3 + tlen);
                                                commit.push(preview_idx);
                                                commit.push(u8::from(dark));
                                                commit.push(tlen as u8);
                                                commit.extend_from_slice(&theme_bytes[..tlen]);
                                                if let Err(err) =
                                                    send_frame(sp, MSG_MODULE_COMMIT, &commit)
                                                {
                                                    Err(err.to_string())
                                                } else {
                                                    let tx_ms = t0.elapsed().as_millis();
                                                    match wait_for_module_status(
                                                        sp,
                                                        &mut framing,
                                                        &mut rx_queue,
                                                        &clients,
                                                        Duration::from_millis(3500),
                                                    ) {
                                                        Ok(ok) => {
                                                            if ok {
                                                                loaded_sig = Some(sig);
                                                            }
                                                            eprintln!(
                                                                "[bridge] uploaded {}B .mirx (tx={}ms, total={}ms, ok={ok})",
                                                                bytes.len(),
                                                                tx_ms,
                                                                t0.elapsed().as_millis()
                                                            );
                                                            Ok(())
                                                        }
                                                        Err(WaitErr::Timeout(msg)) => {
                                                            eprintln!("[bridge] {msg}");
                                                            Ok(())
                                                        }
                                                        Err(WaitErr::Io(err)) => Err(err),
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                ClientCmd::SelectPreview { index } => {
                    if let Some(ref mut sig) = loaded_sig {
                        sig.2 = index;
                    }
                    send_frame(sp, MSG_SELECT_PREVIEW, &[index]).map_err(|e| e.to_string())
                }
                ClientCmd::SetTheme { dark, theme } => {
                    if let Some(ref mut sig) = loaded_sig {
                        sig.3 = dark;
                        sig.4 = theme.clone();
                    }
                    let tb = theme.as_bytes();
                    let tlen = tb.len().min(64);
                    let mut payload = Vec::with_capacity(2 + tlen);
                    payload.push(u8::from(dark));
                    payload.push(tlen as u8);
                    payload.extend_from_slice(&tb[..tlen]);
                    send_frame(sp, MSG_SET_THEME, &payload).map_err(|e| e.to_string())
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
                    let mut buf = [0u8; MAX_DECODED_FRAME];
                    if let Some(n) = encode_xray_payload(&state, &mut buf) {
                        send_frame(sp, MSG_SET_XRAY, &buf[..n]).map_err(|e| e.to_string())
                    } else {
                        Ok(())
                    }
                }
                ClientCmd::Pointer { kind, x, y } => {
                    let k = match kind.as_str() {
                        "down" => POINTER_DOWN,
                        "move" => POINTER_MOVE,
                        _ => POINTER_UP,
                    };
                    let mut payload = [0u8; 5];
                    payload[0] = k;
                    payload[1..3].copy_from_slice(&x.to_le_bytes());
                    payload[3..5].copy_from_slice(&y.to_le_bytes());
                    send_frame(sp, MSG_POINTER, &payload).map_err(|e| e.to_string())
                }
                ClientCmd::SetModelField {
                    slot,
                    field_idx,
                    value,
                } => {
                    let vb = value.as_bytes();
                    let vlen = vb.len().min(64);
                    let mut payload = Vec::with_capacity(7 + vlen);
                    payload.extend_from_slice(&slot.to_le_bytes());
                    payload.extend_from_slice(&field_idx.to_le_bytes());
                    payload.push(vlen as u8);
                    payload.extend_from_slice(&vb[..vlen]);
                    send_frame(sp, MSG_SET_MODEL_FIELD, &payload).map_err(|e| e.to_string())
                }
                ClientCmd::SetPlayback { paused, time_scale } => {
                    let scale_x100 = ((time_scale.clamp(0.0, 4.0)) * 100.0).round() as u16;
                    let mut payload = [0u8; 3];
                    payload[0] = u8::from(paused);
                    payload[1..3].copy_from_slice(&scale_x100.to_le_bytes());
                    send_frame(sp, MSG_SET_PLAYBACK, &payload).map_err(|e| e.to_string())
                }
            };

            if let Err(err) = res {
                disconnect_err = Some(err);
                break;
            }
        }

        if let Some(err) = disconnect_err {
            eprintln!("[bridge] serial disconnected: {err}");
            port = None;
            loaded_sig = None;
            emit_status(false, None, Some(err));
        }

        thread::sleep(Duration::from_millis(2));
    }
}

fn handle_ws_client(stream: TcpStream, cmd_tx: Sender<ClientCmd>, clients: BroadcastList) {
    let mut ws: WebSocket<TcpStream> = match tungstenite::accept(stream) {
        Ok(ws) => ws,
        Err(_) => return,
    };
    let _ = ws.get_ref().set_nonblocking(true);

    let (tx, rx) = mpsc::channel::<String>();
    if let Ok(mut list) = clients.lock() {
        list.push(tx);
    }
    // Trigger immediate status + ping on connect
    let _ = cmd_tx.send(ClientCmd::Ping);

    loop {
        // Flush outgoing broadcasts
        while let Ok(text) = rx.try_recv() {
            if ws.send(Message::Text(text)).is_err() {
                return;
            }
        }
        // Poll incoming commands
        match ws.read() {
            Ok(Message::Text(text)) => match serde_json::from_str::<ClientCmd>(&text) {
                Ok(cmd) => {
                    if cmd_tx.send(cmd).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    eprintln!("[bridge] bad WS JSON: {err}");
                }
            },
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref err))
                if err.kind() == std::io::ErrorKind::WouldBlock =>
            {
                thread::sleep(Duration::from_millis(3));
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

    // Prevent directory traversal
    if rel.contains("..") {
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\n\r\nForbidden");
        return;
    }

    let file_path = web_root.join(rel);
    match std::fs::read(&file_path) {
        Ok(body) => {
            let ct = content_type(&file_path);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        }
        Err(_) => {
            let _ =
                stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nNot Found");
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let explicit_port = args
        .windows(2)
        .find(|w| w[0] == "--port")
        .map(|w| PathBuf::from(&w[1]));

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

    let serial_clients = Arc::clone(&clients);
    thread::spawn(move || serial_worker(cmd_rx, serial_clients, explicit_port));

    // WebSocket server on 127.0.0.1:4174
    let ws_listener = TcpListener::bind("127.0.0.1:4174").expect("bind WS 127.0.0.1:4174");
    let ws_clients = Arc::clone(&clients);
    thread::spawn(move || {
        for incoming in ws_listener.incoming().flatten() {
            let tx = cmd_tx.clone();
            let cl = Arc::clone(&ws_clients);
            thread::spawn(move || handle_ws_client(incoming, tx, cl));
        }
    });

    // HTTP static server on 127.0.0.1:4173
    let http_listener = TcpListener::bind("127.0.0.1:4173").expect("bind HTTP 127.0.0.1:4173");
    eprintln!("========================================================");
    eprintln!("  mirui-live Studio Bridge");
    eprintln!("  Web UI : http://127.0.0.1:4173");
    eprintln!("  WS API : ws://127.0.0.1:4174");
    eprintln!("  Static : {}", web_root.display());
    eprintln!("========================================================");

    for incoming in http_listener.incoming().flatten() {
        let root = web_root.clone();
        thread::spawn(move || handle_http(incoming, &root));
    }
}
