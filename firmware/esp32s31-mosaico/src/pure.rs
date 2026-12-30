//! Hardware-independent algorithms shared between `esp32s31-mosaico` firmware and host tests.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use mirui::{
    app::power::PowerLevel,
    audio::{SPECTRUM_BANDS, perceptual_volume_db_half},
    core::storage::StorageError,
    prelude::{Fixed, PhysicalRect},
    surface::{DisplayRotation, cie1931_lightness_to_u8_clamped},
};

/// Zero-alloc, zero-float 8-band octave analyzer for live microphone input.
pub struct MicSpectrum {
    lp: [i32; SPECTRUM_BANDS],
    acc: [u32; SPECTRUM_BANDS],
    smoothed: [u8; SPECTRUM_BANDS],
    peak_acc: u32,
    level: u8,
    block_samples: u16,
    block_size: u16,
    packed: u64,
}

impl MicSpectrum {
    pub const fn new(sample_rate: u32) -> Self {
        let block = (sample_rate / 40) as u16;
        Self {
            lp: [0; SPECTRUM_BANDS],
            acc: [0; SPECTRUM_BANDS],
            smoothed: [0; SPECTRUM_BANDS],
            peak_acc: 0,
            level: 0,
            block_samples: 0,
            block_size: if block == 0 { 1 } else { block },
            packed: 0,
        }
    }

    pub fn reset(&mut self) {
        self.lp = [0; SPECTRUM_BANDS];
        self.acc = [0; SPECTRUM_BANDS];
        self.smoothed = [0; SPECTRUM_BANDS];
        self.peak_acc = 0;
        self.level = 0;
        self.block_samples = 0;
        self.packed = 0;
    }

    #[inline]
    pub const fn level(&self) -> u8 {
        self.level
    }

    #[inline]
    pub const fn packed(&self) -> u64 {
        self.packed
    }

    #[inline]
    pub fn push(&mut self, sample: i16) {
        let x = i32::from(sample);
        let mag = x.unsigned_abs();
        if mag > self.peak_acc {
            self.peak_acc = mag;
        }
        let mut prev_lp = 0i32;
        for band in 0..SPECTRUM_BANDS {
            let shift = (SPECTRUM_BANDS - band) as u32;
            let state = self.lp[band];
            let diff = x - state;
            let step = if diff > 0 {
                (diff >> shift).max(1)
            } else if diff < 0 {
                -((-diff) >> shift).max(1)
            } else {
                0
            };
            let next = state + step;
            self.lp[band] = next;
            let val = if band == 0 {
                next.unsigned_abs()
            } else {
                (next - prev_lp).unsigned_abs()
            };
            if val > self.acc[band] {
                self.acc[band] = val;
            }
            prev_lp = next;
        }
        self.block_samples += 1;
        if self.block_samples >= self.block_size {
            self.block_samples = 0;
            for band in 0..SPECTRUM_BANDS {
                let gain = 2 + (band as u32 / 2);
                let raw = ((self.acc[band].saturating_mul(gain)) >> 6).min(255) as u8;
                let prev = self.smoothed[band];
                self.smoothed[band] = if raw >= prev {
                    raw
                } else {
                    prev.saturating_sub(((prev - raw) >> 2).max(5)).max(raw)
                };
                self.acc[band] = 0;
            }
            let raw_lvl = (self.peak_acc >> 6).min(255) as u8;
            self.level = if raw_lvl >= self.level {
                raw_lvl
            } else {
                self.level
                    .saturating_sub(((self.level - raw_lvl) >> 2).max(5))
                    .max(raw_lvl)
            };
            self.peak_acc = 0;
            self.packed = u64::from_le_bytes(self.smoothed);
        }
    }
}

/// Linear-interpolating fixed-point playback cursor for PSRAM microphone recordings
/// with a pure-integer 1st-order DC blocker (~15 Hz cutoff @ 24 kHz) and smooth
/// fade-in / fade-out envelope (~5.3 ms) so start, stop, and MEMS mic DC bias never click.
pub struct MicPlayback {
    pub active: bool,
    idx: usize,
    phase_fp: u32,
    step_fp: u32,
    dc_lp_q8: i32,
    out_pos: usize,
    out_len: usize,
}

impl MicPlayback {
    const FADE_SAMPLES: usize = 128;

    pub const fn idle() -> Self {
        Self {
            active: false,
            idx: 0,
            phase_fp: 0,
            step_fp: 1 << 16,
            dc_lp_q8: 0,
            out_pos: 0,
            out_len: 0,
        }
    }

