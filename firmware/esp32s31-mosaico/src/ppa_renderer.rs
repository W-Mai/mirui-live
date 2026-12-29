//! ESP32-S31 hardware `PPA` (Pixel Processing Accelerator) implementation of
//! [`mirui::render::PixelBlitter`].
//!
//! Attached directly to `SwRendererFactory::affine().with_blitter(EspPpaBlitter::new(...))`:
//! - `fill_rect` -> `PPA::fill` (212 MB/s solid RGB565 fills, including rounded-rect interior bands)
//! - `copy_rect` -> `PPA::srm` 1:1 DMA2D copy (`RGBA8888` via `Argb8888 + rgb_swap`, `BGRA8888`, `RGB888`, `RGB565`)
//! - `scale_blit` -> `PPA::srm` hardware Q4 scaled blit (exact integer output width/height match)
//! - `blend_blit` -> `PPA::blend` hardware 1:1 Porter-Duff source-over alpha blending via a
//!   reusable 128-byte-aligned PSRAM background staging buffer (zero per-frame heap allocation)

use alloc::rc::Rc;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};

use esp_hal::{
    peripherals::{DMA2D_RX_CH0, DMA2D_TX_CH0, DMA2D_TX_CH1, PPA},
    ppa::{
        AlphaUpdate, Offset as PpaOffset, Size as PpaSize,
        blend::{
            Background as PpaBlendBg, BackgroundFormat as BlendBgFormat, Blend as PpaBlend,
            Config as PpaBlendConfig, Foreground as PpaBlendFg, ForegroundFormat as BlendFgFormat,
            Output as PpaBlendOut, OutputFormat as BlendOutFormat,
        },
        fill::{Color as PpaFillColor, Fill as PpaFill, Output as PpaFillOut},
        srm::{
            Config as PpaSrmConfig, Input as PpaSrmInput, Output as PpaSrmOut,
            PixelFormat as SrmPixelFormat, Srm as PpaSrm,
        },
    },
};
use mirui::render::PixelBlitter;
use mirui::render::texture::{AlphaMode, ColorFormat, TexturePixels, TexturePixelsMut};
use mirui::types::{Color, PhysicalRect};

use crate::board::{LCD_H, LCD_W};

/// Diagnostic counters for live `[PERF]` telemetry (reset every perf print).
pub static PPA_FILL_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_FILL_PX: AtomicU32 = AtomicU32::new(0);
pub static PPA_SRM_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_SRM_PX: AtomicU32 = AtomicU32::new(0);
pub static PPA_BLEND_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_BLEND_PX: AtomicU32 = AtomicU32::new(0);

/// Shared ESP32-S31 PPA + DMA2D hardware peripheral bundle.
pub struct PpaEngine {
    ppa: PPA<'static>,
    tx0: DMA2D_TX_CH0<'static>,
    tx1: DMA2D_TX_CH1<'static>,
    rx0: DMA2D_RX_CH0<'static>,
    /// Reusable PSRAM background staging buffer for `PPA::blend` so `Background(&[u8])`
    /// and `Output(&mut [u8])` never alias across Rust references.
    bg_scratch: &'static mut [u8],
}

impl PpaEngine {
    pub fn new(
        ppa: PPA<'static>,
        tx0: DMA2D_TX_CH0<'static>,
        tx1: DMA2D_TX_CH1<'static>,
        rx0: DMA2D_RX_CH0<'static>,
        bg_scratch: &'static mut [u8],
    ) -> Self {
        Self {
            ppa,
            tx0,
            tx1,
            rx0,
            bg_scratch,
        }
    }
}

/// Hardware 2D blitter backed by ESP32-S31 `PPA` (`fill`, `srm`, `blend`).
#[derive(Clone)]
pub struct EspPpaBlitter {
    ppa: Rc<RefCell<PpaEngine>>,
}

impl EspPpaBlitter {
    pub fn new(ppa: Rc<RefCell<PpaEngine>>) -> Self {
        Self { ppa }
    }
}

