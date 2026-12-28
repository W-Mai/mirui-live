//! ESP32-S31 hardware `PPA` (Pixel Processing Accelerator) implementation of
//! [`mirui::render::PixelBlitter`].
//!
//! Attached directly to `SwRendererFactory::affine().with_blitter(EspPpaBlitter::new(...))`:
//! - `fill_rect` -> `PPA::fill` (212 MB/s solid RGB565 fills, including rounded-rect interior bands)
//! - `copy_rect` -> `PPA::srm` 1:1 DMA2D copy (opaque blits & `mirror_buffers` dirty-region sync)
//! - `blend_blit` -> `PPA::blend` in-place DMA2D alpha compositing (`BGRA8888`/`RGB565`/`RGB565Swapped`)
//! - `scale_blit` -> `PPA::srm` hardware Q4 scaled blit (e.g. 2x HiDPI `StackViewport` RGB565)

use alloc::rc::Rc;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};

use esp_hal::{
    peripherals::{DMA2D_RX_CH0, DMA2D_TX_CH0, DMA2D_TX_CH1, PPA},
    ppa::{
        AlphaUpdate, Offset as PpaOffset, Size as PpaSize,
        blend::{
            Background as PpaBg, BackgroundFormat, Blend as PpaBlend, Config as PpaBlendConfig,
            Foreground as PpaFg, ForegroundFormat, Output as PpaBlendOut, OutputFormat,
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
pub static PPA_BLEND_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_BLEND_PX: AtomicU32 = AtomicU32::new(0);
pub static PPA_SRM_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_SRM_PX: AtomicU32 = AtomicU32::new(0);

/// Shared ESP32-S31 PPA + DMA2D hardware peripheral bundle.
pub struct PpaEngine {
    ppa: PPA<'static>,
    tx0: DMA2D_TX_CH0<'static>,
    tx1: DMA2D_TX_CH1<'static>,
    rx0: DMA2D_RX_CH0<'static>,
    inplace_blend_ok: bool,
}

impl PpaEngine {
    pub fn new(
        ppa: PPA<'static>,
        tx0: DMA2D_TX_CH0<'static>,
        tx1: DMA2D_TX_CH1<'static>,
        rx0: DMA2D_RX_CH0<'static>,
    ) -> Self {
        Self {
            ppa,
            tx0,
            tx1,
            rx0,
            inplace_blend_ok: false,
        }
    }

    /// Run a quick (< 200 us) boot-time verification that ESP32-S31 DMA2D supports
    /// bit-exact in-place `Background == Output` blending on PSRAM before enabling
    /// hardware `PPA::blend`.
    pub fn verify_inplace_blend(
        &mut self,
        psram_scratch_a: &mut [u8],
        psram_scratch_b: &mut [u8],
    ) -> bool {
        const W: usize = 32;
        const H: usize = 16;
        const BYTES: usize = W * H * 2; // 1024 B (128-byte aligned)
        if psram_scratch_a.len() < BYTES || psram_scratch_b.len() < BYTES {
            return false;
        }
        let dst = &mut psram_scratch_a[..BYTES];
        let fg = &mut psram_scratch_b[..BYTES];
        if ((dst.as_ptr() as usize) & 127) != 0 {
            return false;
        }
        // Fill dst (background) with pure blue RGB565 (0x001F), fg with pure red (0xF800).
        for px in dst.chunks_exact_mut(2) {
            px.copy_from_slice(&0x001Fu16.to_le_bytes());
        }
        for px in fg.chunks_exact_mut(2) {
            px.copy_from_slice(&0xF800u16.to_le_bytes());
        }
        let size = PpaSize {
            width: W,
            height: H,
        };
        let cfg = PpaBlendConfig::default().with_foreground_alpha_update(AlphaUpdate::Replace(128));
        // SAFETY: Verification test for hardware DMA2D FIFO aliasing on disjoint TX0/RX0 streams.
        let bg_alias = unsafe { core::slice::from_raw_parts(dst.as_ptr(), dst.len()) };
        let mut blend = PpaBlend::new(
            self.ppa.reborrow(),
            self.tx0.reborrow(),
            self.tx1.reborrow(),
            self.rx0.reborrow(),
        );
        let ok = blend
            .run(
                PpaBg {
                    data: bg_alias,
                    size,
                    format: BackgroundFormat::Rgb565,
                    offset: PpaOffset::default(),
                },
                PpaFg {
                    data: fg,
                    size,
                    format: ForegroundFormat::Rgb565,
                    offset: PpaOffset::default(),
                },
                PpaBlendOut {
                    data: dst,
                    size,
                    format: OutputFormat::Rgb565,
                    offset: PpaOffset::default(),
                },
                size,
                cfg,
            )
            .is_ok();
        let mut pixels_ok = ok;
        if pixels_ok {
            for px in dst.chunks_exact(2) {
                let v = u16::from_le_bytes([px[0], px[1]]);
                let r = (v >> 11) & 0x1F;
                let g = (v >> 5) & 0x3F;
                let b = v & 0x1F;
                if !(14..=17).contains(&r) || g != 0 || !(14..=17).contains(&b) {
                    pixels_ok = false;
                    break;
                }
            }
        }
        self.inplace_blend_ok = pixels_ok;
        pixels_ok
    }
}

/// Hardware 2D blitter backed by ESP32-S31 `PPA` (`fill`, `blend`, `srm`).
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

/// Map `mirui` source pixel format to ESP32-S31 `PPA::srm` input settings.
///
/// Note: ESP32-S31 PPA `Argb8888` expects `[B, G, R, A]` (`BGRA8888`), NOT `RGBA8888`;
/// `rgb_swap = true` reverses all 4 bytes (`ARGB <-> BGRA`), so `RGBA8888` falls back to SW.
#[inline]
fn map_srm_format(format: ColorFormat) -> Option<(SrmPixelFormat, bool)> {
    match format {
        ColorFormat::BGRA8888 => Some((SrmPixelFormat::Argb8888, false)),
        ColorFormat::RGB565 => Some((SrmPixelFormat::Rgb565, false)),
        ColorFormat::RGB565Swapped => Some((SrmPixelFormat::Rgb565, true)),
        _ => None,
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
        let Some((in_fmt, byte_swap)) = map_srm_format(src_format) else {
            return false;
        };
        let dx0 = usize::from(dst_rect.x());
        let dy0 = usize::from(dst_rect.y());
        let dy1 = dy0 + dh;
        let src_bytes = src.bytes();
        let src_ptr = src_bytes.as_ptr();
        let src_w = usize::from(src.width());
        let src_h = usize::from(src.height());

        let Some((slice, band_y0, band_h)) = dst_band_slice(dst, dy0, dy1) else {
            return false;
        };
        if slice.as_ptr() == src_ptr {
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
            .with_byte_swap(byte_swap);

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
        let run_w = usize::from(src_rect.width());
        let run_h = usize::from(src_rect.height());
        let Some(src_format) = src.direct_format() else {
            return false;
        };
        if opa == 0
            || run_w < 32
            || run_h < 16
            || run_w * run_h < 4096
            || !src_is_tightly_packed(src, src_format)
            || !self.ppa.borrow().inplace_blend_ok
        {
            return false;
        }
        let (fg_fmt, fg_byte_swap, fg_alpha) = match src_format {
            ColorFormat::BGRA8888 => (
                ForegroundFormat::Argb8888,
                false,
                match (alpha_mode, opa) {
                    (AlphaMode::Opaque, o) => AlphaUpdate::Replace(o),
                    (AlphaMode::Blend, 255) => AlphaUpdate::Preserve,
                    (AlphaMode::Blend, o) => AlphaUpdate::Scale(o),
                },
            ),
            ColorFormat::RGB565 => (
                ForegroundFormat::Rgb565,
                false,
                if opa == 255 {
                    AlphaUpdate::Preserve
                } else {
                    AlphaUpdate::Replace(opa)
                },
            ),
            ColorFormat::RGB565Swapped => (
                ForegroundFormat::Rgb565,
                true,
                if opa == 255 {
                    AlphaUpdate::Preserve
                } else {
                    AlphaUpdate::Replace(opa)
                },
            ),
            _ => return false,
        };

        let dx0 = usize::from(dst_origin.0);
        let dy0 = usize::from(dst_origin.1);
        let dy1 = dy0 + run_h;
        let Some((slice, band_y0, band_h)) = dst_band_slice(dst, dy0, dy1) else {
            return false;
        };
        let band_size = PpaSize {
            width: usize::from(LCD_W),
            height: band_h,
        };
        let dst_off = PpaOffset {
            x: dx0,
            y: dy0 - band_y0,
        };
        let region = PpaSize {
            width: run_w,
            height: run_h,
        };
        let cfg = PpaBlendConfig::default()
            .with_foreground_byte_swap(fg_byte_swap)
            .with_foreground_alpha_update(fg_alpha);

        // SAFETY: Boot-verified `inplace_blend_ok == true` confirms ESP32-S31 DMA2D reads BG
        // ahead of RX0 output writes cleanly with disjoint channel FIFOs.
        let bg_alias = unsafe { core::slice::from_raw_parts(slice.as_ptr(), slice.len()) };
        let mut guard = self.ppa.borrow_mut();
        let eng = &mut *guard;
        let mut blend = PpaBlend::new(
            eng.ppa.reborrow(),
            eng.tx0.reborrow(),
            eng.tx1.reborrow(),
            eng.rx0.reborrow(),
        );
        if blend
            .run(
                PpaBg {
                    data: bg_alias,
                    size: band_size,
                    format: BackgroundFormat::Rgb565,
                    offset: dst_off,
                },
                PpaFg {
                    data: src.bytes(),
                    size: PpaSize {
                        width: usize::from(src.width()),
                        height: usize::from(src.height()),
                    },
                    format: fg_fmt,
                    offset: PpaOffset {
                        x: usize::from(src_rect.x()),
                        y: usize::from(src_rect.y()),
                    },
                },
                PpaBlendOut {
                    data: slice,
                    size: band_size,
                    format: OutputFormat::Rgb565,
                    offset: dst_off,
                },
                region,
                cfg,
            )
            .is_ok()
        {
            PPA_BLEND_CALLS.fetch_add(1, Ordering::Relaxed);
            PPA_BLEND_PX.fetch_add((run_w * run_h) as u32, Ordering::Relaxed);
            true
        } else {
            false
        }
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
        if sw == 0 || sh == 0 || (dw * 16) % sw != 0 || (dh * 16) % sh != 0 {
            return false;
        }
        let scale_x_q4 = (dw * 16) / sw;
        let scale_y_q4 = (dh * 16) / sh;
        if !(1..4096).contains(&scale_x_q4) || !(1..4096).contains(&scale_y_q4) {
            return false;
        }
        self.run_srm(dst, dst_rect, src, src_rect, scale_x_q4, scale_y_q4)
    }
}
