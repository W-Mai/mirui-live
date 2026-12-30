use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::pure::{
    MicPlayback, MicSpectrum, MicSyncActions, MicSyncState, SlotDebouncer, UyvyAwbState, atan2_deg,
    co5300_brightness_reg, co5300_power_brightness, co5300_power_perceptual, crc16_modbus,
    decode_kv_map, downsample_rgb565_640x480_ccw90_160x160,
    downsample_uyvy_640x480_to_rgb565_ccw90_160x160, encode_ir_nec_frame, encode_kv_map,
    es8311_volume_reg, extract_eeprom_board_name, is_gen_newer_or_eq, isqrt_u32,
    normalize_s31_ldr_adc, parse_aht30_sample, parse_mosaico_eeprom_v1, plan_mic_sync,
    scale_ws2812_grb, sht4x_crc8, splash_breathe_alpha, splash_ease_out_back_q12,
    splash_ease_out_cubic_q12, splash_ramp_u8, yuv_to_rgb565_le,
};
use mirui::app::power::PowerLevel;
use mirui::prelude::Fixed;
use mirui::surface::BrightnessRamp;

#[test]
fn mic_playback_converts_q24_8_fixed_rates_removes_dc_and_fades_edges() {
    // Alternating zero-mean wave with +2000 MEMS DC offset over 600 samples.
    let pcm: Vec<i16> = (0..600)
        .map(|i| {
            let ac = if (i % 16) < 8 { 4_000 } else { -4_000 };
            (2_000 + ac) as i16
        })
        .collect();
    let mut pb = MicPlayback::idle();

    // 1.0x speed must step by 1.0 sample per output frame (Q16.16 = 65536), emitting 600 samples.
    pb.start(Fixed::ONE, &pcm);
    assert_eq!(pb.step_fp(), 1 << 16);
    let mut out_1x = Vec::new();
    while let Some(s) = pb.next_sample(&pcm) {
        out_1x.push(s);
    }
    assert_eq!(out_1x.len(), 600);
    // Click-free fade-in & fade-out: exact zero at both endpoints despite +6000 / -2000 input!
    assert_eq!(out_1x[0], 0, "playback start must ramp from 0");
    assert_eq!(
        *out_1x.last().unwrap(),
        0,
        "playback end must ramp back to 0"
    );
    // Steady-state middle region removes the +2000 DC bias while preserving AC signal amplitude.
    let mid = &out_1x[200..400];
    let mean: i64 = mid.iter().map(|&s| i64::from(s)).sum::<i64>() / mid.len() as i64;
    let peak = mid.iter().map(|&s| s.unsigned_abs()).max().unwrap_or(0);
    assert!(mean.abs() < 400, "DC bias must be blocked, got mean={mean}");
    assert!(
        peak > 3_000,
        "AC voice signal must be preserved, got peak={peak}"
    );

    // 2.0x speed steps by 2 samples -> 300 samples.
    pb.start(Fixed::from_int(2), &pcm);
    assert_eq!(pb.step_fp(), 2 << 16);
    let mut out_2x = Vec::new();
    while let Some(s) = pb.next_sample(&pcm) {
        out_2x.push(s);
    }
    assert_eq!(out_2x.len(), 300);
    assert_eq!(out_2x[0], 0);
    assert_eq!(*out_2x.last().unwrap(), 0);

    // 0.5x speed steps by 0.5 sample -> 1200 samples with linear interpolation.
    pb.start(Fixed::from_ratio(1, 2), &pcm);
    assert_eq!(pb.step_fp(), 1 << 15);
    let mut out_half = Vec::new();
    while let Some(s) = pb.next_sample(&pcm) {
        out_half.push(s);
    }
    assert_eq!(out_half.len(), 1200);
    assert_eq!(out_half[0], 0);
    assert_eq!(*out_half.last().unwrap(), 0);

    // Regression for P0-1: full-scale i16::MIN <-> i16::MAX transitions at fractional rates
    // (0.25x, 0.75x, 1.25x, 4.0x) must never overflow `(b - a) * frac` or corrupt the DC filter.
    let extreme: Vec<i16> = (0..64)
        .map(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX })
        .collect();
    for rate in [
        Fixed::from_ratio(1, 4),
        Fixed::from_ratio(3, 4),
        Fixed::from_ratio(5, 4),
        Fixed::from_int(4),
    ] {
        pb.start(rate, &extreme);
        let mut out = Vec::new();
        while let Some(s) = pb.next_sample(&extreme) {
            out.push(s);
        }
        assert!(!out.is_empty());
        assert_eq!(out[0], 0);
        assert_eq!(*out.last().unwrap(), 0);
    }

    // Short PCM boundary lengths (0, 1, 2, 3 samples) at slow & fast rates must terminate cleanly.
    for len in 0..=3usize {
        let short: Vec<i16> = (0..len).map(|i| (i as i16) * 5_000).collect();
        for rate in [Fixed::from_ratio(1, 4), Fixed::ONE, Fixed::from_int(4)] {
            pb.start(rate, &short);
            let mut count = 0usize;
            while pb.next_sample(&short).is_some() {
                count += 1;
                assert!(count <= 32, "short playback must terminate");
            }
            assert_eq!(count > 0, len > 0);
        }
    }
}