#[inline(always)]
fn pack_color_565(color: Color) -> u16 {
    let r = u16::from(color.r >> 3);
    let g = u16::from(color.g >> 2);
    let b = u16::from(color.b >> 3);
    (r << 11) | (g << 5) | b
}

/// Check whether two raw byte ranges overlap in memory.
#[inline]
fn ranges_overlap(a_ptr: *const u8, a_len: usize, b_ptr: *const u8, b_len: usize) -> bool {
    let a_start = a_ptr as usize;
    let b_start = b_ptr as usize;
    let a_end = a_start.saturating_add(a_len);
    let b_end = b_start.saturating_add(b_len);
    a_start < b_end && b_start < a_end
}

/// Extract a 128-byte-aligned 2-row-quantized band slice from the 480x480 RGB565
/// PSRAM framebuffer covering `y0..y1`. Returns `(slice, band_y0, band_h)`.
#[inline]
fn dst_band_slice<'a>(
    dst: &'a mut TexturePixelsMut<'_>,
    y0: usize,
    y1: usize,
) -> Option<(&'a mut [u8], usize, usize)> {
    let row_bytes = usize::from(LCD_W) * 2; // 960 B -> every 2 rows = 1920 B = 15 * 128 B
    if dst.alpha_mode() != AlphaMode::Opaque
        || dst.format() != ColorFormat::RGB565
        || dst.width() != LCD_W
        || dst.height() != LCD_H
        || dst.stride() != row_bytes
        || y0 >= y1
        || y1 > usize::from(LCD_H)
    {
        return None;
    }
    let band_y0 = y0 & !1;
    let band_y1 = ((y1 + 1) & !1).min(usize::from(LCD_H));
    let start_byte = band_y0 * row_bytes;
    let end_byte = band_y1 * row_bytes;
    let buf = dst.bytes_mut();
    if end_byte > buf.len() {
        return None;
    }
    let slice = &mut buf[start_byte..end_byte];
    if ((slice.as_ptr() as usize) & 127) != 0 || (slice.len() & 127) != 0 {
        return None;
    }
    Some((slice, band_y0, band_y1 - band_y0))
}

/// Map `mirui` source pixel format to ESP32-S31 `PPA::srm` `(format, byte_swap, rgb_swap)`.
///
/// ESP32-S31 PPA `Argb8888` stores `[B, G, R, A]` and `Rgb888` stores `[B, G, R]`;
/// enabling `rgb_swap = true` swaps only Red and Blue (`B <-> R`), matching `mirui`'s
/// byte-order `RGBA8888` (`[R, G, B, A]`) and `RGB888` (`[R, G, B]`) bit-for-bit.
#[inline]
fn map_srm_format(format: ColorFormat) -> Option<(SrmPixelFormat, bool, bool)> {
    match format {
        ColorFormat::RGBA8888 => Some((SrmPixelFormat::Argb8888, false, true)),
        ColorFormat::BGRA8888 => Some((SrmPixelFormat::Argb8888, false, false)),
        ColorFormat::RGB888 => Some((SrmPixelFormat::Rgb888, false, true)),
        ColorFormat::RGB565 => Some((SrmPixelFormat::Rgb565, false, false)),
        ColorFormat::RGB565Swapped => Some((SrmPixelFormat::Rgb565, true, false)),
    }
}

/// Map `mirui` source pixel format to ESP32-S31 `PPA::blend` foreground `(format, byte_swap, rgb_swap)`.
#[inline]
fn map_blend_fg_format(format: ColorFormat) -> Option<(BlendFgFormat, bool, bool)> {
    match format {
        ColorFormat::RGBA8888 => Some((BlendFgFormat::Argb8888, false, true)),
        ColorFormat::BGRA8888 => Some((BlendFgFormat::Argb8888, false, false)),
        ColorFormat::RGB888 => Some((BlendFgFormat::Rgb888, false, true)),
        ColorFormat::RGB565 => Some((BlendFgFormat::Rgb565, false, false)),
        ColorFormat::RGB565Swapped => Some((BlendFgFormat::Rgb565, true, false)),
    }
}