    pub fn start(&mut self, rate: Fixed, pcm: &[i16]) {
        if pcm.is_empty() {
            self.active = false;
            self.out_pos = 0;
            self.out_len = 0;
            return;
        }
        // `Fixed` is Q24.8 (SCALE = 256), so shifting left by 8 converts cleanly to Q16.16 step
        // (1.0x -> 65536, 0.25x -> 16384, 4.0x -> 262144).
        let step = ((rate
            .clamp(Fixed::from_ratio(1, 4), Fixed::from_int(4))
            .to_bits() as u32)
            << 8)
            .max(1 << 14);
        // Pre-seed the DC tracker from the opening window so MEMS mic DC offset is removed
        // from sample 0 instead of thumping while the high-pass filter settles.
        let seed_n = pcm.len().min(256);
        let sum: i64 = pcm[..seed_n].iter().map(|&s| i64::from(s)).sum();
        let mean_q8 = ((sum << 8) / seed_n as i64) as i32;
        let out_len = (((pcm.len() as u64) << 16).div_ceil(u64::from(step))) as usize;

        self.idx = 0;
        self.phase_fp = 0;
        self.step_fp = step;
        self.dc_lp_q8 = mean_q8;
        self.out_pos = 0;
        self.out_len = out_len.max(1);
        self.active = true;
    }

    #[inline]
    pub const fn step_fp(&self) -> u32 {
        self.step_fp
    }

    #[inline]
    pub fn next_sample(&mut self, pcm: &[i16]) -> Option<i16> {
        if !self.active || self.idx >= pcm.len() {
            self.active = false;
            return None;
        }
        let a = i32::from(pcm[self.idx]);
        let b = if self.idx + 1 < pcm.len() {
            i32::from(pcm[self.idx + 1])
        } else {
            a
        };
        let frac = i64::from(self.phase_fp & 0xFFFF);
        let interp = a + (((i64::from(b - a) * frac) >> 16) as i32);

        // 1st-order DC-blocking high-pass filter: lp += (x - lp) / 256, y = x - lp.
        let x_q8 = interp << 8;
        self.dc_lp_q8 = self.dc_lp_q8.saturating_add((x_q8 - self.dc_lp_q8) >> 8);
        let ac = (x_q8 - self.dc_lp_q8) >> 8;

        // Smooth linear fade-in & fade-out envelope (zero click on start and end).
        let fade = Self::FADE_SAMPLES.min(self.out_len / 2);
        let shaped = if fade > 0 {
            let env_in = self.out_pos.min(fade);
            let rem = self.out_len.saturating_sub(self.out_pos + 1);
            let env_out = rem.min(fade);
            let env = env_in.min(env_out) as i32;
            (ac * env) / (fade as i32)
        } else {
            ac
        };
        let out = shaped.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;

        self.out_pos = self.out_pos.saturating_add(1);
        self.phase_fp = self.phase_fp.saturating_add(self.step_fp);
        let adv = (self.phase_fp >> 16) as usize;
        self.phase_fp &= 0xFFFF;
        self.idx = self.idx.saturating_add(adv);
        if self.idx >= pcm.len() {
            self.active = false;
        }
        Some(out)
    }
}

/// Target-independent snapshot of microphone control fields for [`plan_mic_sync`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicSyncState {
    pub listening: bool,
    pub recording: bool,
    pub clear_seq: u32,
    pub play_seq: u32,
}

/// Side effects to apply when reconciling a new [`MicSyncState`] against the previous state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicSyncActions {
    pub stop_playback: bool,
    pub clear_pcm: bool,
    pub start_recording: bool,
    pub start_playback: bool,
    pub want_rx: bool,
}

/// Pure transition table for [`Speaker::sync_mic`].
///
/// Guarantees:
/// - Stopping recording (`recording: true -> false`) preserves the captured PCM buffer so the
///   same module can play it back next.
/// - Mounting a fresh module (whose sequence counters reset to `0`) NEVER triggers unsolicited
///   speaker playback even if the previous module had `play_seq > 0` and retained PCM samples;
///   instead it stops active playback cleanly.
pub const fn plan_mic_sync(prev: MicSyncState, ctl: MicSyncState, has_pcm: bool) -> MicSyncActions {
    let clear_requested = ctl.clear_seq != 0 && ctl.clear_seq != prev.clear_seq;
    let play_reset = ctl.play_seq == 0 && prev.play_seq != 0;
    let clear_reset = ctl.clear_seq == 0 && prev.clear_seq != 0;
    let start_recording = ctl.recording && !prev.recording;
    let clear_pcm = clear_requested || play_reset || clear_reset || start_recording;
    let stop_playback = clear_pcm;
    let start_playback =
        !clear_pcm && ctl.play_seq != 0 && ctl.play_seq != prev.play_seq && has_pcm;
    MicSyncActions {
        stop_playback,
        clear_pcm,
        start_recording,
        start_playback,
        want_rx: ctl.listening || ctl.recording,
    }
}

/// Compare two wrapping A/B ping-pong generation IDs; returns `true` when `gb` is newer or equal.
#[inline]
pub const fn is_gen_newer_or_eq(gb: u32, ga: u32) -> bool {
    (gb.wrapping_sub(ga) as i32) >= 0
}