#[test]
fn mic_spectrum_converges_strictly_to_zero_after_negative_signal() {
    let mut spec = MicSpectrum::new(24_000);
    for _ in 0..1200 {
        spec.push(-15_000);
    }
    assert_ne!(spec.packed(), 0);
    assert!(spec.level() > 0);

    for _ in 0..48_000 {
        spec.push(0);
    }
    assert_eq!(spec.packed(), 0, "band 0 must not stick negative");
    assert_eq!(spec.level(), 0);
}

#[test]
fn kv_codec_round_trips_handles_wraparound_gen_and_never_panics_on_malformed_lengths() {
    let mut map = BTreeMap::new();
    map.insert(String::from("volume"), vec![80]);
    map.insert(String::from("theme"), b"dark".to_vec());

    let encoded = encode_kv_map(&map, 64 * 1024).expect("encode kv");
    let mut decoded = BTreeMap::new();
    decode_kv_map(&encoded, &mut decoded);
    assert_eq!(decoded, map);

    // Regression for P0-3: malicious 32-bit wrapping `vlen = u32::MAX - 3` must not panic.
    let mut evil = Vec::new();
    evil.extend_from_slice(&1u32.to_le_bytes());
    evil.extend_from_slice(&1u16.to_le_bytes());
    evil.push(b'k');
    evil.extend_from_slice(&(u32::MAX - 3).to_le_bytes());
    evil.extend_from_slice(&[0u8; 8]);
    let mut bad_out = BTreeMap::new();
    decode_kv_map(&evil, &mut bad_out);
    assert!(bad_out.is_empty());

    // Regression for P2-1: generation wraparound u32::MAX -> 1 selects 1 as newer.
    assert!(is_gen_newer_or_eq(1, u32::MAX));
    assert!(!is_gen_newer_or_eq(u32::MAX, 1));
    assert!(is_gen_newer_or_eq(42, 42));
}

#[test]
fn sht4x_crc8_isqrt_and_atan2_match_reference_vectors() {
    // Sensirion SHT4x datasheet Table 9 CRC-8 verification vector: 0xBEEF -> 0x92.
    assert_eq!(sht4x_crc8(&[0xBE, 0xEF]), 0x92);

    assert_eq!(isqrt_u32(0), 0);
    assert_eq!(isqrt_u32(1), 1);
    assert_eq!(isqrt_u32(10_000), 100);
    assert_eq!(isqrt_u32(u32::MAX), 65_535);

    assert_eq!(atan2_deg(0, 100).to_int(), 0);
    assert_eq!(atan2_deg(100, 0).to_int(), 90);
    assert_eq!(atan2_deg(0, -100).to_int(), 180);
    assert_eq!(atan2_deg(-100, 0).to_int(), -90);
    assert!((atan2_deg(100, 100).to_int() - 45).abs() <= 1);
    assert!((atan2_deg(-100, -100).to_int() + 135).abs() <= 1);
}