#[inline]
fn src_is_tightly_packed(src: &TexturePixels<'_>, format: ColorFormat) -> bool {
    src.stride() == usize::from(src.width()) * format.bytes_per_pixel()
}

impl EspPpaBlitter {
    fn run_srm(
        &mut self,
        dst: &mut TexturePixelsMut<'_>,
        dst_rect: PhysicalRect,
        src: &TexturePixels<'_>,
        src_rect: PhysicalRect,
        scale_x_q4: usize,
        scale_y_q4: usize,
    ) -> bool {
        let dw = usize::from(dst_rect.width());
        let dh = usize::from(dst_rect.height());
        let Some(src_format) = src.direct_format() else {
            return false;
        };
        if dw < 32 || dh < 16 || dw * dh < 4096 || !src_is_tightly_packed(src, src_format) {
            return false;
        }
        let Some((in_fmt, byte_swap, rgb_swap)) = map_srm_format(src_format) else {
            return false;
        };
        let dx0 = usize::from(dst_rect.x());
        let dy0 = usize::from(dst_rect.y());
        let dy1 = dy0 + dh;
        if dx0 + dw > usize::from(LCD_W) || dy1 > usize::from(LCD_H) {
            return false;
        }
        let src_bytes = src.bytes();
        let src_ptr = src_bytes.as_ptr();
        let src_len = src_bytes.len();
        let src_w = usize::from(src.width());
        let src_h = usize::from(src.height());

        let Some((slice, band_y0, band_h)) = dst_band_slice(dst, dy0, dy1) else {
            return false;
        };
        if ranges_overlap(slice.as_ptr(), slice.len(), src_ptr, src_len) {
            return false;
        }

        let cfg = PpaSrmConfig::default()
            .with_scale_x(scale_x_q4 as f32 / 16.0)
            .with_scale_y(scale_y_q4 as f32 / 16.0)
            .with_crop_offset(PpaOffset {
                x: usize::from(src_rect.x()),
                y: usize::from(src_rect.y()),
            })
            .with_crop_size(PpaSize {
                width: usize::from(src_rect.width()),
                height: usize::from(src_rect.height()),
            })
            .with_byte_swap(byte_swap)
            .with_rgb_swap(rgb_swap);

        let mut guard = self.ppa.borrow_mut();
        let eng = &mut *guard;
        let mut srm = PpaSrm::new(eng.ppa.reborrow(), eng.tx0.reborrow(), eng.rx0.reborrow());
        if srm
            .run(
                PpaSrmInput {
                    data: src_bytes,
                    size: PpaSize {
                        width: src_w,
                        height: src_h,
                    },
                    format: in_fmt,
                },
                PpaSrmOut {
                    data: slice,
                    size: PpaSize {
                        width: usize::from(LCD_W),
                        height: band_h,
                    },
                    format: SrmPixelFormat::Rgb565,
                    offset: PpaOffset {
                        x: dx0,
                        y: dy0 - band_y0,
                    },
                },
                cfg,
            )
            .is_ok()
        {
            PPA_SRM_CALLS.fetch_add(1, Ordering::Relaxed);
            PPA_SRM_PX.fetch_add((dw * dh) as u32, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

impl PixelBlitter for EspPpaBlitter {
    fn fill_rect(
        &mut self,
        dst: &mut TexturePixelsMut<'_>,
        rect: PhysicalRect,
        color: Color,
    ) -> bool {
        let fw = usize::from(rect.width());
        let fh = usize::from(rect.height());
        if color.a != 255 || fw < 160 || fh < 16 || fw * fh < 8192 {
            return false;
        }
        let x0 = usize::from(rect.x());
        let y0 = usize::from(rect.y());
        let y1 = y0 + fh;
        if x0 + fw > usize::from(LCD_W) || y1 > usize::from(LCD_H) {
            return false;
        }
        let Some((slice, band_y0, band_h)) = dst_band_slice(dst, y0, y1) else {
            return false;
        };

        let out = PpaFillOut {
            data: slice,
            size: PpaSize {
                width: usize::from(LCD_W),
                height: band_h,
            },
            offset: PpaOffset {
                x: x0,
                y: y0 - band_y0,
            },
            fill_size: PpaSize {
                width: fw,
                height: fh,
            },
        };
        let mut guard = self.ppa.borrow_mut();
        let eng = &mut *guard;
        let mut fill = PpaFill::new(eng.ppa.reborrow(), eng.rx0.reborrow());
        if fill
            .run(out, PpaFillColor::Rgb565(pack_color_565(color)))
            .is_ok()
        {
            PPA_FILL_CALLS.fetch_add(1, Ordering::Relaxed);
            PPA_FILL_PX.fetch_add((fw * fh) as u32, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    fn copy_rect(
        &mut self,
        dst: &mut TexturePixelsMut<'_>,
        dst_origin: (u16, u16),
        src: &TexturePixels<'_>,
        src_rect: PhysicalRect,
    ) -> bool {
        let Some(dst_rect) = PhysicalRect::new(
            dst_origin.0,
            dst_origin.1,
            src_rect.width(),
            src_rect.height(),
        ) else {
            return false;
        };
        self.run_srm(dst, dst_rect, src, src_rect, 16, 16)
    }

    fn blend_blit(
        &mut self,
        dst: &mut TexturePixelsMut<'_>,
        dst_origin: (u16, u16),
        src: &TexturePixels<'_>,
        src_rect: PhysicalRect,
        opa: u8,
        alpha_mode: AlphaMode,
    ) -> bool {
        if opa == 0 {
            return true;
        }
        if opa == 255 && alpha_mode == AlphaMode::Opaque {
            return self.copy_rect(dst, dst_origin, src, src_rect);
        }
        let w = usize::from(src_rect.width());
        let h = usize::from(src_rect.height());
        let Some(src_format) = src.direct_format() else {
            return false;
        };
        if w < 32 || h < 16 || w * h < 4096 || !src_is_tightly_packed(src, src_format) {
            return false;
        }
        let Some((fg_fmt, byte_swap, rgb_swap)) = map_blend_fg_format(src_format) else {
            return false;
        };
        let dx0 = usize::from(dst_origin.0);
        let dy0 = usize::from(dst_origin.1);
        let dy1 = dy0 + h;
        if dx0 + w > usize::from(LCD_W) || dy1 > usize::from(LCD_H) {
            return false;
        }
        let sx0 = usize::from(src_rect.x());
        let sy0 = usize::from(src_rect.y());
        let src_bytes = src.bytes();
        let src_ptr = src_bytes.as_ptr();
        let src_len = src_bytes.len();
        let src_w = usize::from(src.width());
        let src_h = usize::from(src.height());

        let Some((slice, band_y0, band_h)) = dst_band_slice(dst, dy0, dy1) else {
            return false;
        };
        if ranges_overlap(slice.as_ptr(), slice.len(), src_ptr, src_len) {
            return false;
        }

        let fg_alpha_update = match alpha_mode {
            AlphaMode::Opaque => AlphaUpdate::Replace(opa),
            AlphaMode::Blend if opa == 255 => AlphaUpdate::Preserve,
            AlphaMode::Blend => AlphaUpdate::Scale(opa),
        };
        let cfg = PpaBlendConfig::default()
            .with_foreground_byte_swap(byte_swap)
            .with_foreground_rgb_swap(rgb_swap)
            .with_foreground_alpha_update(fg_alpha_update);

        let row_bytes = usize::from(LCD_W) * 2;
        let row_copy_bytes = w * 2;

        let mut guard = self.ppa.borrow_mut();
        let eng = &mut *guard;
        let max_strip_h = (eng.bg_scratch.len() / row_copy_bytes).min(h);
        if max_strip_h == 0 {
            return false;
        }

        let mut y_off = 0usize;
        while y_off < h {
            let strip_h = (h - y_off).min(max_strip_h);
            let bg_len = strip_h * row_copy_bytes;
            let bg_slice = &mut eng.bg_scratch[..bg_len];
            if w == usize::from(LCD_W) && dx0 == 0 {
                let src_start = (dy0 + y_off - band_y0) * row_bytes;
                bg_slice.copy_from_slice(&slice[src_start..src_start + bg_len]);
            } else {
                for row in 0..strip_h {
                    let src_start = (dy0 + y_off + row - band_y0) * row_bytes + dx0 * 2;
                    let dst_start = row * row_copy_bytes;
                    bg_slice[dst_start..dst_start + row_copy_bytes]
                        .copy_from_slice(&slice[src_start..src_start + row_copy_bytes]);
                }
            }

            let mut blend = PpaBlend::new(
                eng.ppa.reborrow(),
                eng.tx0.reborrow(),
                eng.tx1.reborrow(),
                eng.rx0.reborrow(),
            );
            let res = blend.run(
                PpaBlendBg {
                    data: bg_slice,
                    size: PpaSize {
                        width: w,
                        height: strip_h,
                    },
                    format: BlendBgFormat::Rgb565,
                    offset: PpaOffset::default(),
                },
                PpaBlendFg {
                    data: src_bytes,
                    size: PpaSize {
                        width: src_w,
                        height: src_h,
                    },
                    format: fg_fmt,
                    offset: PpaOffset {
                        x: sx0,
                        y: sy0 + y_off,
                    },
                },
                PpaBlendOut {
                    data: slice,
                    size: PpaSize {
                        width: usize::from(LCD_W),
                        height: band_h,
                    },
                    format: BlendOutFormat::Rgb565,
                    offset: PpaOffset {
                        x: dx0,
                        y: dy0 + y_off - band_y0,
                    },
                },
                PpaSize {
                    width: w,
                    height: strip_h,
                },
                cfg,
            );
            if res.is_err() {
                // Only fall back to CPU if strip 0 failed before touching `slice`;
                // strips > 0 use identical validated regions and must not double-blend.
                return y_off > 0;
            }
            y_off += strip_h;
        }

        PPA_BLEND_CALLS.fetch_add(1, Ordering::Relaxed);
        PPA_BLEND_PX.fetch_add((w * h) as u32, Ordering::Relaxed);
        true
    }

    fn scale_blit(
        &mut self,
        dst: &mut TexturePixelsMut<'_>,
        dst_rect: PhysicalRect,
        src: &TexturePixels<'_>,
        src_rect: PhysicalRect,
        opa: u8,
        alpha_mode: AlphaMode,
    ) -> bool {
        if opa != 255 || alpha_mode != AlphaMode::Opaque {
            return false;
        }
        let sw = usize::from(src_rect.width());
        let sh = usize::from(src_rect.height());
        let dw = usize::from(dst_rect.width());
        let dh = usize::from(dst_rect.height());
        if sw == 0 || sh == 0 {
            return false;
        }
        // PPA SRM truncates transformed output size to `floor(src * scale_q4 / 16)`.
        // Accept any Q4 scale factor whose truncated output matches `(dw, dh)` exactly.
        let scale_x_q4 = (dw * 16).div_ceil(sw);
        let scale_y_q4 = (dh * 16).div_ceil(sh);
        if !(1..4096).contains(&scale_x_q4)
            || !(1..4096).contains(&scale_y_q4)
            || (sw * scale_x_q4) / 16 != dw
            || (sh * scale_y_q4) / 16 != dh
        {
            return false;
        }
        self.run_srm(dst, dst_rect, src, src_rect, scale_x_q4, scale_y_q4)
    }
}