/// Encode a KV persistence map into a bounded byte blob.
pub fn encode_kv_map(
    map: &BTreeMap<String, Vec<u8>>,
    max_bytes: usize,
) -> Result<Vec<u8>, StorageError> {
    let mut out = Vec::new();
    let count = u32::try_from(map.len()).map_err(|_| StorageError::Capacity)?;
    out.extend_from_slice(&count.to_le_bytes());
    for (k, v) in map {
        let kb = k.as_bytes();
        let klen = u16::try_from(kb.len()).map_err(|_| StorageError::Capacity)?;
        let vlen = u32::try_from(v.len()).map_err(|_| StorageError::Capacity)?;
        let needed = out
            .len()
            .checked_add(2)
            .and_then(|n| n.checked_add(kb.len()))
            .and_then(|n| n.checked_add(4))
            .and_then(|n| n.checked_add(v.len()))
            .ok_or(StorageError::Capacity)?;
        if needed > max_bytes {
            return Err(StorageError::Capacity);
        }
        out.extend_from_slice(&klen.to_le_bytes());
        out.extend_from_slice(kb);
        out.extend_from_slice(&vlen.to_le_bytes());
        out.extend_from_slice(v);
    }
    Ok(out)
}

/// Safely decode a KV blob using checked arithmetic (immune to 32-bit `usize` wraparound).
pub fn decode_kv_map(blob: &[u8], out: &mut BTreeMap<String, Vec<u8>>) {
    let Some(hdr) = blob.get(0..4) else {
        return;
    };
    let count = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let mut pos = 4usize;
    for _ in 0..count {
        let Some(klen_end) = pos.checked_add(2) else {
            break;
        };
        let Some(klen_bytes) = blob.get(pos..klen_end) else {
            break;
        };
        let klen = u16::from_le_bytes([klen_bytes[0], klen_bytes[1]]) as usize;
        pos = klen_end;

        let Some(key_end) = pos.checked_add(klen) else {
            break;
        };
        let Some(key_bytes) = blob.get(pos..key_end) else {
            break;
        };
        let Ok(key) = core::str::from_utf8(key_bytes) else {
            break;
        };
        pos = key_end;

        let Some(vlen_end) = pos.checked_add(4) else {
            break;
        };
        let Some(vlen_bytes) = blob.get(pos..vlen_end) else {
            break;
        };
        let vlen = u32::from_le_bytes([vlen_bytes[0], vlen_bytes[1], vlen_bytes[2], vlen_bytes[3]])
            as usize;
        pos = vlen_end;

        let Some(val_end) = pos.checked_add(vlen) else {
            break;
        };
        let Some(val_bytes) = blob.get(pos..val_end) else {
            break;
        };
        out.insert(String::from(key), val_bytes.to_vec());
        pos = val_end;
    }
}

/// Sensirion SHT4x / Asair AHT30 CRC-8 (polynomial `0x31`, init `0xFF`).
pub const fn sht4x_crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0xFFu8;
    let mut i = 0;
    while i < bytes.len() {
        crc ^= bytes[i];
        let mut bit = 0;
        while bit < 8 {
            crc = if (crc & 0x80) != 0 {
                (crc << 1) ^ 0x31
            } else {
                crc << 1
            };
            bit += 1;
        }
        i += 1;
    }
    crc
}

/// CRC-16/MODBUS (reflected polynomial `0xA001`, init `0xFFFF`), used by ESP-Mosaico AT24C02 V1 EEPROMs.
pub const fn crc16_modbus(bytes: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    let mut i = 0;
    while i < bytes.len() {
        crc ^= bytes[i] as u16;
        let mut bit = 0;
        while bit < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
            bit += 1;
        }
        i += 1;
    }
    crc
}

/// Parse an official ESP-Mosaico V1 AT24C02 expansion-module descriptor header (`0x36` bytes).
///
/// Format (`esp-mosaico-bsp/components/mosaico_module_mgr`):
/// - `0x00..0x03`: ASCII magic `"ESP"`
/// - `0x03`: `board_type` (`mosaico_board_type_t`)
/// - `0x04..0x06`: `board_id` (`u16` LE)
/// - `0x14..0x34`: ASCII `board_name` (32 bytes, NUL/0xFF padded)
/// - `0x34..0x36`: CRC-16/MODBUS (`u16` LE) over `raw[0x00..0x34]`
pub fn parse_mosaico_eeprom_v1(raw: &[u8]) -> Option<(u8, u16)> {
    if raw.len() < 0x36 || &raw[0..3] != b"ESP" {
        return None;
    }
    let expected_crc = u16::from_le_bytes([raw[0x34], raw[0x35]]);
    if crc16_modbus(&raw[0..0x34]) != expected_crc {
        return None;
    }
    let board_type = raw[0x03];
    let board_id = u16::from_le_bytes([raw[0x04], raw[0x05]]);
    Some((board_type, board_id))
}

/// Extract the printable ASCII `board_name` (`0x14..0x34`) from an ESP-Mosaico V1 EEPROM header.
pub fn extract_eeprom_board_name(raw: &[u8]) -> &str {
    let Some(field) = raw.get(0x14..0x34) else {
        return "";
    };
    let end = field
        .iter()
        .position(|&b| b == 0 || b == 0xFF || !b.is_ascii_graphic() && b != b' ')
        .unwrap_or(field.len());
    core::str::from_utf8(&field[..end]).unwrap_or("").trim()
}

