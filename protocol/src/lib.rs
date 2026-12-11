#![no_std]

//! Zero-allocation COBS + CRC16 wire protocol shared between the ESP32-C3
//! `mirvm` live-preview firmware and the host WebSocket-to-Serial bridge.

pub const MAX_DECODED_FRAME: usize = 300;
pub const MAX_ENCODED_FRAME: usize = MAX_DECODED_FRAME + 4;
pub const MAX_MODULE_BYTES: usize = 48 * 1024;
pub const MAX_CHUNK_BYTES: usize = 224;
pub const MAX_XRAY_BOXES: usize = 24;

// Host -> Device message types
pub const MSG_PING: u8 = 0x01;
pub const MSG_MODULE_BEGIN: u8 = 0x02;
pub const MSG_MODULE_CHUNK: u8 = 0x03;
pub const MSG_MODULE_COMMIT: u8 = 0x04;
pub const MSG_SELECT_PREVIEW: u8 = 0x05;
pub const MSG_SET_THEME: u8 = 0x06;
pub const MSG_SET_XRAY: u8 = 0x07;
pub const MSG_POINTER: u8 = 0x08;
pub const MSG_SET_MODEL_FIELD: u8 = 0x09;
pub const MSG_SET_PLAYBACK: u8 = 0x0A;
pub const MSG_SET_COLOR_TOKEN: u8 = 0x0B;
pub const MSG_RESET_COLOR_TOKENS: u8 = 0x0C;

// Device -> Host message types
pub const MSG_PONG: u8 = 0x81;
pub const MSG_ACK: u8 = 0x82;
pub const MSG_MODULE_STATUS: u8 = 0x83;
pub const MSG_TELEMETRY: u8 = 0x84;
pub const MSG_LOG: u8 = 0x85;

// Pointer event kinds
pub const POINTER_DOWN: u8 = 0;
pub const POINTER_MOVE: u8 = 1;
pub const POINTER_UP: u8 = 2;

// X-Ray flags
pub const XRAY_FLAG_ENABLED: u8 = 1 << 0;
pub const XRAY_FLAG_ALL_BOXES: u8 = 1 << 1;
pub const XRAY_FLAG_SHOW_PADDING: u8 = 1 << 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XrayRect {
    pub x: i16,
    pub y: i16,
    pub w: u16,
    pub h: u16,
}