#[test]
fn mosaico_eeprom_v1_and_aht30_decoders_validate_crcs_and_fields() {
    // Standard CRC-16/MODBUS check value: "123456789" -> 0x4B37.
    assert_eq!(crc16_modbus(b"123456789"), 0x4B37);

    // Build an official ESP-Mosaico V1 EEPROM header (e.g. Interaction board 0x16, id=1).
    let mut img = [0u8; 0x36];
    img[0..3].copy_from_slice(b"ESP");
    img[0x03] = 0x16;
    img[0x04..0x06].copy_from_slice(&1u16.to_le_bytes());
    img[0x14..0x24].copy_from_slice(b"Mosaico-Interact");
    let crc = crc16_modbus(&img[0..0x34]);
    img[0x34..0x36].copy_from_slice(&crc.to_le_bytes());
    assert_eq!(parse_mosaico_eeprom_v1(&img), Some((0x16, 1)));
    assert_eq!(extract_eeprom_board_name(&img), "Mosaico-Interact");

    // SlotDebouncer: instant plug-in, ignores transient NACKs, unplugs after ABSENT_THRESHOLD misses.
    let mut db = SlotDebouncer::new(0u8);
    assert_eq!(db.update(4, 0x16), (4, 0x16, true));
    for _ in 0..(SlotDebouncer::<u8>::ABSENT_THRESHOLD - 1) {
        assert_eq!(db.update(0, 0), (4, 0x16, false));
    }
    // Recovery before threshold resets the miss counter.
    assert_eq!(db.update(4, 0x16), (4, 0x16, false));
    for _ in 0..(SlotDebouncer::<u8>::ABSENT_THRESHOLD - 1) {
        assert_eq!(db.update(0, 0), (4, 0x16, false));
    }
    assert_eq!(db.update(0, 0), (0, 0, true));
    // Empty -> Empty stays stable (`changed == false`).
    assert_eq!(db.update(0, 0), (0, 0, false));
    // Direct A -> B hot-swap latches immediately with `changed == true`.
    assert_eq!(db.update(7, 0x07), (7, 0x07, true));
    assert_eq!(db.update(4, 0x16), (4, 0x16, true));

    // WS2812 GRB scaling & ESP32-S31 LDR normalization (both P-side odd & N-side even channels).
    assert_eq!(scale_ws2812_grb(255, 128, 64, 255), [128, 255, 64]);
    assert_eq!(scale_ws2812_grb(255, 128, 64, 0), [0, 0, 0]);
    assert_eq!(scale_ws2812_grb(200, 100, 50, 128), [50, 100, 25]);
    // P-side (odd ADC2_CH3 on H2): 2196 -> 0, 3295 -> ~500, 4393 -> 1000.
    assert_eq!(normalize_s31_ldr_adc(0, false), 0);
    assert_eq!(normalize_s31_ldr_adc(2196, false), 0);
    assert!((normalize_s31_ldr_adc(3295, false) as i32 - 500).abs() <= 1);
    assert_eq!(normalize_s31_ldr_adc(4393, false), 1000);
    assert_eq!(normalize_s31_ldr_adc(5000, false), 1000);
    // N-side (even ADC1_CH4 on H1): 2196 -> 0, 1098 -> 500, 0 -> 1000.
    assert_eq!(normalize_s31_ldr_adc(2196, true), 0);
    assert_eq!(normalize_s31_ldr_adc(3000, true), 0);
    assert_eq!(normalize_s31_ldr_adc(1098, true), 500);
    assert_eq!(normalize_s31_ldr_adc(0, true), 1000);

    // NEC IR encoder: leader (9000/4500), addr=0x01 (~addr=0xFE), cmd=0x80 (~cmd=0x7F), trailer (560/560).
    let nec = encode_ir_nec_frame(0x01, 0x80);
    assert_eq!(nec[0], (9000, 4500));
    assert_eq!(nec[1], (560, 1690)); // addr bit 0 = 1
    assert_eq!(nec[2], (560, 560)); // addr bit 1 = 0
    assert_eq!(nec[9], (560, 560)); // !addr bit 0 = 0
    assert_eq!(nec[10], (560, 1690)); // !addr bit 1 = 1
    assert_eq!(nec[24], (560, 1690)); // cmd bit 7 = 1
    assert_eq!(nec[32], (560, 560)); // !cmd bit 7 = 0
    assert_eq!(nec[33], (560, 560)); // stop pulse

    // Camera YUV -> RGB565: luma endpoints, BT.601 chroma sign, and per-channel 0..255 clamping.
    assert_eq!(u16::from_le_bytes(yuv_to_rgb565_le(16, 128, 128)), 0x0000); // black
    assert_eq!(u16::from_le_bytes(yuv_to_rgb565_le(235, 128, 128)), 0xFFFF); // white
    // (0, 0, 0): R & B underflow to 0, G = 135 -> (135 & 0xFC) << 3 = 0x0420.
    assert_eq!(u16::from_le_bytes(yuv_to_rgb565_le(0, 0, 0)), 0x0420);
    // (128, 0, 0): R & B underflow <0 -> clamped to 0, G overflows >255 -> clamped to 255 (63).
    let g_max = u16::from_le_bytes(yuv_to_rgb565_le(128, 0, 0));
    assert_eq!(g_max, 0x07E0);
    // (0, 255, 255): G underflows <0 -> clamped to 0, while R & B stay positive.
    let g_min = u16::from_le_bytes(yuv_to_rgb565_le(0, 255, 255));
    assert_eq!((g_min >> 5) & 0x3F, 0);
    assert!((g_min >> 11) > 16 && (g_min & 0x1F) > 16);
    // (255, 255, 255): R & B overflow >255 -> clamped to 31, G stays mid-scale.
    let rb_max = u16::from_le_bytes(yuv_to_rgb565_le(255, 255, 255));
    assert_eq!(rb_max >> 11, 31);
    assert_eq!(rb_max & 0x1F, 31);
    let red_px = u16::from_le_bytes(yuv_to_rgb565_le(81, 90, 240));
    assert!((red_px >> 11) >= 28 && ((red_px >> 5) & 0x3F) <= 4 && (red_px & 0x1F) <= 2);
    let green_px = u16::from_le_bytes(yuv_to_rgb565_le(145, 54, 34));
    assert!((green_px >> 11) <= 2 && ((green_px >> 5) & 0x3F) >= 56 && (green_px & 0x1F) <= 2);
    let blue_px = u16::from_le_bytes(yuv_to_rgb565_le(41, 240, 110));
    assert!((blue_px >> 11) <= 2 && ((blue_px >> 5) & 0x3F) <= 4 && (blue_px & 0x1F) >= 28);

    // Non-uniform 4-quadrant center-square (`x in 80..560`) + 90° CCW + odd/even UYVY luma test:
    // Source center square (480x480): TL=white, TR=red, BL=green, BR=blue; outer sidebars (x<80 / x>=560)
    // are filled with black to prove the 1:1 center crop strictly excludes them.
    // After 90° CCW (left) into 160x160:
    //   TL (dx<80, dy<80)   <- src center TR (red)
    //   TR (dx>=80, dy<80)  <- src center BR (blue)
    //   BL (dx<80, dy>=80)  <- src center TL (white)
    //   BR (dx>=80, dy>=80) <- src center BL (green)
    let mut src_uyvy = vec![0u8; 640 * 480 * 2];
    for y in 0..480usize {
        for x_pair in 0..320usize {
            let x = x_pair * 2;
            let quad = if !(80..560).contains(&x) {
                [128u8, 16, 128, 16] // cropped-out black margins
            } else {
                match (y >= 240, x >= 320) {
                    (false, false) => [128u8, 235, 128, 235], // src center TL: white
                    (false, true) => [90, 81, 240, 81],       // src center TR: red
                    (true, false) => [54, 145, 34, 145],      // src center BL: green
                    (true, true) => [240, 41, 110, 41],       // src center BR: blue
                }
            };
            let off = (y * 640 + x) * 2;
            src_uyvy[off..off + 4].copy_from_slice(&quad);
        }
    }
    let mut dst_cam = vec![0u8; 160 * 160 * 2];
    // 1. Rear / world mode (`mirror_x = false`): pure 90° CCW.
    downsample_uyvy_640x480_to_rgb565_ccw90_160x160(&src_uyvy, &mut dst_cam, false, None);
    let px_at = |buf: &[u8], x: usize, y: usize| {
        let i = (y * 160 + x) * 2;
        u16::from_le_bytes([buf[i], buf[i + 1]])
    };
    // Verify BOTH odd and even `dy` + all 4 corners (including `dx=159` right edge) and exact
    // center-crop boundaries (`sx=80` and `sx=557`).
    assert_eq!(px_at(&dst_cam, 0, 0), red_px); // dst TL (`sx=557` odd, `sy=0`) <- src center TR
    assert_eq!(px_at(&dst_cam, 159, 0), blue_px); // dst TR (`sx=557` odd, `sy=477`) <- src center BR
    assert_eq!(px_at(&dst_cam, 10, 11), red_px); // even `sx`
    assert_eq!(px_at(&dst_cam, 120, 10), blue_px); // dst TR <- src center BR
    assert_eq!(px_at(&dst_cam, 0, 159), 0xFFFF); // dst BL (`sx=80` even, `sy=0`) <- src center TL
    assert_eq!(px_at(&dst_cam, 159, 159), green_px); // dst BR (`sx=80` even, `sy=477`) <- src center BL
    assert_eq!(px_at(&dst_cam, 120, 120), green_px); // dst BR <- src center BL

    // 2. Front / selfie mode (`mirror_x = true`): horizontal mirror (`dst_x = 159 - dx`), upright Y preserved!
    downsample_uyvy_640x480_to_rgb565_ccw90_160x160(&src_uyvy, &mut dst_cam, true, None);
    assert_eq!(px_at(&dst_cam, 0, 0), blue_px); // flipped TL <- former TR (blue)
    assert_eq!(px_at(&dst_cam, 159, 0), red_px); // flipped TR <- former TL (red)
    assert_eq!(px_at(&dst_cam, 0, 159), green_px); // flipped BL <- former BR (green)
    assert_eq!(px_at(&dst_cam, 159, 159), 0xFFFF); // flipped BR <- former BL (white)

    // Non-vacuous UYVY `Y0 != Y1` (even vs odd `sx` luma selection) + exact `CROP_X0=80` boundary:
    // Every macropixel inside `x in 80..560` carries bright `Y0=235` (even x) and dark `Y1=16` (odd x);
    // margins `x < 80` and `x >= 560` carry inverted luma so an off-by-1/2 crop shift fails immediately.
    for y in 0..480usize {
        for x_pair in 0..320usize {
            let x = x_pair * 2;
            let quad = if (80..560).contains(&x) {
                [128u8, 235, 128, 16] // even sx -> white (0xFFFF), odd sx -> black (0x0000)
            } else {
                [128u8, 16, 128, 235] // inverted margins outside [80..560)
            };
            let off = (y * 640 + x) * 2;
            src_uyvy[off..off + 4].copy_from_slice(&quad);
        }
    }
    // Pin exact left/right boundary neighbors (`x=78..80` and `x=556..560`) to catch off-by-1/2 CROP_X0:
    // at `dy=159` -> `sx=80` (even -> white), `dy=158` -> `sx=83` (odd -> black),
    // at `dy=0` -> `sx=557` (odd -> black), `dy=1` -> `sx=554` (even -> white).
    downsample_uyvy_640x480_to_rgb565_ccw90_160x160(&src_uyvy, &mut dst_cam, false, None);
    assert_eq!(px_at(&dst_cam, 0, 0), 0x0000); // sx=557 (odd) -> Y1=16 (black)
    assert_eq!(px_at(&dst_cam, 159, 0), 0x0000); // sx=557 (odd), sy=477 -> Y1=16 (black)
    assert_eq!(px_at(&dst_cam, 0, 1), 0xFFFF); // sx=554 (even) -> Y0=235 (white)
    assert_eq!(px_at(&dst_cam, 0, 158), 0x0000); // sx=83 (odd) -> Y1=16 (black)
    assert_eq!(px_at(&dst_cam, 0, 159), 0xFFFF); // sx=80 (even) -> Y0=235 (white)
    assert_eq!(px_at(&dst_cam, 159, 159), 0xFFFF); // sx=80 (even), sy=477 -> Y0=235 (white)

    let mut src_rgb565 = vec![0u8; 640 * 480 * 2];
    for y in 0..480usize {
        for x in 0..640usize {
            let color: [u8; 2] = if !(80..560).contains(&x) {
                [0x00, 0x00] // cropped-out margins
            } else {
                match (y >= 240, x >= 320) {
                    (false, false) => [0xFF, 0xFF], // src center TL: white
                    (false, true) => [0x00, 0xF8],  // src center TR: red
                    (true, false) => [0xE0, 0x07],  // src center BL: green
                    (true, true) => [0x1F, 0x00],   // src center BR: blue
                }
            };
            let off = (y * 640 + x) * 2;
            src_rgb565[off..off + 2].copy_from_slice(&color);
        }
    }
    downsample_rgb565_640x480_ccw90_160x160(&src_rgb565, &mut dst_cam, false);
    assert_eq!(px_at(&dst_cam, 0, 0), 0xF800); // dst TL (`sx=557, sy=0`) <- src center TR (red)
    assert_eq!(px_at(&dst_cam, 159, 0), 0x001F); // dst TR (`sx=557, sy=477`) <- src center BR (blue)
    assert_eq!(px_at(&dst_cam, 120, 10), 0x001F); // dst TR <- src center BR (blue)
    assert_eq!(px_at(&dst_cam, 0, 159), 0xFFFF); // dst BL (`sx=80, sy=0`) <- src center TL (white)
    assert_eq!(px_at(&dst_cam, 159, 159), 0x07E0); // dst BR (`sx=80, sy=477`) <- src center BL (green)
    assert_eq!(px_at(&dst_cam, 120, 120), 0x07E0); // dst BR <- src center BL (green)

    // Front / selfie mirrored RGB565 path:
    downsample_rgb565_640x480_ccw90_160x160(&src_rgb565, &mut dst_cam, true);
    assert_eq!(px_at(&dst_cam, 0, 0), 0x001F); // flipped TL <- blue
    assert_eq!(px_at(&dst_cam, 159, 0), 0xF800); // flipped TR <- red
    assert_eq!(px_at(&dst_cam, 0, 159), 0x07E0); // flipped BL <- green
    assert_eq!(px_at(&dst_cam, 159, 159), 0xFFFF); // flipped BR <- white

    // Exact off-by-one short-slice guards must return cleanly without panicking or mutating dst.
    let mut untouched_dst = vec![0xA5u8; 160 * 160 * 2];
    let mut short_dst = vec![0x5Au8; 160 * 160 * 2 - 1];
    downsample_uyvy_640x480_to_rgb565_ccw90_160x160(
        &src_uyvy[..640 * 480 * 2 - 1],
        &mut untouched_dst,
        false,
        None,
    );
    downsample_rgb565_640x480_ccw90_160x160(
        &src_rgb565[..640 * 480 * 2 - 1],
        &mut untouched_dst,
        true,
    );
    downsample_uyvy_640x480_to_rgb565_ccw90_160x160(&src_uyvy, &mut short_dst, false, None);
    downsample_rgb565_640x480_ccw90_160x160(&src_rgb565, &mut short_dst, true);
    assert!(untouched_dst.iter().all(|&b| b == 0xA5));
    assert!(short_dst.iter().all(|&b| b == 0x5A));

    // Single-bit corruption must be rejected.
    let mut bad = img;
    bad[0x10] ^= 0x01;
    assert_eq!(parse_mosaico_eeprom_v1(&bad), None);

    // Non-ESP magic must be rejected.
    let mut bad_magic = img;
    bad_magic[0] = b'X';
    assert_eq!(parse_mosaico_eeprom_v1(&bad_magic), None);

    // AHT30 mid-scale sample: RH = 50.0% (0x80000), T = 25.0°C ((75/200)*2^20 = 0x60000).
    let mut aht = [0x18u8, 0x80, 0x00, 0x06, 0x00, 0x00, 0x00];
    aht[6] = sht4x_crc8(&aht[0..6]);
    assert_eq!(parse_aht30_sample(&aht), Some((250, 500)));

    // Busy bit set -> None; bad CRC -> None.
    let mut busy = aht;
    busy[0] |= 0x80;
    busy[6] = sht4x_crc8(&busy[0..6]);
    assert_eq!(parse_aht30_sample(&busy), None);
    let mut bad_crc = aht;
    bad_crc[6] ^= 0xFF;
    assert_eq!(parse_aht30_sample(&bad_crc), None);
}