/// 2x10P pin-header expansion slot debouncer with 5-miss detach hysteresis (2.5 s at 2 Hz).
///
/// - Any valid module detection latches immediately and clears the absence streak.
/// - Transient I2C NACKs while attached require `ABSENT_THRESHOLD` consecutive misses
///   before declaring the slot empty, eliminating hot-plug flicker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotDebouncer<K: Copy + Eq> {
    stable_kind: K,
    stable_id: u16,
    empty_kind: K,
    absent_streak: u8,
}

impl<K: Copy + Eq> SlotDebouncer<K> {
    pub const ABSENT_THRESHOLD: u8 = 5;

    pub const fn new(empty_kind: K) -> Self {
        Self {
            stable_kind: empty_kind,
            stable_id: 0,
            empty_kind,
            absent_streak: 0,
        }
    }

    pub fn update(&mut self, probed_kind: K, probed_id: u16) -> (K, u16, bool) {
        let prev = (self.stable_kind, self.stable_id);
        if probed_kind != self.empty_kind {
            self.absent_streak = 0;
            self.stable_kind = probed_kind;
            self.stable_id = probed_id;
        } else if self.stable_kind != self.empty_kind {
            self.absent_streak = self.absent_streak.saturating_add(1);
            if self.absent_streak >= Self::ABSENT_THRESHOLD {
                self.absent_streak = 0;
                self.stable_kind = self.empty_kind;
                self.stable_id = 0;
            }
        }
        let changed = (self.stable_kind, self.stable_id) != prev;
        (self.stable_kind, self.stable_id, changed)
    }

    pub const fn current(&self) -> (K, u16) {
        (self.stable_kind, self.stable_id)
    }
}

/// Decode a 7-byte AHT30 measurement response (`[status, rh19..12, rh11..4, rh3..0|t19..16, t15..8, t7..0, crc8]`).
/// Returns `Some((temp_c10, hum_p10))` when not busy and CRC-8 matches.
pub fn parse_aht30_sample(raw: &[u8; 7]) -> Option<(i16, u16)> {
    if (raw[0] & 0x80) != 0 || sht4x_crc8(&raw[0..6]) != raw[6] {
        return None;
    }
    let rh_raw = (u32::from(raw[1]) << 12) | (u32::from(raw[2]) << 4) | u32::from(raw[3] >> 4);
    let t_raw = (u32::from(raw[3] & 0x0F) << 16) | (u32::from(raw[4]) << 8) | u32::from(raw[5]);
    // RH(%) = rh_raw / 2^20 * 100 => tenths of %RH
    let hum_p10 = (((u64::from(rh_raw) * 1000) >> 20) as u32).min(1000) as u16;
    // T(°C) = t_raw / 2^20 * 200 - 50 => tenths of °C
    let temp_c10 = ((((u64::from(t_raw) * 2000) >> 20) as i32) - 500).clamp(-400, 1250) as i16;
    Some((temp_c10, hum_p10))
}

/// Scale an RGB color by overall brightness (`0..=255`) and pack into WS2812 wire order `[G, R, B]`.
#[inline]
pub const fn scale_ws2812_grb(r: u8, g: u8, b: u8, brightness: u8) -> [u8; 3] {
    let br = brightness as u16;
    let sr = ((r as u16 * br + 127) / 255) as u8;
    let sg = ((g as u16 * br + 127) / 255) as u8;
    let sb = ((b as u16 * br + 127) / 255) as u8;
    [sg, sr, sb]
}

/// Normalize an ESP32-S31 single-ended SAR ADC reading from the Interaction Module's GL5506
/// photoresistor into `0..=1000`.
///
/// Mirrors Espressif `mosaico_module_interact.c`: on ESP32-S31's differential SAR, even ADC
/// channels (such as `ADC1_CH4` = `GPIO46` on right slot `H1`) are N-side inputs whose raw code
/// **decreases** from `ZERO_CODE = 2196` down toward `0` as voltage rises, while odd channels
/// (such as `ADC2_CH3` = `GPIO53` on left slot `H2`) are P-side inputs whose raw code increases
/// from `2196` up toward `HIGH_CODE = 4393`.
#[inline]
pub const fn normalize_s31_ldr_adc(raw: u16, n_side: bool) -> u16 {
    const ZERO_CODE: u32 = 2196;
    const HIGH_CODE: u32 = 4393;
    let r = raw as u32;
    let (level, span) = if n_side {
        (ZERO_CODE.saturating_sub(r), ZERO_CODE)
    } else {
        (r.saturating_sub(ZERO_CODE), HIGH_CODE - ZERO_CODE)
    };
    let scaled = (level * 1000 + span / 2) / span;
    if scaled > 1000 { 1000 } else { scaled as u16 }
}

/// Encode one standard 38 kHz NEC IR frame (`address`, `command`, with bitwise inverses) into
/// 34 `(high_us, low_us)` pulse pairs matching Espressif `mosaico_module_interact.c`.
pub const fn encode_ir_nec_frame(address: u8, command: u8) -> [(u16, u16); 34] {
    let mut out = [(0u16, 0u16); 34];
    out[0] = (9000, 4500);
    let words: [u16; 2] = [
        (address as u16) | (((!address) as u16) << 8),
        (command as u16) | (((!command) as u16) << 8),
    ];
    let mut idx = 1usize;
    let mut w = 0usize;
    while w < 2 {
        let mut bit = 0u32;
        while bit < 16 {
            let one = ((words[w] >> bit) & 1) != 0;
            out[idx] = (560, if one { 1690 } else { 560 });
            idx += 1;
            bit += 1;
        }
        w += 1;
    }
    out[33] = (560, 560);
    out
}