impl XrayRect {
    pub const EMPTY: Self = Self {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };

    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XrayBox {
    pub rect: XrayRect,
    /// 0 = container/layout, 1 = text, 2 = button/interactive, 3 = canvas/media, 4 = other
    pub kind: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XrayState {
    pub flags: u8,
    pub selected: XrayRect,
    pub hovered: XrayRect,
    pub pad: [u8; 4], // [top, right, bottom, left]
    pub box_count: u8,
    pub boxes: [XrayBox; MAX_XRAY_BOXES],
}

impl Default for XrayState {
    fn default() -> Self {
        Self::empty()
    }
}

impl XrayState {
    pub const fn empty() -> Self {
        Self {
            flags: 0,
            selected: XrayRect::EMPTY,
            hovered: XrayRect::EMPTY,
            pad: [0; 4],
            box_count: 0,
            boxes: [XrayBox {
                rect: XrayRect::EMPTY,
                kind: 0,
            }; MAX_XRAY_BOXES],
        }
    }

    pub const fn enabled(&self) -> bool {
        (self.flags & XRAY_FLAG_ENABLED) != 0
    }

    pub const fn show_all(&self) -> bool {
        (self.flags & XRAY_FLAG_ALL_BOXES) != 0
    }

    pub const fn show_padding(&self) -> bool {
        (self.flags & XRAY_FLAG_SHOW_PADDING) != 0
    }

    pub fn active_boxes(&self) -> &[XrayBox] {
        let count = (self.box_count as usize).min(MAX_XRAY_BOXES);
        &self.boxes[..count]
    }
}

/// CRC16-CCITT (poly 0x1021, init 0xFFFF).
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Standard IEEE CRC32.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// COBS encode `input` into `out` and append trailing `0x00` delimiter.
/// Returns total encoded length (including the delimiter), or `None` if `out` is too small.
pub fn cobs_encode_frame(msg_type: u8, payload: &[u8], out: &mut [u8]) -> Option<usize> {
    let raw_len = 1 + payload.len() + 2;
    if raw_len > MAX_DECODED_FRAME {
        return None;
    }
    let mut raw = [0u8; MAX_DECODED_FRAME];
    raw[0] = msg_type;
    raw[1..1 + payload.len()].copy_from_slice(payload);
    let crc = crc16(&raw[..1 + payload.len()]).to_le_bytes();
    raw[1 + payload.len()] = crc[0];
    raw[2 + payload.len()] = crc[1];

    let max_needed = raw_len + (raw_len / 254) + 2;
    if out.len() < max_needed {
        return None;
    }

    let mut code_idx = 0usize;
    let mut write_idx = 1usize;
    let mut code: u8 = 1;

    for &byte in &raw[..raw_len] {
        if byte == 0 {
            out[code_idx] = code;
            code_idx = write_idx;
            write_idx += 1;
            code = 1;
        } else {
            out[write_idx] = byte;
            write_idx += 1;
            code += 1;
            if code == 0xFF {
                out[code_idx] = code;
                code_idx = write_idx;
                write_idx += 1;
                code = 1;
            }
        }
    }
    out[code_idx] = code;
    out[write_idx] = 0x00;
    Some(write_idx + 1)
}

/// COBS decode a single frame (excluding the trailing `0x00` delimiter) and verify CRC16.
/// Returns `(msg_type, payload_len)` with payload written to `out[1..1 + payload_len]`.
pub fn cobs_decode_frame<'a>(encoded: &[u8], out: &'a mut [u8]) -> Option<(u8, &'a [u8])> {
    if encoded.is_empty() {
        return None;
    }
    let mut read_idx = 0usize;
    let mut write_idx = 0usize;

    while read_idx < encoded.len() {
        let code = encoded[read_idx];
        if code == 0 {
            return None;
        }
        read_idx += 1;
        let copy_len = usize::from(code - 1);
        if read_idx + copy_len > encoded.len() || write_idx + copy_len > out.len() {
            return None;
        }
        out[write_idx..write_idx + copy_len]
            .copy_from_slice(&encoded[read_idx..read_idx + copy_len]);
        read_idx += copy_len;
        write_idx += copy_len;
        if code < 0xFF && read_idx < encoded.len() {
            if write_idx >= out.len() {
                return None;
            }
            out[write_idx] = 0;
            write_idx += 1;
        }
    }

    if write_idx < 3 {
        return None;
    }
    let body_len = write_idx - 2;
    let expected_crc = u16::from_le_bytes([out[body_len], out[body_len + 1]]);
    if crc16(&out[..body_len]) != expected_crc {
        return None;
    }
    Some((out[0], &out[1..body_len]))
}

pub fn encode_xray_payload(state: &XrayState, buf: &mut [u8]) -> Option<usize> {
    let count = (state.box_count as usize).min(MAX_XRAY_BOXES);
    let need = 1 + 8 + 8 + 4 + 1 + count * 9;
    if buf.len() < need {
        return None;
    }
    let mut i = 0;
    buf[i] = state.flags;
    i += 1;
    for rect in [state.selected, state.hovered] {
        buf[i..i + 2].copy_from_slice(&rect.x.to_le_bytes());
        buf[i + 2..i + 4].copy_from_slice(&rect.y.to_le_bytes());
        buf[i + 4..i + 6].copy_from_slice(&rect.w.to_le_bytes());
        buf[i + 6..i + 8].copy_from_slice(&rect.h.to_le_bytes());
        i += 8;
    }
    buf[i..i + 4].copy_from_slice(&state.pad);
    i += 4;
    buf[i] = count as u8;
    i += 1;
    for b in &state.boxes[..count] {
        buf[i..i + 2].copy_from_slice(&b.rect.x.to_le_bytes());
        buf[i + 2..i + 4].copy_from_slice(&b.rect.y.to_le_bytes());
        buf[i + 4..i + 6].copy_from_slice(&b.rect.w.to_le_bytes());
        buf[i + 6..i + 8].copy_from_slice(&b.rect.h.to_le_bytes());
        buf[i + 8] = b.kind;
        i += 9;
    }
    Some(i)
}

pub fn decode_xray_payload(payload: &[u8]) -> Option<XrayState> {
    if payload.len() < 22 {
        return None;
    }
    let mut state = XrayState::empty();
    state.flags = payload[0];
    let read_rect = |off: usize| -> XrayRect {
        XrayRect {
            x: i16::from_le_bytes([payload[off], payload[off + 1]]),
            y: i16::from_le_bytes([payload[off + 2], payload[off + 3]]),
            w: u16::from_le_bytes([payload[off + 4], payload[off + 5]]),
            h: u16::from_le_bytes([payload[off + 6], payload[off + 7]]),
        }
    };
    state.selected = read_rect(1);
    state.hovered = read_rect(9);
    state.pad.copy_from_slice(&payload[17..21]);
    let count = usize::from(payload[21]).min(MAX_XRAY_BOXES);
    let expected = 22 + count * 9;
    if payload.len() < expected {
        return None;
    }
    state.box_count = count as u8;
    let mut off = 22;
    for slot in state.boxes.iter_mut().take(count) {
        *slot = XrayBox {
            rect: read_rect(off),
            kind: payload[off + 8],
        };
        off += 9;
    }
    Some(state)
}

/// Encode a `MSG_SET_COLOR_TOKEN` payload: `[r, g, b, a, name_len, name_utf8...]`.
pub fn encode_color_token_payload(name: &str, rgba: [u8; 4], out: &mut [u8]) -> Option<usize> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || out.len() < 5 + bytes.len() {
        return None;
    }
    out[0..4].copy_from_slice(&rgba);
    out[4] = bytes.len() as u8;
    out[5..5 + bytes.len()].copy_from_slice(bytes);
    Some(5 + bytes.len())
}