#[test]
fn plan_mic_sync_prevents_unsolicited_playback_on_hot_reload_and_preserves_normal_record_play() {
    let idle = MicSyncState::default();

    // 1. Start recording clears prior PCM and enables RX.
    let rec = MicSyncState {
        listening: true,
        recording: true,
        clear_seq: 0,
        play_seq: 0,
    };
    assert_eq!(
        plan_mic_sync(idle, rec, false),
        MicSyncActions {
            stop_playback: true,
            clear_pcm: true,
            start_recording: true,
            start_playback: false,
            want_rx: true,
        }
    );

    // 2. Stopping recording keeps captured PCM intact and shuts down RX.
    assert_eq!(
        plan_mic_sync(rec, idle, true),
        MicSyncActions {
            stop_playback: false,
            clear_pcm: false,
            start_recording: false,
            start_playback: false,
            want_rx: false,
        }
    );

    // 3. Explicit play_seq 0 -> 1 plays captured PCM.
    let played = MicSyncState {
        play_seq: 1,
        ..idle
    };
    assert_eq!(
        plan_mic_sync(idle, played, true),
        MicSyncActions {
            stop_playback: false,
            clear_pcm: false,
            start_recording: false,
            start_playback: true,
            want_rx: false,
        }
    );

    // 4. Regression for P1-1: hot-reloading a new module resets play_seq 1 -> 0 while
    //    `has_pcm == true`. Must stop playback and clear PCM, NEVER start unsolicited audio!
    assert_eq!(
        plan_mic_sync(played, idle, true),
        MicSyncActions {
            stop_playback: true,
            clear_pcm: true,
            start_recording: false,
            start_playback: false,
            want_rx: false,
        }
    );

    // 5. Explicit clear_seq 0 -> 1 stops playback and clears PCM.
    let cleared = MicSyncState {
        clear_seq: 1,
        play_seq: 1,
        ..idle
    };
    assert_eq!(
        plan_mic_sync(played, cleared, true),
        MicSyncActions {
            stop_playback: true,
            clear_pcm: true,
            start_recording: false,
            start_playback: false,
            want_rx: false,
        }
    );
}