/// Pure integer BT.601 studio-swing YUV -> little-endian RGB565 conversion for DVP camera
/// frames, using zero-bias channel rounding (`(c * max + 127) / 255`) so neutral grays do not
/// accumulate the systematic `+2..+4` green tint caused by bit-truncating 5-bit R/B vs 6-bit G.
#[inline]
pub const fn yuv_to_rgb565_le(y: u8, u: u8, v: u8) -> [u8; 2] {
    let c = (y as i32) - 16;
    let d = (u as i32) - 128;
    let e = (v as i32) - 128;
    let r = (298 * c + 409 * e + 128) >> 8;
    let g = (298 * c - 100 * d - 208 * e + 128) >> 8;
    let b = (298 * c + 516 * d + 128) >> 8;
    let r = if r < 0 {
        0
    } else if r > 255 {
        255
    } else {
        r
    } as u32;
    let g = if g < 0 {
        0
    } else if g > 255 {
        255
    } else {
        g
    } as u32;
    let b = if b < 0 {
        0
    } else if b > 255 {
        255
    } else {
        b
    } as u32;
    let r5 = ((r * 31 + 127) / 255) as u16;
    let g6 = ((g * 63 + 127) / 255) as u16;
    let b5 = ((b * 31 + 127) / 255) as u16;
    let px = (r5 << 11) | (g6 << 5) | b5;
    px.to_le_bytes()
}

/// Pure-integer, zero-allocation bounded neutral-zone grey-world AWB chroma tracker for
/// YUV422 (`SC101IOT`) camera frames.
///
/// Estimates residual chroma cast `(du, dv)` strictly from well-exposed near-neutral pixels
/// (`48 <= Y <= 220`, `|U - 128| <= 24`, `|V - 128| <= 24`), IIR-smooths the offset in Q4,
/// and clamps the applied correction to `[-12..=12]` chroma units. Vivid saturated scenes
/// are excluded from the estimate so colored objects never induce opposite color casts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UyvyAwbState {
    u_bias_q4: i16,
    v_bias_q4: i16,
}

impl UyvyAwbState {
    pub const MAX_BIAS: i32 = 12;
    const MAX_BIAS_Q4: i32 = Self::MAX_BIAS << 4;

    pub const fn new() -> Self {
        Self {
            u_bias_q4: 0,
            v_bias_q4: 0,
        }
    }

    pub fn reset(&mut self) {
        self.u_bias_q4 = 0;
        self.v_bias_q4 = 0;
    }

    /// Current integer chroma bias `(u_bias, v_bias)` to subtract from raw `(U, V)`.
    #[inline]
    pub const fn bias(&self) -> (i8, i8) {
        const fn round_q4(q: i16) -> i8 {
            let v = if q >= 0 {
                (q + 8) >> 4
            } else {
                -((-q + 8) >> 4)
            };
            v as i8
        }
        (round_q4(self.u_bias_q4), round_q4(self.v_bias_q4))
    }

    /// Update the Q4 smoothed chroma bias from one frame's neutral-zone sums.
    pub fn update(&mut self, sum_u_err: i32, sum_v_err: i32, neutral_count: u32, total_count: u32) {
        if total_count == 0 {
            return;
        }
        // Require at least ~16% of the frame to lie inside the neutral zone before tracking;
        // otherwise gently relax bias back toward zero so saturated close-ups stay vivid.
        let (target_u_q4, target_v_q4) = if neutral_count.saturating_mul(6) >= total_count {
            let n = i64::from(neutral_count);
            let max_q4 = i64::from(Self::MAX_BIAS_Q4);
            let tu = ((i64::from(sum_u_err) * 16) / n).clamp(-max_q4, max_q4) as i32;
            let tv = ((i64::from(sum_v_err) * 16) / n).clamp(-max_q4, max_q4) as i32;
            (tu, tv)
        } else {
            (0, 0)
        };
        let step = |cur: i16, target: i32| -> i16 {
            let diff = target - i32::from(cur);
            let delta = if diff > 0 {
                (diff >> 2).max(1)
            } else if diff < 0 {
                -((-diff) >> 2).max(1)
            } else {
                0
            };
            (i32::from(cur) + delta).clamp(-Self::MAX_BIAS_Q4, Self::MAX_BIAS_Q4) as i16
        };
        self.u_bias_q4 = step(self.u_bias_q4, target_u_q4);
        self.v_bias_q4 = step(self.v_bias_q4, target_v_q4);
    }
}

