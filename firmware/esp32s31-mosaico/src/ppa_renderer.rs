//! Hardware-accelerated ESP32-S31 `PPA` 2D Fill & Blend hybrid renderer for `mirui`.
//!
//! Wraps `SwRenderer` + `SwRendererFactory` (with a 96 KiB zero-fragmentation SDF-to-A8
//! glyph cache and reusable `SwScratch`, zero per-frame heap allocations) targeting native
//! little-endian `ColorFormat::RGB565` PSRAM framebuffers:
//! - Large opaque `Canvas::clear` and `DrawCommand::Fill` (plain + interior solid band of
//!   large rounded cards) -> ESP32-S31 `PPA::fill` (212 MB/s, 2.1x CPU)
//! - Large 1:1 `DrawCommand::Blit` (`RGBA8888`, `RGB565`, `RGB565Swapped` offscreen layers /
//!   sprites, opaque or alpha-faded `opa <= 255`) -> ESP32-S31 `PPA::blend` (70 MB/s, 5.5x CPU)

use alloc::boxed::Box;
use alloc::rc::Rc;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};
use core::task::{Context, Poll};

use esp_hal::{
    peripherals::{DMA2D_RX_CH0, DMA2D_TX_CH0, DMA2D_TX_CH1, PPA},
    ppa::{
        AlphaUpdate, Offset as PpaOffset, Size as PpaSize,
        blend::{
            Background as PpaBg, BackgroundFormat, Blend as PpaBlend, Config as PpaBlendConfig,
            Foreground as PpaFg, ForegroundFormat, Output as PpaBlendOut, OutputFormat,
        },
        fill::{Color as PpaFillColor, Fill as PpaFill, Output as PpaFillOut},
    },
};
use mirui::render::canvas::{Canvas, Paint};
use mirui::render::command::{CompositeMode, DrawCommand, LineCap, LineJoin};
use mirui::render::factory::{
    ActiveFlush, FramePaintContext, FullFrameFactory, PresentError, PresentTimings,
    RendererFactory, SwRendererFactory, present_full_frame, snapshot_full_frame,
};
use mirui::render::font::Font;
use mirui::render::path::Path;
use mirui::render::raster::FillRule;
use mirui::render::renderer::{DrawRequest, FallbackRegion, RenderError, RenderRoute, Renderer};
use mirui::render::sw::{SwRasterizer, SwRenderer};
use mirui::render::target::{BackendTarget, TargetPlan, TargetUpdate};
use mirui::render::texture::{ColorFormat, Texture};
use mirui::render::{PlaneLayout, PosedGlyphs, PreparedDraw, SwQuality, TextRunIdentity};
use mirui::surface::FramebufferAccess;
use mirui::types::{Color, Fixed, PhysicalRect, Point, Rect, Transform, TransformClass, Viewport};

use crate::board::{LCD_H, LCD_W};

/// Diagnostic counters for live `[PERF]` telemetry (reset every perf print).
pub static PPA_FILL_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_FILL_PX: AtomicU32 = AtomicU32::new(0);
pub static PPA_BLEND_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_BLEND_PX: AtomicU32 = AtomicU32::new(0);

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
    /// hardware `PPA::blend` on `DrawCommand::Blit`.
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
            // 50% red (0xF800) over blue (0x001F) -> every pixel should have R in 14..=17, G == 0, B in 14..=17.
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

#[inline(always)]
fn pack_color_565(color: &Color) -> u16 {
    let r = u16::from(color.r >> 3);
    let g = u16::from(color.g >> 2);
    let b = u16::from(color.b >> 3);
    (r << 11) | (g << 5) | b
}

/// Convert straight-alpha `mirui::types::Color` to native little-endian `RGB565`
/// for ESP32-S31 `PPA::fill`.
#[inline(always)]
fn color_to_ppa_rgb565(color: &Color) -> PpaFillColor {
    PpaFillColor::Rgb565(pack_color_565(color))
}