#[test]
fn perceptual_es8311_volume_and_co5300_brightness_follow_stevens_and_cie1931() {
    // ES8311 Stevens' Power Law: 0 = mute, 100 = 0xCA (+5.5 dB), 50 = -9.5 dB below max (19 half-dB steps).
    assert_eq!(es8311_volume_reg(0), 0x00);
    assert_eq!(es8311_volume_reg(1), 0x76);
    assert_eq!(es8311_volume_reg(100), 0xCA);
    assert_eq!(es8311_volume_reg(100) - es8311_volume_reg(50), 19);
    for p in 1..=100u8 {
        assert!(es8311_volume_reg(p) >= es8311_volume_reg(p - 1));
    }

    // CO5300 CIE 1931 L*: 50% slider (~128) maps near ~52/255 (~20% linear luminance), not 128!
    assert_eq!(co5300_brightness_reg(255), 255);
    assert_eq!(co5300_brightness_reg(1), 6);
    let mid = co5300_brightness_reg(128);
    assert!((46..=58).contains(&mid), "mid={mid}");
    for b in 1..=255u8 {
        assert!(co5300_brightness_reg(b) >= co5300_brightness_reg(b - 1));
    }

    // Power-level dimming scales in perceptual space before CIE 1931 conversion
    // and must NEVER brighten the panel relative to Active across all 0..=255 settings.
    let active = co5300_power_brightness(255, PowerLevel::Active).unwrap();
    let dimmed = co5300_power_brightness(255, PowerLevel::Dimmed).unwrap();
    let ambient = co5300_power_brightness(255, PowerLevel::Ambient).unwrap();
    assert!(active > dimmed && dimmed > ambient && ambient >= 6);
    assert_eq!(co5300_power_brightness(255, PowerLevel::Standby), None);
    assert_eq!(co5300_power_brightness(255, PowerLevel::DeepSleep), None);

    for p in 0..=255u8 {
        let a = co5300_power_brightness(p, PowerLevel::Active).unwrap();
        let d = co5300_power_brightness(p, PowerLevel::Dimmed).unwrap();
        let m = co5300_power_brightness(p, PowerLevel::Ambient).unwrap();
        assert!(
            a >= d && d >= m && m >= 6,
            "dimming brightened panel at perceptual={p}: active={a} dimmed={d} ambient={m}"
        );
    }

    // Perceptual brightness transitions glide smoothly through CIE 1931 register values.
    let mut ramp = BrightnessRamp::new(255, BrightnessRamp::DEFAULT_DURATION_MS);
    let target = co5300_power_perceptual(90, PowerLevel::Active).unwrap();
    ramp.set_target(target, 100);
    let mut reg_steps = 0usize;
    let mut prev_reg = co5300_brightness_reg(255);
    for t in (108u64..=360).step_by(8) {
        if let Some(l_star) = ramp.advance(t) {
            let reg = co5300_brightness_reg(l_star);
            assert!(reg <= prev_reg);
            if reg < prev_reg {
                prev_reg = reg;
                reg_steps += 1;
            }
        }
    }
    assert!(
        reg_steps >= 8,
        "expected smooth CO5300 0x51 steps, got {reg_steps}"
    );
    assert_eq!(prev_reg, co5300_brightness_reg(90));
}