/// Center-crop the `480x480` square (`x in 80..560`) from a `640x480` little-endian RGB565
/// camera frame, downsample 3x3, and rotate 90° CCW (left) into an upright 1:1 square
/// `160x160` RGB565 texture (`dst.len() >= 51200`).
///
/// When `mirror_x` is `true` (front/selfie mode), flips horizontally so user movement matches
/// the preview like a mirror; when `false` (rear/world mode), preserves natural world orientation.
pub fn downsample_rgb565_640x480_ccw90_160x160(src: &[u8], dst: &mut [u8], mirror_x: bool) {
    const SRC_W: usize = 640;
    const CROP_X0: usize = 80;
    const DST_N: usize = 160;
    if src.len() < SRC_W * 480 * 2 || dst.len() < DST_N * DST_N * 2 {
        return;
    }
    // Iterate source rows sequentially (`sy = dx * 3`) so PSRAM reads stay linear while writes
    // scatter into the small L1-cache-resident 50 KiB `dst` buffer.
    for dx in 0..DST_N {
        let row_off = (dx * 3) * SRC_W * 2;
        let dst_x = if mirror_x { DST_N - 1 - dx } else { dx };
        for dy in 0..DST_N {
            let sx = CROP_X0 + (DST_N - 1 - dy) * 3;
            let off = row_off + sx * 2;
            let dst_off = (dy * DST_N + dst_x) * 2;
            dst[dst_off] = src[off];
            dst[dst_off + 1] = src[off + 1];
        }
    }
}

/// Center-crop the `480x480` square (`x in 80..560`) from a `640x480` UYVY (YUV422) camera
/// frame, downsample 3x3, and rotate 90° CCW (left) into an upright 1:1 square `160x160`
/// little-endian RGB565 texture (`dst.len() >= 51200`).
///
/// When `mirror_x` is `true` (front/selfie mode), flips horizontally so user movement matches
/// the preview like a mirror; when `false` (rear/world mode), preserves natural world orientation.
/// When `awb` is `Some`, applies its current bounded grey-world chroma bias and updates the
/// tracker from the frame's well-exposed near-neutral pixels in the same single pass.
pub fn downsample_uyvy_640x480_to_rgb565_ccw90_160x160(
    src: &[u8],
    dst: &mut [u8],
    mirror_x: bool,
    awb: Option<&mut UyvyAwbState>,
) {
    const SRC_W: usize = 640;
    const CROP_X0: usize = 80;
    const DST_N: usize = 160;
    if src.len() < SRC_W * 480 * 2 || dst.len() < DST_N * DST_N * 2 {
        return;
    }
    let (u_bias, v_bias) = awb.as_ref().map_or((0i32, 0i32), |s| {
        let (ub, vb) = s.bias();
        (i32::from(ub), i32::from(vb))
    });
    let track_awb = awb.is_some();
    let mut sum_u_err = 0i32;
    let mut sum_v_err = 0i32;
    let mut neutral_count = 0u32;

    for dx in 0..DST_N {
        let row_off = (dx * 3) * SRC_W * 2;
        let dst_x = if mirror_x { DST_N - 1 - dx } else { dx };
        for dy in 0..DST_N {
            let sx = CROP_X0 + (DST_N - 1 - dy) * 3;
            // Every 2 pixels share a 4-byte `[U, Y0, V, Y1]` macropixel starting at `(sx & !1) * 2`.
            let pair = row_off + (sx & !1) * 2;
            let u_raw = src[pair];
            let v_raw = src[pair + 2];
            let y = if (sx & 1) == 0 {
                src[pair + 1]
            } else {
                src[pair + 3]
            };
            if track_awb
                && (48..=220).contains(&y)
                && u_raw.abs_diff(128) <= 24
                && v_raw.abs_diff(128) <= 24
            {
                sum_u_err += i32::from(u_raw) - 128;
                sum_v_err += i32::from(v_raw) - 128;
                neutral_count += 1;
            }
            let u = (i32::from(u_raw) - u_bias).clamp(0, 255) as u8;
            let v = (i32::from(v_raw) - v_bias).clamp(0, 255) as u8;
            let le = yuv_to_rgb565_le(y, u, v);
            let dst_off = (dy * DST_N + dst_x) * 2;
            dst[dst_off] = le[0];
            dst[dst_off + 1] = le[1];
        }
    }
    if let Some(state) = awb {
        state.update(sum_u_err, sum_v_err, neutral_count, (DST_N * DST_N) as u32);
    }
}