/// Attempt a hardware `PPA` 2D solid fill directly into the 128-byte-aligned
/// main 480x480 native `RGB565` PSRAM framebuffer.
fn try_ppa_fill(
    sw: &mut SwRenderer<'_>,
    ppa: &Rc<RefCell<PpaEngine>>,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: &Color,
) -> bool {
    if sw.has_clip_mask()
        || sw.target.format() != ColorFormat::RGB565
        || sw.target.width() != LCD_W
        || sw.target.height() != LCD_H
    {
        return false;
    }

    let x0 = x0.max(0).min(i32::from(LCD_W));
    let y0 = y0.max(0).min(i32::from(LCD_H));
    let x1 = x1.max(x0).min(i32::from(LCD_W));
    let y1 = y1.max(y0).min(i32::from(LCD_H));
    let fw = x1 - x0;
    let fh = y1 - y0;

    if fw < 160 || fh < 16 || fw * fh < 8192 {
        return false;
    }

    let band_y0 = (y0 as usize) & !1;
    let band_y1 = (((y1 as usize) + 1) & !1).min(usize::from(LCD_H));
    let row_bytes = usize::from(LCD_W) * 2; // 960 B; every 2 rows = 1920 B = 15 * 128 B!
    let start_byte = band_y0 * row_bytes;
    let end_byte = band_y1 * row_bytes;

    let Ok(mut pixels) = sw.target.pixels_mut() else {
        return false;
    };
    let buf = pixels.bytes_mut();
    if end_byte > buf.len() {
        return false;
    }
    let slice = &mut buf[start_byte..end_byte];
    if ((slice.as_ptr() as usize) & 127) != 0 || (slice.len() & 127) != 0 {
        return false;
    }

    let out = PpaFillOut {
        data: slice,
        size: PpaSize {
            width: usize::from(LCD_W),
            height: band_y1 - band_y0,
        },
        offset: PpaOffset {
            x: x0 as usize,
            y: (y0 as usize) - band_y0,
        },
        fill_size: PpaSize {
            width: fw as usize,
            height: fh as usize,
        },
    };
    let mut guard = ppa.borrow_mut();
    let eng = &mut *guard;
    let mut fill = PpaFill::new(eng.ppa.reborrow(), eng.rx0.reborrow());
    if fill.run(out, color_to_ppa_rgb565(color)).is_ok() {
        PPA_FILL_CALLS.fetch_add(1, Ordering::Relaxed);
        PPA_FILL_PX.fetch_add((fw * fh) as u32, Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// Hybrid ESP32-S31 `PPA` + `SwRenderer` full-frame renderer factory.
pub struct PpaSwFactory {
    sw: SwRendererFactory,
    ppa: Rc<RefCell<PpaEngine>>,
}

impl PpaSwFactory {
    pub fn new(quality: SwQuality, ppa: Rc<RefCell<PpaEngine>>) -> Self {
        Self {
            // 96 KiB zero-fragmentation ring-arena SDF-to-A8 glyph cache in PSRAM
            // turns repeated Retina Geist SDF glyph draws into 10-20x faster A8 blits.
            sw: SwRendererFactory::affine()
                .with_quality(quality)
                .with_sdf_cache_bytes(96 * 1024),
            ppa,
        }
    }
}

impl<B: FramebufferAccess> FullFrameFactory<B> for PpaSwFactory {
    type Renderer<'a>
        = PpaSwRenderer<'a>
    where
        Self: 'a,
        B: 'a;

    fn make<'a>(&'a mut self, backend: &'a mut B, transform: &Viewport) -> Self::Renderer<'a> {
        let sw = self.sw.make(backend, transform);
        PpaSwRenderer {
            sw,
            ppa: Rc::clone(&self.ppa),
            last_solid_fill: None,
        }
    }

    fn try_make<'a>(
        &'a mut self,
        backend: &'a mut B,
        transform: &Viewport,
    ) -> Result<Self::Renderer<'a>, RenderError> {
        let sw = self.sw.try_make(backend, transform)?;
        Ok(PpaSwRenderer {
            sw,
            ppa: Rc::clone(&self.ppa),
            last_solid_fill: None,
        })
    }
}

impl<B: FramebufferAccess> RendererFactory<B> for PpaSwFactory {
    fn supports_projective(&self) -> Option<bool> {
        <SwRendererFactory as RendererFactory<B>>::supports_projective(&self.sw)
    }

    fn supports_scroll_blit(&self) -> bool {
        <SwRendererFactory as RendererFactory<B>>::supports_scroll_blit(&self.sw)
    }

    fn mirror_buffers(
        &mut self,
        backend: &mut B,
        plan: &mirui::ui::dirty::DirtyRegions,
        redraw: &[PhysicalRect],
        transform: &Viewport,
    ) -> Result<(), RenderError> {
        self.sw.mirror_buffers(backend, plan, redraw, transform)
    }

    fn present_frame(
        &mut self,
        flush: ActiveFlush<'_, B>,
        viewport: &Viewport,
        plan: &mirui::ui::dirty::DirtyRegions,
        physical: &[PhysicalRect],
        clock_ns: Option<fn() -> u64>,
        paint: &mut FramePaintContext<'_>,
    ) -> Result<PresentTimings, PresentError> {
        present_full_frame(self, flush, viewport, plan, physical, clock_ns, paint)
    }

    fn snapshot_frame<R>(
        &mut self,
        flush: ActiveFlush<'_, B>,
        viewport: &Viewport,
        plan: &mirui::ui::dirty::DirtyRegions,
        area: PhysicalRect,
        clock_ns: Option<fn() -> u64>,
        paint: &mut FramePaintContext<'_>,
        readback: impl FnOnce(&mut dyn Renderer, &Viewport) -> Result<R, RenderError>,
    ) -> Result<(PresentTimings, Result<R, RenderError>), PresentError> {
        snapshot_full_frame(self, flush, viewport, plan, area, clock_ns, paint, readback)
    }
}

/// Hybrid renderer accelerating large solid fills, clears, and 1:1 blits on ESP32-S31 `PPA`.
pub struct PpaSwRenderer<'a> {
    sw: SwRenderer<'a>,
    ppa: Rc<RefCell<PpaEngine>>,
    /// Tracks an immediately-preceding solid unrounded RGB565 fill `(x0, y0, x1, y1, rgb565)`
    /// on the main framebuffer so consecutive identical full-screen clears (`root` + `pocket`)
    /// avoid a redundant 460 KiB PSRAM write + cache flush (~2.3 ms saved per frame).
    last_solid_fill: Option<(i32, i32, i32, i32, u16)>,
}