#[test]
fn splash_easing_and_breathe_curves_stay_bounded_and_smooth() {
    // Cubic ease-out: exact endpoints, dur=0 guard, strict non-decreasing monotonicity.
    assert_eq!(splash_ease_out_cubic_q12(0, 100, 400), 0);
    assert_eq!(splash_ease_out_cubic_q12(100, 100, 400), 0);
    assert_eq!(splash_ease_out_cubic_q12(500, 100, 400), 4096);
    assert_eq!(splash_ease_out_cubic_q12(u32::MAX, 100, 400), 4096);
    assert_eq!(splash_ease_out_cubic_q12(101, 100, 0), 4096);
    let mut prev = 0u16;
    for t in 100..=500u32 {
        let v = splash_ease_out_cubic_q12(t, 100, 400);
        assert!(v >= prev && v <= 4096);
        prev = v;
    }
    // Midpoint of cubic ease-out is 1 - 0.5^3 = 0.875 = 3584.
    assert!((i32::from(splash_ease_out_cubic_q12(300, 100, 400)) - 3584).abs() <= 2);

    // Ease-out-back: starts at 0, overshoots cleanly > 4096, settles back to 4096.
    assert_eq!(splash_ease_out_back_q12(200, 200, 460), 0);
    assert_eq!(splash_ease_out_back_q12(660, 200, 460), 4096);
    assert_eq!(splash_ease_out_back_q12(u32::MAX, 200, 460), 4096);
    let mut peak = 0i32;
    for t in 200..=660u32 {
        let v = splash_ease_out_back_q12(t, 200, 460);
        assert!(
            (0..=4600).contains(&v),
            "unexpected back overshoot v={v} at t={t}"
        );
        if v > peak {
            peak = v;
        }
    }
    assert!(
        peak > 4250 && peak < 4550,
        "expected gentle +8..10% overshoot, got peak={peak}"
    );

    // Opacity ramp and breathing jewel stay within valid alpha bounds.
    assert_eq!(splash_ramp_u8(0, 50, 300), 0);
    assert_eq!(splash_ramp_u8(350, 50, 300), 255);
    let mut min_a = 255u8;
    let mut max_a = 0u8;
    for t in (0..4800u32).step_by(20) {
        let a = splash_breathe_alpha(t);
        min_a = min_a.min(a);
        max_a = max_a.max(a);
    }
    assert_eq!(min_a, 132);
    assert_eq!(max_a, 255);
}