/// Decode a `MSG_SET_COLOR_TOKEN` payload into `(token_name, [r, g, b, a])`.
pub fn decode_color_token_payload(payload: &[u8]) -> Option<(&str, [u8; 4])> {
    if payload.len() < 6 {
        return None;
    }
    let rgba = [payload[0], payload[1], payload[2], payload[3]];
    let len = usize::from(payload[4]);
    if len == 0 || payload.len() < 5 + len {
        return None;
    }
    let name = core::str::from_utf8(&payload[5..5 + len]).ok()?;
    Some((name, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cobs_roundtrip_with_zeros() {
        let input = [0x01, 0x00, 0xAB, 0x00, 0x00, 0xFF, 0x42];
        let mut encoded = [0u8; MAX_ENCODED_FRAME];
        let mut decoded = [0u8; MAX_DECODED_FRAME];
        let enc_len = cobs_encode_frame(MSG_MODULE_CHUNK, &input, &mut encoded).expect("encode");
        assert!(encoded[..enc_len - 1].iter().all(|&b| b != 0));
        assert_eq!(encoded[enc_len - 1], 0);
        let (msg_type, payload) =
            cobs_decode_frame(&encoded[..enc_len - 1], &mut decoded).expect("decode");
        assert_eq!(msg_type, MSG_MODULE_CHUNK);
        assert_eq!(payload, &input);
    }

    #[test]
    fn crc_functions_are_deterministic() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc16(b"123456789"), 0x29B1);
    }

    #[test]
    fn xray_state_roundtrip() {
        let mut state = XrayState::empty();
        state.flags = XRAY_FLAG_ENABLED | XRAY_FLAG_ALL_BOXES;
        state.selected = XrayRect {
            x: 10,
            y: 20,
            w: 48,
            h: 24,
        };
        state.pad = [2, 4, 2, 4];
        state.box_count = 1;
        state.boxes[0] = XrayBox {
            rect: XrayRect {
                x: 4,
                y: 8,
                w: 120,
                h: 32,
            },
            kind: 2,
        };

        let mut buf = [0u8; MAX_DECODED_FRAME];
        let len = encode_xray_payload(&state, &mut buf).expect("encode xray");
        let parsed = decode_xray_payload(&buf[..len]).expect("decode xray");
        assert_eq!(parsed, state);
    }

    #[test]
    fn color_token_payload_roundtrip() {
        let mut buf = [0u8; MAX_DECODED_FRAME];
        let len =
            encode_color_token_payload("Success", [0x22, 0x98, 0xFF, 0xFF], &mut buf).expect("enc");
        let (name, rgba) = decode_color_token_payload(&buf[..len]).expect("dec");
        assert_eq!(name, "Success");
        assert_eq!(rgba, [0x22, 0x98, 0xFF, 0xFF]);
    }
}