impl<'a> PpaSwRenderer<'a> {
    fn try_fill_rect_ppa(
        &mut self,
        area: Rect,
        clip: Rect,
        extra_phys_clip: Option<PhysicalRect>,
        color: &Color,
        radius: Fixed,
        opa: u8,
    ) -> bool {
        let scale = self.sw.viewport.scale();
        if color.a != 255
            || opa != 255
            || scale <= Fixed::ZERO
            || self.sw.has_clip_mask()
            || self.sw.target.format() != ColorFormat::RGB565
            || self.sw.target.width() != LCD_W
            || self.sw.target.height() != LCD_H
        {
            return false;
        }

        let mut phys_area = self.sw.viewport.rect_to_physical(area);
        if self.sw.quality().snap_pixels {
            phys_area = Rect::new(
                phys_area.x.round(),
                phys_area.y.round(),
                phys_area.w.round(),
                phys_area.h.round(),
            );
        }
        if !phys_area.is_aligned() {
            return false;
        }

        let mut phys_clip = self.sw.viewport.rect_to_physical(clip);
        let screen = Rect::new(0, 0, i32::from(LCD_W), i32::from(LCD_H));
        if let Some(pc) = self.sw.physical_clip() {
            let pr = Rect::new(
                i32::from(pc.x()),
                i32::from(pc.y()),
                i32::from(pc.width()),
                i32::from(pc.height()),
            );
            let Some(c) = phys_clip.intersect(&pr) else {
                return true;
            };
            phys_clip = c;
        }
        if let Some(pc) = extra_phys_clip {
            let pr = Rect::new(
                i32::from(pc.x()),
                i32::from(pc.y()),
                i32::from(pc.width()),
                i32::from(pc.height()),
            );
            let Some(c) = phys_clip.intersect(&pr) else {
                return true;
            };
            phys_clip = c;
        }
        let Some(draw_area) = phys_area
            .intersect(&phys_clip)
            .and_then(|r| r.intersect(&screen))
        else {
            return true;
        };
        let (px_x0, px_y0, px_x1, px_y1) = draw_area.pixel_bounds();
        let r = (radius * scale).min(phys_area.w / 2).min(phys_area.h / 2);

        if r <= Fixed::ZERO {
            let col565 = pack_color_565(color);
            if let Some((fx0, fy0, fx1, fy1, fc)) = self.last_solid_fill
                && fc == col565
                && px_x0 >= fx0
                && px_y0 >= fy0
                && px_x1 <= fx1
                && px_y1 <= fy1
            {
                return true;
            }
            if try_ppa_fill(&mut self.sw, &self.ppa, px_x0, px_y0, px_x1, px_y1, color) {
                self.last_solid_fill = Some((px_x0, px_y0, px_x1, px_y1, col565));
                return true;
            }
            self.last_solid_fill = None;
            return false;
        }
        self.last_solid_fill = None;

        let area_y0 = phys_area.y.to_int();
        let area_y1 = (phys_area.y + phys_area.h).to_int();
        let r_px = r.ceil().to_int();
        let mid_y0 = (area_y0 + r_px).clamp(px_y0, px_y1);
        let mid_y1 = (area_y1 - r_px).clamp(mid_y0, px_y1);

        if !try_ppa_fill(&mut self.sw, &self.ppa, px_x0, mid_y0, px_x1, mid_y1, color) {
            return false;
        }

        let to_logical = |px: i32| Fixed::from_int(px) / scale;
        let lx0 = to_logical(px_x0);
        let lw = to_logical(px_x1 - px_x0);
        if px_y0 < mid_y0 {
            let top_clip = Rect::new(lx0, to_logical(px_y0), lw, to_logical(mid_y0 - px_y0));
            self.sw.fill_rect(&area, &top_clip, color, radius, opa);
        }
        if mid_y1 < px_y1 {
            let bot_clip = Rect::new(lx0, to_logical(mid_y1), lw, to_logical(px_y1 - mid_y1));
            self.sw.fill_rect(&area, &bot_clip, color, radius, opa);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn try_blit_ppa(
        &mut self,
        src: &Texture,
        src_rect: Rect,
        dst: Point,
        dst_size: Point,
        clip: Rect,
        extra_phys_clip: Option<PhysicalRect>,
        opa: u8,
        radius: Fixed,
        composite: CompositeMode,
    ) -> bool {
        if opa == 0
            || radius > Fixed::ZERO
            || !matches!(composite, CompositeMode::SourceOver)
            || self.sw.has_clip_mask()
            || self.sw.target.format() != ColorFormat::RGB565
            || self.sw.target.width() != LCD_W
            || self.sw.target.height() != LCD_H
            || !self.ppa.borrow().inplace_blend_ok
        {
            return false;
        }

        let (fg_fmt, fg_rgb_swap, fg_byte_swap, fg_alpha) = match src.format() {
            ColorFormat::RGBA8888 => (
                ForegroundFormat::Argb8888,
                true,
                false,
                if opa == 255 {
                    AlphaUpdate::Preserve
                } else {
                    AlphaUpdate::Scale(opa)
                },
            ),
            ColorFormat::RGB565 => (
                ForegroundFormat::Rgb565,
                false,
                false,
                if opa == 255 {
                    AlphaUpdate::Preserve
                } else {
                    AlphaUpdate::Replace(opa)
                },
            ),
            ColorFormat::RGB565Swapped => (
                ForegroundFormat::Rgb565,
                false,
                true,
                if opa == 255 {
                    AlphaUpdate::Preserve
                } else {
                    AlphaUpdate::Replace(opa)
                },
            ),
            _ => return false,
        };

        let mut phys_dst = self.sw.viewport.point_to_physical(dst);
        let mut phys_size = self.sw.viewport.point_to_physical(dst_size);
        if self.sw.quality().snap_pixels {
            phys_dst = Point::new(phys_dst.x.round(), phys_dst.y.round());
            phys_size = Point::new(
                phys_size.x.round().max(Fixed::ONE),
                phys_size.y.round().max(Fixed::ONE),
            );
        }
        let area = Rect::new(phys_dst.x, phys_dst.y, phys_size.x, phys_size.y);
        if !area.is_aligned() {
            return false;
        }
        let (sx0, sy0, sx1, sy1) = src_rect.pixel_bounds();
        let sw = sx1 - sx0;
        let sh = sy1 - sy0;
        let dx0 = phys_dst.x.to_int();
        let dy0 = phys_dst.y.to_int();
        let dw = phys_size.x.to_int();
        let dh = phys_size.y.to_int();
        // 1:1 physical pixel blit only (no scaling in Blend engine).
        if sw <= 0 || sh <= 0 || dw != sw || dh != sh {
            return false;
        }

        let mut phys_clip = self.sw.viewport.rect_to_physical(clip);
        let screen = Rect::new(0, 0, i32::from(LCD_W), i32::from(LCD_H));
        if let Some(pc) = self.sw.physical_clip() {
            let pr = Rect::new(
                i32::from(pc.x()),
                i32::from(pc.y()),
                i32::from(pc.width()),
                i32::from(pc.height()),
            );
            let Some(c) = phys_clip.intersect(&pr) else {
                return true;
            };
            phys_clip = c;
        }
        if let Some(pc) = extra_phys_clip {
            let pr = Rect::new(
                i32::from(pc.x()),
                i32::from(pc.y()),
                i32::from(pc.width()),
                i32::from(pc.height()),
            );
            let Some(c) = phys_clip.intersect(&pr) else {
                return true;
            };
            phys_clip = c;
        }
        let Some(vis) = area
            .intersect(&phys_clip)
            .and_then(|r| r.intersect(&screen))
        else {
            return true;
        };
        let (vx0, vy0, vx1, vy1) = vis.pixel_bounds();
        let run_w = vx1 - vx0;
        let run_h = vy1 - vy0;
        if run_w < 32 || run_h < 16 || run_w * run_h < 4096 {
            return false;
        }

        let src_x = sx0 + (vx0 - dx0);
        let src_y = sy0 + (vy0 - dy0);
        let src_w = i32::from(src.width());
        let src_h = i32::from(src.height());
        if src_x < 0 || src_y < 0 || src_x + run_w > src_w || src_y + run_h > src_h {
            return false;
        }

        let Ok(Some(src_px)) = src.pixels() else {
            return false;
        };
        let src_bytes = src_px.bytes();
        // PPA requires tightly packed source stride == width * bpp.
        if src_px.stride() != usize::from(src.width()) * src.format().bytes_per_pixel() {
            return false;
        }

        let band_y0 = (vy0 as usize) & !1;
        let band_y1 = (((vy1 as usize) + 1) & !1).min(usize::from(LCD_H));
        let row_bytes = usize::from(LCD_W) * 2;
        let start_byte = band_y0 * row_bytes;
        let end_byte = band_y1 * row_bytes;

        let Ok(mut dst_px) = self.sw.target.pixels_mut() else {
            return false;
        };
        let dst_buf = dst_px.bytes_mut();
        if end_byte > dst_buf.len() {
            return false;
        }
        let slice = &mut dst_buf[start_byte..end_byte];
        if ((slice.as_ptr() as usize) & 127) != 0 || (slice.len() & 127) != 0 {
            return false;
        }

        let band_size = PpaSize {
            width: usize::from(LCD_W),
            height: band_y1 - band_y0,
        };
        let dst_off = PpaOffset {
            x: vx0 as usize,
            y: (vy0 as usize) - band_y0,
        };
        let region = PpaSize {
            width: run_w as usize,
            height: run_h as usize,
        };
        let cfg = PpaBlendConfig::default()
            .with_foreground_rgb_swap(fg_rgb_swap)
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
                    data: src_bytes,
                    size: PpaSize {
                        width: usize::from(src.width()),
                        height: usize::from(src.height()),
                    },
                    format: fg_fmt,
                    offset: PpaOffset {
                        x: src_x as usize,
                        y: src_y as usize,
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
}

impl Canvas for PpaSwRenderer<'_> {
    fn fill_path(&mut self, path: &Path, clip: &Rect, paint: &Paint, opa: u8, fill_rule: FillRule) {
        self.last_solid_fill = None;
        self.sw.fill_path(path, clip, paint, opa, fill_rule);
    }

    fn stroke_path(
        &mut self,
        path: &Path,
        clip: &Rect,
        width: Fixed,
        paint: &Paint,
        opa: u8,
        cap: LineCap,
        join: LineJoin,
        miter_limit: Fixed,
        dash: &[Fixed],
    ) {
        self.last_solid_fill = None;
        self.sw
            .stroke_path(path, clip, width, paint, opa, cap, join, miter_limit, dash);
    }

    fn blit(
        &mut self,
        src: &Texture,
        src_rect: &Rect,
        dst: Point,
        dst_size: Point,
        clip: &Rect,
        opa: u8,
        radius: Fixed,
        composite: CompositeMode,
    ) {
        self.last_solid_fill = None;
        if !self.try_blit_ppa(
            src, *src_rect, dst, dst_size, *clip, None, opa, radius, composite,
        ) {
            self.sw
                .blit(src, src_rect, dst, dst_size, clip, opa, radius, composite);
        }
    }

    fn clear(&mut self, area: &PhysicalRect, color: &Color) {
        let mut rect = *area;
        if let Some(pc) = self.sw.physical_clip() {
            let Some(clipped) = rect.intersection(pc) else {
                return;
            };
            rect = clipped;
        }
        if rect.is_empty() {
            return;
        }
        let x0 = i32::from(rect.x());
        let y0 = i32::from(rect.y());
        let x1 = i32::from(rect.right());
        let y1 = i32::from(rect.bottom());
        let col565 = pack_color_565(color);
        if let Some((fx0, fy0, fx1, fy1, fc)) = self.last_solid_fill
            && fc == col565
            && x0 >= fx0
            && y0 >= fy0
            && x1 <= fx1
            && y1 <= fy1
        {
            return;
        }
        if try_ppa_fill(&mut self.sw, &self.ppa, x0, y0, x1, y1, color) {
            self.last_solid_fill = Some((x0, y0, x1, y1, col565));
        } else {
            self.last_solid_fill = None;
            self.sw.clear(area, color);
        }
    }

    fn draw_glyph_run(
        &mut self,
        pos: &Point,
        glyphs: &[mirui::text::PositionedGlyph],
        font: &Font,
        clip: &Rect,
        color: &Color,
        opa: u8,
    ) {
        self.last_solid_fill = None;
        self.sw.draw_glyph_run(pos, glyphs, font, clip, color, opa);
    }

    fn draw_posed_glyph_run(
        &mut self,
        pos: &Point,
        glyphs: PosedGlyphs<'_>,
        font: &Font,
        clip: &Rect,
        color: &Color,
        opa: u8,
    ) {
        self.last_solid_fill = None;
        self.sw
            .draw_posed_glyph_run(pos, glyphs, font, clip, color, opa);
    }

    fn flush(&mut self) -> Result<(), RenderError> {
        Canvas::flush(&mut self.sw)
    }

    fn push_clip(&mut self, path: &Path, transform: &Transform, fill_rule: FillRule) {
        self.sw.push_clip(path, transform, fill_rule);
    }

    fn pop_clip(&mut self) {
        self.sw.pop_clip();
    }

    fn fill_rect(&mut self, area: &Rect, clip: &Rect, color: &Color, radius: Fixed, opa: u8) {
        if !self.try_fill_rect_ppa(*area, *clip, None, color, radius, opa) {
            self.last_solid_fill = None;
            self.sw.fill_rect(area, clip, color, radius, opa);
        }
    }

    fn stroke_rect(
        &mut self,
        area: &Rect,
        clip: &Rect,
        width: Fixed,
        color: &Color,
        radius: Fixed,
        opa: u8,
    ) {
        self.last_solid_fill = None;
        self.sw.stroke_rect(area, clip, width, color, radius, opa);
    }

    fn draw_line(
        &mut self,
        p1: Point,
        p2: Point,
        clip: &Rect,
        width: Fixed,
        color: &Color,
        opa: u8,
    ) {
        self.last_solid_fill = None;
        self.sw.draw_line(p1, p2, clip, width, color, opa);
    }

    fn draw_arc(
        &mut self,
        center: Point,
        radius: Fixed,
        start_angle: Fixed,
        end_angle: Fixed,
        clip: &Rect,
        width: Fixed,
        color: &Color,
        opa: u8,
    ) {
        self.last_solid_fill = None;
        self.sw.draw_arc(
            center,
            radius,
            start_angle,
            end_angle,
            clip,
            width,
            color,
            opa,
        );
    }
}

impl<'a> Renderer for PpaSwRenderer<'a> {
    type TargetState = <SwRenderer<'a> as Renderer>::TargetState;

    #[inline]
    fn software_rasterizer(&self) -> SwRasterizer {
        self.sw.software_rasterizer()
    }

    #[inline]
    fn plan_target(&self, layout: PlaneLayout) -> Result<Option<TargetPlan>, RenderError> {
        self.sw.plan_target(layout)
    }

    #[inline]
    fn can_reuse_target(
        &self,
        target: &dyn BackendTarget,
        plan: &TargetPlan,
    ) -> Result<bool, RenderError> {
        self.sw.can_reuse_target(target, plan)
    }

    #[inline]
    fn create_target(&mut self, plan: &TargetPlan) -> Result<Box<dyn BackendTarget>, RenderError> {
        self.sw.create_target(plan)
    }

    #[inline]
    fn bind_target(
        &mut self,
        target: &mut dyn BackendTarget,
        viewport: Viewport,
        update: TargetUpdate,
        workspace: &mut [u8],
    ) -> Result<Self::TargetState, RenderError> {
        self.last_solid_fill = None;
        self.sw.bind_target(target, viewport, update, workspace)
    }

    #[inline]
    fn restore_target(
        &mut self,
        state: Self::TargetState,
        completed: bool,
    ) -> Result<(), RenderError> {
        self.last_solid_fill = None;
        self.sw.restore_target(state, completed)
    }

    #[inline]
    fn route(&self, request: &DrawRequest<'_, '_>) -> Result<RenderRoute, RenderError> {
        self.sw.route(request)
    }

    #[inline]
    fn prepare<'data>(
        &mut self,
        request: DrawRequest<'_, 'data>,
        route: RenderRoute,
        cx: &mut Context<'_>,
    ) -> Poll<Result<PreparedDraw<'data>, RenderError>> {
        self.sw.prepare(request, route, cx)
    }

    fn submit(&mut self, draw: &PreparedDraw<'_>) -> Result<(), RenderError> {
        let req = draw.request();
        if req.projective.is_identity() {
            match *req.command {
                DrawCommand::Fill {
                    area,
                    transform,
                    quad: None,
                    color,
                    radius,
                    opa,
                } => match transform.classify() {
                    TransformClass::Identity => {
                        if self.try_fill_rect_ppa(
                            area,
                            req.clip,
                            req.physical_clip,
                            &color,
                            radius,
                            opa,
                        ) {
                            return Ok(());
                        }
                    }
                    TransformClass::Translate => {
                        let shifted = Rect {
                            x: area.x + transform.tx,
                            y: area.y + transform.ty,
                            w: area.w,
                            h: area.h,
                        };
                        if self.try_fill_rect_ppa(
                            shifted,
                            req.clip,
                            req.physical_clip,
                            &color,
                            radius,
                            opa,
                        ) {
                            return Ok(());
                        }
                    }
                    _ => {}
                },
                DrawCommand::Blit {
                    texture,
                    src_rect,
                    pos,
                    size,
                    transform,
                    quad: None,
                    radius,
                    opa,
                    composite,
                } if matches!(
                    transform.classify(),
                    TransformClass::Identity | TransformClass::Translate
                ) =>
                {
                    let resolved = texture.resolve_src_rect(src_rect);
                    if self.try_blit_ppa(
                        texture,
                        resolved,
                        transform.apply_point(pos),
                        size,
                        req.clip,
                        req.physical_clip,
                        opa,
                        radius,
                        composite,
                    ) {
                        self.last_solid_fill = None;
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        self.last_solid_fill = None;
        self.sw.submit(draw)
    }

    #[inline]
    fn submit_text_run(
        &mut self,
        draw: &PreparedDraw<'_>,
        identity: TextRunIdentity,
    ) -> Result<(), RenderError> {
        self.last_solid_fill = None;
        self.sw.submit_text_run(draw, identity)
    }

    #[inline]
    fn flush(&mut self) -> Result<(), RenderError> {
        Renderer::flush(&mut self.sw)
    }

    #[inline]
    fn output_scale(&self) -> Fixed {
        self.sw.output_scale()
    }

    #[inline]
    fn supports_offscreen(&self) -> bool {
        self.sw.supports_offscreen()
    }

    #[inline]
    fn offscreen_format(&self) -> Option<ColorFormat> {
        self.sw.offscreen_format()
    }

    #[inline]
    fn preferred_target_format(&self) -> Option<ColorFormat> {
        self.sw.preferred_target_format()
    }

    #[inline]
    fn read_target_region(&self, src: &Rect, dst: &mut Texture) -> Result<(), RenderError> {
        self.sw.read_target_region(src, dst)
    }

    #[inline]
    fn sample_target_region(&self, src: &Rect) -> Result<Option<Texture<'static>>, RenderError> {
        self.sw.sample_target_region(src)
    }

    #[inline]
    fn modify_target_region(
        &mut self,
        src: &Rect,
        f: &mut dyn FnMut(&mut Texture) -> Result<(), RenderError>,
    ) -> Result<bool, RenderError> {
        self.sw.modify_target_region(src, f)
    }

    #[inline]
    fn prepare_readback(&mut self, src: &Rect) -> Result<(), RenderError> {
        self.sw.prepare_readback(src)
    }

    #[inline]
    fn supports_scroll_blit(&self) -> bool {
        self.sw.supports_scroll_blit()
    }

    #[inline]
    fn scroll_target_region(
        &mut self,
        area: &Rect,
        dx: Fixed,
        dy: Fixed,
    ) -> Result<(), RenderError> {
        self.sw.scroll_target_region(area, dx, dy)
    }

    #[inline]
    fn plan_scope(&self, bounds: &Rect) -> Result<FallbackRegion, RenderError> {
        self.sw.plan_scope(bounds)
    }
}