#[test]
fn uyvy_rgb565_rounding_is_neutral_and_awb_cancels_indoor_green_cast() {
    let unpack = |le: [u8; 2]| -> (i32, i32, i32) {
        let px = u16::from_le_bytes(le);
        let r5 = i32::from((px >> 11) & 0x1F);
        let g6 = i32::from((px >> 5) & 0x3F);
        let b5 = i32::from(px & 0x1F);
        (
            (r5 * 255 + 15) / 31,
            (g6 * 255 + 31) / 63,
            (b5 * 255 + 15) / 31,
        )
    };

    // 1. Neutral-gray rounding: zero systematic green bias across full studio-swing Y=16..=235.
    //    Theoretical nearest-level RGB565 error bounds are |R - Y'| <= 4.11, |G - Y'| <= 2.02,
    //    hence |G - R| <= 6 at any single step and mean(G - R) ≈ 0 across the full ramp.
    let mut sum_gr = 0i32;
    let mut count = 0i32;
    for y in 16..=235u8 {
        let (r, g, b) = unpack(yuv_to_rgb565_le(y, 128, 128));
        assert_eq!(r, b, "neutral gray must keep R == B at y={y}");
        assert!(
            (g - r).abs() <= 6,
            "excessive single-step green quantization error at y={y}: rgb=({r},{g},{b})"
        );
        sum_gr += g - r;
        count += 1;
    }
    assert!(
        sum_gr.abs() * 2 <= count,
        "neutral gray rounding must have near-zero mean green bias, got sum_gr={sum_gr}/{count}"
    );

    // 2. Bounded neutral-zone AWB eliminates measured SC101IOT indoor green-cyan cast (U=130, V=118).
    let fill_uyvy = |buf: &mut [u8], u: u8, y: u8, v: u8| {
        for chunk in buf.as_chunks_mut::<4>().0 {
            *chunk = [u, y, v, y];
        }
    };
    let mut src = vec![0u8; 640 * 480 * 2];
    let mut dst = vec![0u8; 160 * 160 * 2];
    fill_uyvy(&mut src, 130, 150, 118);

    let (r_raw, g_raw, _b_raw) = unpack(yuv_to_rgb565_le(150, 130, 118));
    assert!(
        g_raw - r_raw >= 14,
        "sanity: raw green cast should be prominent before AWB (got R={r_raw} G={g_raw})"
    );

    let mut awb = UyvyAwbState::new();
    for _ in 0..24 {
        downsample_uyvy_640x480_to_rgb565_ccw90_160x160(&src, &mut dst, false, Some(&mut awb));
    }
    assert_eq!(awb.bias(), (2, -10));
    let mid = (80 * 160 + 80) * 2;
    let (r_cor, g_cor, b_cor) = unpack([dst[mid], dst[mid + 1]]);
    assert!(
        (g_cor - r_cor).abs() <= 4 && (g_cor - b_cor).abs() <= 4,
        "AWB must restore neutral balance, got rgb=({r_cor},{g_cor},{b_cor})"
    );

    // 3. Vivid saturated scenes (outside neutral zone |U-128|<=24, |V-128|<=24) must relax bias
    //    back toward zero rather than shifting vivid colors toward their complement.
    fill_uyvy(&mut src, 54, 145, 34); // vivid pure green
    for _ in 0..32 {
        downsample_uyvy_640x480_to_rgb565_ccw90_160x160(&src, &mut dst, false, Some(&mut awb));
    }
    assert_eq!(awb.bias(), (0, 0));

    // 4. Borderline neutral extreme tint clamps strictly to [-MAX_BIAS..=MAX_BIAS] = [-12..=12].
    fill_uyvy(&mut src, 152, 150, 104); // err = (+24, -24)
    for _ in 0..32 {
        downsample_uyvy_640x480_to_rgb565_ccw90_160x160(&src, &mut dst, false, Some(&mut awb));
    }
    assert_eq!(
        awb.bias(),
        (
            UyvyAwbState::MAX_BIAS as i8,
            -(UyvyAwbState::MAX_BIAS as i8)
        )
    );

    awb.reset();
    assert_eq!(awb.bias(), (0, 0));
}

#[test]
fn mirui_wordmark_mirx_decodes_zero_copy_rgb565() {
    const BYTES: &[u8] = include_bytes!("../assets/mirui_wordmark.mirx");
    let tex = mirui::render::texture::Texture::from_mirx(BYTES)
        .expect("official mirui_wordmark.mirx must decode cleanly");
    assert_eq!(tex.width(), 208);
    assert_eq!(tex.height(), 80);
    assert_eq!(tex.format(), mirui::render::texture::ColorFormat::RGB565);

    // Verify borrowed pixel slice points directly into static MIRX bytes (zero heap copy)
    // and carries true #000000 OLED background + vermilion dot on 1st `i` + cobalt dot on 2nd `i`.
    let read = tex.read_pixels().expect("wordmark pixels readable");
    let pixels = read.bytes();
    let base = BYTES.as_ptr() as usize;
    let end = base + BYTES.len();
    let ptr = pixels.as_ptr() as usize;
    assert!(
        ptr >= base && ptr + pixels.len() <= end,
        "wordmark texture must borrow directly from static MIRX bytes without copying"
    );
    let px_at = |x: usize, y: usize| -> (u8, u8, u8) {
        let off = (y * 208 + x) * 2;
        let raw = u16::from_le_bytes([pixels[off], pixels[off + 1]]);
        (
            ((((raw >> 11) & 0x1F) * 255 + 15) / 31) as u8,
            ((((raw >> 5) & 0x3F) * 255 + 31) / 63) as u8,
            (((raw & 0x1F) * 255 + 15) / 31) as u8,
        )
    };
    assert_eq!(
        px_at(0, 0),
        (0, 0, 0),
        "OLED background corner must be pure black"
    );
    let (r1, g1, b1) = px_at(91, 12); // vermilion dot above 1st `i`
    assert!(
        r1 > 180 && g1 < 110 && b1 < 90,
        "expected vermilion dot on 1st i, got ({r1},{g1},{b1})"
    );
    let (r2, g2, b2) = px_at(194, 12); // cobalt dot above 2nd `i`
    assert!(
        b2 > 200 && r2 < 140 && g2 < 160,
        "expected cobalt dot on 2nd i, got ({r2},{g2},{b2})"
    );
}