#[inline]
pub const fn isqrt_u32(n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Pure fixed-point `atan2(y, x)` in degrees (`-180°..=180°`, ~0.3° accuracy, zero float).
pub fn atan2_deg(y: i32, x: i32) -> Fixed {
    if x == 0 && y == 0 {
        return Fixed::ZERO;
    }
    let ax = x.abs();
    let ay = y.abs();
    let (mn, mx) = if ax < ay { (ax, ay) } else { (ay, ax) };
    let r = Fixed::from_ratio(mn, mx.max(1));
    let mut deg = r * (Fixed::from_int(45) + Fixed::from_ratio(157, 10) * (Fixed::ONE - r));
    if ay > ax {
        deg = Fixed::from_int(90) - deg;
    }
    if x < 0 {
        deg = Fixed::from_int(180) - deg;
    }
    if y < 0 {
        deg = -deg;
    }
    deg
}

/// Map perceptual user volume (`0..=100`, Stevens' Power Law) onto ES8311 DAC
/// register `0x32` (`0.5 dB / LSB`, `0xBF = 0.0 dB`):
/// - `0%`   => `0x00` (hardware soft-mute)
/// - `1%`   => `0x76` (`-36.5 dB`, audible floor above Class-D speaker noise)
/// - `50%`  => `0xB7` (`-4.0 dB`, `-9.5 dB` below max = perceived half-loudness)
/// - `80%`  => `0xC4` (`+2.5 dB`, studio default)
/// - `100%` => `0xCA` (`+5.5 dB`, full clean headroom without hard clipping)
#[inline]
pub const fn es8311_volume_reg(percent: u8) -> u8 {
    match perceptual_volume_db_half(percent, 0x76, 0xCA) {
        Some(reg) => reg as u8,
        None => 0x00,
    }
}

/// Map perceptual user brightness (`0..=255`, CIE 1931 $L^*$) onto CO5300
/// AMOLED register `0x51 WRDISBV` (`6..=255`, keeping panel visibly lit).
/// `128` (`50%`) maps to `~52/255` (`~20%` physical luminance = perceptual midpoint).
#[inline]
pub const fn co5300_brightness_reg(perceptual: u8) -> u8 {
    let clamped = if perceptual == 0 { 1 } else { perceptual };
    cie1931_lightness_to_u8_clamped(clamped, 6)
}

/// Compute the target perceptual lightness ($L^*$, `1..=255`) for
/// `(perceptual, power_level)` before applying the CIE 1931 curve.
/// Clamps readability floors against `perceptual` so `Dimmed` / `Ambient`
/// states can never brighten past the user's active brightness.
#[inline]
pub const fn co5300_power_perceptual(perceptual: u8, level: PowerLevel) -> Option<u8> {
    let p = if perceptual == 0 { 1 } else { perceptual };
    match level {
        PowerLevel::Active => Some(p),
        PowerLevel::Dimmed => {
            let floor = if p < 40 { p } else { 40 };
            let dim = p / 2;
            Some(if dim < floor { floor } else { dim })
        }
        PowerLevel::Ambient => {
            let floor = if p < 24 { p } else { 24 };
            let aod = p / 4;
            Some(if aod < floor { floor } else { aod })
        }
        PowerLevel::Standby | PowerLevel::DeepSleep => None,
    }
}

/// Compute the CIE 1931 linear `0x51 WRDISBV` value for `(perceptual, power_level)`.
#[inline]
pub const fn co5300_power_brightness(perceptual: u8, level: PowerLevel) -> Option<u8> {
    match co5300_power_perceptual(perceptual, level) {
        Some(p) => Some(co5300_brightness_reg(p)),
        None => None,
    }
}

/// Pure integer Q12 (`0..=4096`) cubic ease-out curve `1 - (1 - t)^3` for zero-float,
/// zero-alloc boot animation choreography.
#[inline]
pub const fn splash_ease_out_cubic_q12(t_ms: u32, start_ms: u32, dur_ms: u32) -> u16 {
    if t_ms <= start_ms {
        return 0;
    }
    if dur_ms == 0 || t_ms >= start_ms.saturating_add(dur_ms) {
        return 4096;
    }
    let elapsed = (t_ms - start_ms) as u64;
    let p = (elapsed * 4096) / (dur_ms as u64);
    let u = 4096 - p;
    let u2 = (u * u) >> 12;
    let u3 = (u2 * u) >> 12;
    (4096 - u3) as u16
}

/// Pure integer Q12 ease-out-back spring curve (`0 -> ~4460 -> 4096`, subtle +9% overshoot)
/// for the optical iris bloom on the `mirui` boot emblem.
#[inline]
pub const fn splash_ease_out_back_q12(t_ms: u32, start_ms: u32, dur_ms: u32) -> i32 {
    if t_ms <= start_ms {
        return 0;
    }
    if dur_ms == 0 || t_ms >= start_ms.saturating_add(dur_ms) {
        return 4096;
    }
    // Standard back-out: `1 + c3 * (t - 1)^3 + c1 * (t - 1)^2` with gentle c1 = 1.45 (~5939/4096),
    // c3 = c1 + 1 = 2.45 (~10035/4096), producing a refined ~+9% spring settle without bounce jitter.
    let elapsed = (t_ms - start_ms) as i64;
    let p = (elapsed * 4096) / (dur_ms as i64);
    let u = p - 4096; // negative in [-4096, 0]
    let u2 = (u * u) >> 12; // positive in [0, 4096]
    let u3 = (u2 * u) >> 12; // negative in [-4096, 0]
    let c1: i64 = 5939;
    let c3: i64 = 10035;
    let val = 4096 + ((c3 * u3) >> 12) + ((c1 * u2) >> 12);
    if val < 0 { 0 } else { val as i32 }
}

/// Pure integer cubic ease-out opacity ramp (`0..=255`).
#[inline]
pub const fn splash_ramp_u8(t_ms: u32, start_ms: u32, dur_ms: u32) -> u8 {
    let q = splash_ease_out_cubic_q12(t_ms, start_ms, dur_ms) as u32;
    ((q * 255 + 2048) >> 12) as u8
}

/// Gentle quadratic breathing opacity (`132..=255`) over a 2400 ms period for standby LED jewel.
#[inline]
pub const fn splash_breathe_alpha(phase_ms: u32) -> u8 {
    const PERIOD: u32 = 2400;
    const HALF: u32 = PERIOD / 2;
    let p = phase_ms % PERIOD;
    let tri = if p < HALF { p } else { PERIOD - p }; // 0..=1200
    // Smoothstep-like S-curve in [0..=4096]: `3t^2 - 2t^3`.
    let t = ((tri as u64) * 4096) / (HALF as u64);
    let t2 = (t * t) >> 12;
    let t3 = (t2 * t) >> 12;
    let s = (3 * t2).saturating_sub(2 * t3);
    (132 + ((s * 123 + 2048) >> 12)) as u8
}

/// Maximum number of disjoint horizontal Y bands streamed by a single Core 1 QSPI flush.
pub const MAX_FLUSH_Y_BANDS: usize = 4;

/// 2-pixel-aligned full-width panel horizontal band `[y0..y1)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelYBand {
    pub y0: u16,
    pub y1: u16,
}