#[test]
fn merge_panel_y_bands_aligns_coalesces_rotates_and_bounds_to_four_bands() {
    use crate::pure::{PanelYBand, merge_panel_y_bands};
    use mirui::prelude::PhysicalRect;
    use mirui::surface::DisplayRotation;

    let r = |x, y, w, h| PhysicalRect::new(x, y, w, h).unwrap();

    // Empty input -> 0 bands.
    let (_, n) = merge_panel_y_bands(&[], DisplayRotation::Deg0, 480, 480);
    assert_eq!(n, 0);

    // Odd Y coordinates 2-pixel align cleanly, and unsorted disjoint header + footer stay disjoint.
    let (bands, n) = merge_panel_y_bands(
        &[r(20, 441, 100, 17), r(10, 3, 200, 13)],
        DisplayRotation::Deg0,
        480,
        480,
    );
    assert_eq!(n, 2);
    assert_eq!(bands[0], PanelYBand { y0: 2, y1: 16 });
    assert_eq!(bands[1], PanelYBand { y0: 440, y1: 458 });

    // Overlapping and strictly touching bands coalesce into one band.
    let (bands, n) = merge_panel_y_bands(
        &[r(0, 100, 480, 20), r(0, 120, 480, 10), r(0, 110, 480, 16)],
        DisplayRotation::Deg0,
        480,
        480,
    );
    assert_eq!(n, 1);
    assert_eq!(bands[0], PanelYBand { y0: 100, y1: 130 });

    // More than 4 disjoint bands collapse the smallest inter-band gaps first.
    let (bands, n) = merge_panel_y_bands(
        &[
            r(0, 10, 480, 10),  // 10..20
            r(0, 26, 480, 10),  // 26..36 (gap 6 -> smallest!)
            r(0, 100, 480, 10), // 100..110 (gap 64)
            r(0, 200, 480, 10), // 200..210 (gap 90)
            r(0, 220, 480, 10), // 220..230 (gap 10 -> 2nd smallest!)
            r(0, 400, 480, 20), // 400..420 (gap 170)
        ],
        DisplayRotation::Deg0,
        480,
        480,
    );
    assert_eq!(n, 4);
    assert_eq!(bands[0], PanelYBand { y0: 10, y1: 36 });
    assert_eq!(bands[1], PanelYBand { y0: 100, y1: 110 });
    assert_eq!(bands[2], PanelYBand { y0: 200, y1: 230 });
    assert_eq!(bands[3], PanelYBand { y0: 400, y1: 420 });

    // Rotated displays project rects into panel Y coordinates accurately.
    let rect = r(10, 20, 30, 40);
    for rot in [
        DisplayRotation::Deg90,
        DisplayRotation::Deg180,
        DisplayRotation::Deg270,
    ] {
        let expected = rot.rotate_physical_rect(rect, 480, 480).unwrap();
        let ey0 = expected.y() & !1;
        let ey1 = (expected.y() + expected.height() + 1) & !1;
        let (bands, n) = merge_panel_y_bands(&[rect], rot, 480, 480);
        assert_eq!(n, 1, "rotation={rot:?}");
        assert_eq!(
            bands[0],
            PanelYBand { y0: ey0, y1: ey1 },
            "rotation={rot:?}"
        );
    }

    // Odd u16::MAX height must clamp cleanly without saturating wraparound.
    let (bands, n) = merge_panel_y_bands(
        &[PhysicalRect::new(0, u16::MAX - 2, 10, 2).unwrap()],
        DisplayRotation::Deg0,
        u16::MAX,
        u16::MAX,
    );
    assert_eq!(n, 1);
    assert_eq!(
        bands[0],
        PanelYBand {
            y0: u16::MAX - 3,
            y1: u16::MAX,
        }
    );
}

#[test]
fn pick_due_sensor_slot_prevents_starvation_under_continuous_due_load() {
    use crate::pure::pick_due_sensor_slot;

    let mut cursor = 0u8;
    let mut hits = [0u32; 3];
    for _ in 0..9 {
        let (slot, next) = pick_due_sensor_slot(cursor, [true, true, true]).unwrap();
        hits[usize::from(slot)] += 1;
        cursor = next;
    }
    assert_eq!(hits, [3, 3, 3]);

    assert_eq!(pick_due_sensor_slot(0, [false, false, false]), None);
    assert_eq!(pick_due_sensor_slot(0, [false, true, false]), Some((1, 2)));
    assert_eq!(pick_due_sensor_slot(2, [true, false, false]), Some((0, 1)));
}