impl PanelYBand {
    pub const EMPTY: Self = Self { y0: 0, y1: 0 };

    #[inline]
    pub const fn height(self) -> u16 {
        self.y1.saturating_sub(self.y0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.y0 >= self.y1
    }
}

/// Project dirty logical-surface rectangles into physical panel coordinates, 2-pixel-align
/// their vertical spans (`y0 & !1 .. ((y1 + 1) & !1).min(panel_h)`), sort and coalesce
/// overlapping or adjacent bands, and collapse the smallest inter-band gap until at most
/// [`MAX_FLUSH_Y_BANDS`] (4) disjoint bands remain. Performs zero heap allocations.
pub fn merge_panel_y_bands(
    rects: &[PhysicalRect],
    rotation: DisplayRotation,
    panel_w: u16,
    panel_h: u16,
) -> ([PanelYBand; MAX_FLUSH_Y_BANDS], usize) {
    let mut buf = [PanelYBand::EMPTY; 17];
    let mut len = 0usize;

    let collapse_smallest_gap = |bands: &mut [PanelYBand], n: &mut usize| {
        if *n <= 1 {
            return;
        }
        let mut best_i = 0usize;
        let mut best_gap = u16::MAX;
        for i in 0..(*n - 1) {
            let gap = bands[i + 1].y0.saturating_sub(bands[i].y1);
            if gap < best_gap {
                best_gap = gap;
                best_i = i;
            }
        }
        bands[best_i].y1 = bands[best_i].y1.max(bands[best_i + 1].y1);
        for j in (best_i + 1)..(*n - 1) {
            bands[j] = bands[j + 1];
        }
        *n -= 1;
    };

    for &rect in rects {
        let Some(panel_area) = rotation.rotate_physical_rect(rect, panel_w, panel_h) else {
            continue;
        };
        let y0 = panel_area.y() & !1;
        let y1_raw = u32::from(panel_area.y()) + u32::from(panel_area.height());
        let y1 = (((y1_raw + 1) & !1).min(u32::from(panel_h))) as u16;
        if y0 >= y1 {
            continue;
        }
        if len == buf.len() {
            collapse_smallest_gap(&mut buf, &mut len);
        }
        let mut pos = len;
        while pos > 0 && buf[pos - 1].y0 > y0 {
            buf[pos] = buf[pos - 1];
            pos -= 1;
        }
        buf[pos] = PanelYBand { y0, y1 };
        len += 1;

        let mut write = 0usize;
        for read in 1..len {
            if buf[read].y0 <= buf[write].y1 {
                buf[write].y1 = buf[write].y1.max(buf[read].y1);
            } else {
                write += 1;
                buf[write] = buf[read];
            }
        }
        len = write + 1;
    }

    while len > MAX_FLUSH_Y_BANDS {
        collapse_smallest_gap(&mut buf, &mut len);
    }

    let mut out = [PanelYBand::EMPTY; MAX_FLUSH_Y_BANDS];
    out[..len].copy_from_slice(&buf[..len]);
    (out, len)
}

/// Fair round-robin selector for bounded single-transaction I2C sensor polling.
///
/// Starting from `cursor`, returns `Some((chosen_slot, next_cursor))` for the first due
/// slot in `due`, preventing a faster sensor (e.g. 25 Hz IMU) from starving slower sensors
/// (e.g. BMM150 compass or BQ27220 battery gauge) when polled at a capped cadence.
#[inline]
pub const fn pick_due_sensor_slot<const N: usize>(cursor: u8, due: [bool; N]) -> Option<(u8, u8)> {
    if N == 0 {
        return None;
    }
    let start = (cursor as usize) % N;
    let mut step = 0usize;
    while step < N {
        let idx = (start + step) % N;
        if due[idx] {
            return Some((idx as u8, ((idx + 1) % N) as u8));
        }
        step += 1;
    }
    None
}
