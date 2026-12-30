//! ESP32-S31 hardware `PPA` (Pixel Processing Accelerator) implementation of
//! [`mirui::render::PixelBlitter`].
//!
//! Attached directly to `SwRendererFactory::affine().with_blitter(EspPpaBlitter::new(...))`:
//! - `fill_rect` -> `PPA::fill` (212 MB/s solid RGB565 fills for large panels >= 24,576 px,
//!   keeping smaller button interiors hot in L1 D-Cache for immediately following CPU text)
//! - `copy_rect` -> 64-bit `DMA_AXI_CH2` 128-byte-burst linear M2M for full-width non-overlapping
//!   1:1 RGB565 frame copies (scroll blits), falling back to `PPA::srm` 1:1 DMA2D copy (`BGRA8888`,
//!   `RGB888`, `RGB565`, plus `RGBA8888` when verified bit-exact by the boot-time silicon probe)
//! - `scale_blit` -> `PPA::srm` hardware Q4 scaled blit (for `sw >= 2 && sh >= 2` with exact
//!   integer output width/height match)
//! - `blend_blit` -> `PPA::blend` hardware 1:1 Porter-Duff source-over alpha blending via a
//!   reusable 128-byte-aligned PSRAM background staging buffer (zero per-frame heap allocation;
//!   `RGBA8888` gated by the boot-time silicon alpha & channel-order probe)

use alloc::rc::Rc;
use core::cell::RefCell;
use core::ops::Range;
use core::sync::atomic::{AtomicU32, Ordering};

use esp_hal::{
    Blocking,
    dma::{
        AxiExternalBurst, AxiGdma, AxiGdmaConfig, AxiInternalBurst, DmaDescriptor, Mem2Mem,
        SimpleMem2Mem,
    },
    peripherals::{DMA_AXI_CH2, DMA2D_RX_CH0, DMA2D_TX_CH0, DMA2D_TX_CH1, PPA},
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
use static_cell::ConstStaticCell;

use crate::board::{LCD_H, LCD_W};

#[repr(C, align(64))]
struct AlignedM2mDescs([DmaDescriptor; 128]);

static M2M_RX_DESC: ConstStaticCell<AlignedM2mDescs> =
    ConstStaticCell::new(AlignedM2mDescs([DmaDescriptor::EMPTY; 128]));
static M2M_TX_DESC: ConstStaticCell<AlignedM2mDescs> =
    ConstStaticCell::new(AlignedM2mDescs([DmaDescriptor::EMPTY; 128]));

/// ESP32-S31 internal HP SRAM (DRAM) address range accessible to DMA2D.
const ESP32S31_DRAM_RANGE: Range<usize> = 0x2F00_0000..0x2F08_0000;

/// Diagnostic counters for live `[PERF]` telemetry (reset every perf print).
pub static PPA_FILL_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_FILL_PX: AtomicU32 = AtomicU32::new(0);
pub static PPA_FILL_US: AtomicU32 = AtomicU32::new(0);
pub static PPA_SRM_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_SRM_PX: AtomicU32 = AtomicU32::new(0);
pub static PPA_SRM_US: AtomicU32 = AtomicU32::new(0);
pub static PPA_BLEND_CALLS: AtomicU32 = AtomicU32::new(0);
pub static PPA_BLEND_PX: AtomicU32 = AtomicU32::new(0);

/// `(byte_swap, rgb_swap)` pair verified on actual ESP32-S31 silicon at boot.
type SwapPair = (bool, bool);

/// Shared ESP32-S31 PPA + DMA2D + AXI-GDMA M2M hardware peripheral bundle.
pub struct PpaEngine {
    ppa: PPA<'static>,
    tx0: DMA2D_TX_CH0<'static>,
    tx1: DMA2D_TX_CH1<'static>,
    rx0: DMA2D_RX_CH0<'static>,
    /// Dedicated 64-bit AXI-GDMA channel (`DMA_AXI_CH2`, 128-byte bursts) for
    /// linear full-width 1:1 RGB565 frame copies (skips PPA SRM bilinear tiling
    /// and unnecessary destination cache writeback).
    m2m: Option<SimpleMem2Mem<'static, Blocking, AxiGdma>>,
    /// Reusable 128-byte-aligned PSRAM background staging buffer for `PPA::blend` so
    /// `Background(&[u8])` and `Output(&mut [u8])` never alias across Rust references.
    bg_scratch: &'static mut [u8],
    /// Initialized PSRAM virtual address range (used to reject Flash `.rodata` upfront).
    psram_range: Range<usize>,
    /// Boot-verified `(byte_swap, rgb_swap)` that makes `PPA::srm(Argb8888)` match
    /// `mirui`'s byte-order `RGBA8888` (`[R, G, B, A]`), or `None` to stay on SW fast path.
    rgba8888_srm_swap: Option<SwapPair>,
    /// Boot-verified `(byte_swap, rgb_swap)` that makes `PPA::blend(Argb8888)` match
    /// `mirui`'s straight-alpha `RGBA8888` (`[R, G, B, A]`), or `None` to stay on SW fast path.
    rgba8888_blend_swap: Option<SwapPair>,
}

impl PpaEngine {
    pub fn new(
        ppa: PPA<'static>,
        tx0: DMA2D_TX_CH0<'static>,
        tx1: DMA2D_TX_CH1<'static>,
        rx0: DMA2D_RX_CH0<'static>,
        dma_axi_ch2: DMA_AXI_CH2<'static>,
        bg_scratch: &'static mut [u8],
        psram_range: Range<usize>,
    ) -> Self {
        let mut raw_m2m = Mem2Mem::new(dma_axi_ch2);
        let _ = raw_m2m.apply_dma_config(
            &AxiGdmaConfig::default()
                .with_internal_burst(AxiInternalBurst::Size128)
                .with_external_burst(AxiExternalBurst::Size128),
        );
        let m2m = raw_m2m
            .with_descriptors(&mut M2M_RX_DESC.take().0, &mut M2M_TX_DESC.take().0, None)
            .ok();
        let mut eng = Self {
            ppa,
            tx0,
            tx1,
            rx0,
            m2m,
            bg_scratch,
            psram_range,
            rgba8888_srm_swap: None,
            rgba8888_blend_swap: None,
        };
        eng.probe_rgba8888_silicon();
        eng
    }

    /// Return boot-verified `(srm_swap, blend_swap)` capabilities for `RGBA8888`.
    pub fn rgba8888_caps(&self) -> (Option<SwapPair>, Option<SwapPair>) {
        (self.rgba8888_srm_swap, self.rgba8888_blend_swap)
    }

    /// Fast upfront check matching `esp-hal`'s `validate_memory_region` (`DRAM` or initialized
    /// `PSRAM`), preventing wasted PSRAM staging copies for Flash `.rodata` textures.
    #[inline]
    fn slice_in_dma_ram(&self, slice: &[u8]) -> bool {
        let start = slice.as_ptr() as usize;
        let Some(end) = start.checked_add(slice.len()) else {
            return false;
        };
        (start >= ESP32S31_DRAM_RANGE.start && end <= ESP32S31_DRAM_RANGE.end)
            || (start >= self.psram_range.start && end <= self.psram_range.end)
    }

    /// Run a <100 us zero-heap boot-time silicon self-test using the first 384 bytes of
    /// `bg_scratch` (three disjoint 128-byte-aligned PSRAM blocks) to empirically verify
    /// whether any `(byte_swap, rgb_swap)` combination on ESP32-S31 PPA `Argb8888` produces
    /// exact `mirui` `RGBA8888` (`[R, G, B, A]`) channels and straight alpha in `srm` and `blend`.
    fn probe_rgba8888_silicon(&mut self) {
        if self.bg_scratch.len() < 384 || ((self.bg_scratch.as_ptr() as usize) & 127) != 0 {
            return;
        }
        const CANDIDATES: [SwapPair; 4] =
            [(false, true), (true, true), (true, false), (false, false)];

        // Layout inside `bg_scratch[0..384]`:
        // - `[0..128]`   : `out` (4x16 RGB565 = 128 B, 128-byte aligned for DMA2D RX invalidate)
        // - `[128..256]` : `bg`  (4x2 RGB565 = 16 B)
        // - `[256..384]` : `fg`  (4x2 RGBA8888 = 32 B)
        let (out_blk, rest) = self.bg_scratch[..384].split_at_mut(128);
        let (bg_blk, fg_blk) = rest.split_at_mut(128);

        // 1. Probe `PPA::srm`: Red, Green, Blue, White in `[R, G, B, A]` byte order.
        let srm_pixels: [[u8; 4]; 4] = [
            [0xF8, 0x00, 0x00, 0xFF], // Red   -> RGB565 0xF800
            [0x00, 0xFC, 0x00, 0xFF], // Green -> RGB565 0x07E0
            [0x00, 0x00, 0xF8, 0xFF], // Blue  -> RGB565 0x001F
            [0xFF, 0xFF, 0xFF, 0xFF], // White -> RGB565 0xFFFF
        ];
        for row in 0..2 {
            for (col, px) in srm_pixels.iter().enumerate() {
                let off = (row * 4 + col) * 4;
                fg_blk[off..off + 4].copy_from_slice(px);
            }
        }
        for &(byte_swap, rgb_swap) in &CANDIDATES {
            out_blk.fill(0);
            let cfg = PpaSrmConfig::default()
                .with_crop_size(PpaSize {
                    width: 4,
                    height: 2,
                })
                .with_byte_swap(byte_swap)
                .with_rgb_swap(rgb_swap);
            let mut srm = PpaSrm::new(
                self.ppa.reborrow(),
                self.tx0.reborrow(),
                self.rx0.reborrow(),
            );
            let ok = srm
                .run(
                    PpaSrmInput {
                        data: &fg_blk[..32],
                        size: PpaSize {
                            width: 4,
                            height: 2,
                        },
                        format: SrmPixelFormat::Argb8888,
                    },
                    PpaSrmOut {
                        data: out_blk,
                        size: PpaSize {
                            width: 4,
                            height: 16,
                        },
                        format: SrmPixelFormat::Rgb565,
                        offset: PpaOffset::default(),
                    },
                    cfg,
                )
                .is_ok();
            if ok {
                let p0 = u16::from_le_bytes([out_blk[0], out_blk[1]]);
                let p1 = u16::from_le_bytes([out_blk[2], out_blk[3]]);
                let p2 = u16::from_le_bytes([out_blk[4], out_blk[5]]);
                let p3 = u16::from_le_bytes([out_blk[6], out_blk[7]]);
                if p0 == 0xF800 && p1 == 0x07E0 && p2 == 0x001F && p3 == 0xFFFF {
                    self.rgba8888_srm_swap = Some((byte_swap, rgb_swap));
                    break;
                }
            }
        }

        // 2. Probe `PPA::blend`: verify R/G/B channel order, alpha=0 preservation,
        //    alpha=255 overwrite, and alpha=128 straight-alpha blending.
        let bg_row0: [u16; 4] = [0x001F, 0x001F, 0x001F, 0x0000]; // Blue, Blue, Blue, Black
        let bg_row1: [u16; 4] = [0xF800, 0xF800, 0xF800, 0xF800]; // Red
        for (col, &px) in bg_row0.iter().enumerate() {
            bg_blk[col * 2..col * 2 + 2].copy_from_slice(&px.to_le_bytes());
        }
        for (col, &px) in bg_row1.iter().enumerate() {
            bg_blk[(4 + col) * 2..(4 + col) * 2 + 2].copy_from_slice(&px.to_le_bytes());
        }
        let fg_blend: [[u8; 4]; 8] = [
            [0xF8, 0x00, 0x00, 0xFF], // (0,0) opaque red over blue       -> 0xF800
            [0x00, 0xFC, 0x00, 0xFF], // (1,0) opaque green over blue     -> 0x07E0
            [0xF8, 0x00, 0x00, 0x00], // (2,0) transparent red over blue  -> 0x001F
            [0xF8, 0x00, 0x00, 0x80], // (3,0) 50% red over black         -> r5 in 14..=17, g=0, b=0
            [0x00, 0x00, 0xF8, 0xFF], // (0,1) opaque blue over red       -> 0x001F
            [0x00, 0x00, 0xF8, 0x00], // (1,1) transparent blue over red  -> 0xF800
            [0x00, 0xFC, 0x00, 0x80], // (2,1) 50% green over red         -> r5 in 14..=17, g6 in 30..=34, b=0
            [0xFF, 0xFF, 0xFF, 0xFF], // (3,1) opaque white over red      -> 0xFFFF
        ];
        for (i, px) in fg_blend.iter().enumerate() {
            fg_blk[i * 4..i * 4 + 4].copy_from_slice(px);
        }
        for &(byte_swap, rgb_swap) in &CANDIDATES {
            out_blk.fill(0);
            let cfg = PpaBlendConfig::default()
                .with_foreground_byte_swap(byte_swap)
                .with_foreground_rgb_swap(rgb_swap)
                .with_foreground_alpha_update(AlphaUpdate::Preserve);
            let mut blend = PpaBlend::new(
                self.ppa.reborrow(),
                self.tx0.reborrow(),
                self.tx1.reborrow(),
                self.rx0.reborrow(),
            );
            let ok = blend
                .run(
                    PpaBlendBg {
                        data: &bg_blk[..16],
                        size: PpaSize {
                            width: 4,
                            height: 2,
                        },
                        format: BlendBgFormat::Rgb565,
                        offset: PpaOffset::default(),
                    },
                    PpaBlendFg {
                        data: &fg_blk[..32],
                        size: PpaSize {
                            width: 4,
                            height: 2,
                        },
                        format: BlendFgFormat::Argb8888,
                        offset: PpaOffset::default(),
                    },
                    PpaBlendOut {
                        data: out_blk,
                        size: PpaSize {
                            width: 4,
                            height: 16,
                        },
                        format: BlendOutFormat::Rgb565,
                        offset: PpaOffset::default(),
                    },
                    PpaSize {
                        width: 4,
                        height: 2,
                    },
                    cfg,
                )
                .is_ok();
            if ok {
                let px = |idx: usize| u16::from_le_bytes([out_blk[idx * 2], out_blk[idx * 2 + 1]]);
                let p0 = px(0);
                let p1 = px(1);
                let p2 = px(2);
                let p3 = px(3);
                let p4 = px(4);
                let p5 = px(5);
                let p6 = px(6);
                let p7 = px(7);
                let p3_ok =
                    (14..=17).contains(&(p3 >> 11)) && ((p3 >> 5) & 0x3F) == 0 && (p3 & 0x1F) == 0;
                let p6_ok = (14..=17).contains(&(p6 >> 11))
                    && (30..=34).contains(&((p6 >> 5) & 0x3F))
                    && (p6 & 0x1F) == 0;
                if p0 == 0xF800
                    && p1 == 0x07E0
                    && p2 == 0x001F
                    && p3_ok
                    && p4 == 0x001F
                    && p5 == 0xF800
                    && p6_ok
                    && p7 == 0xFFFF
                {
                    self.rgba8888_blend_swap = Some((byte_swap, rgb_swap));
                    break;
                }
            }
        }

        out_blk.fill(0);
        bg_blk.fill(0);
        fg_blk.fill(0);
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
/// `RGBA8888` is enabled only when empirically verified by [`PpaEngine::probe_rgba8888_silicon`].
#[inline]
fn map_srm_format(
    format: ColorFormat,
    rgba_swap: Option<SwapPair>,
) -> Option<(SrmPixelFormat, bool, bool)> {
    match format {
        ColorFormat::RGBA8888 => {
            rgba_swap.map(|(byte_swap, rgb_swap)| (SrmPixelFormat::Argb8888, byte_swap, rgb_swap))
        }
        ColorFormat::BGRA8888 => Some((SrmPixelFormat::Argb8888, false, false)),
        ColorFormat::RGB888 => Some((SrmPixelFormat::Rgb888, false, true)),
        ColorFormat::RGB565 => Some((SrmPixelFormat::Rgb565, false, false)),
        ColorFormat::RGB565Swapped => Some((SrmPixelFormat::Rgb565, true, false)),
    }
}

/// Map `mirui` source pixel format to ESP32-S31 `PPA::blend` foreground `(format, byte_swap, rgb_swap)`.
/// `RGBA8888` is enabled only when empirically verified by [`PpaEngine::probe_rgba8888_silicon`].
#[inline]
fn map_blend_fg_format(
    format: ColorFormat,
    rgba_swap: Option<SwapPair>,
) -> Option<(BlendFgFormat, bool, bool)> {
    match format {
        ColorFormat::RGBA8888 => {
            rgba_swap.map(|(byte_swap, rgb_swap)| (BlendFgFormat::Argb8888, byte_swap, rgb_swap))
        }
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
        let sx0 = usize::from(src_rect.x());
        let sy0 = usize::from(src_rect.y());
        let sw = usize::from(src_rect.width());
        let sh = usize::from(src_rect.height());
        let src_w = usize::from(src.width());
        let src_h = usize::from(src.height());
        if sx0.saturating_add(sw) > src_w || sy0.saturating_add(sh) > src_h {
            return false;
        }
        let dx0 = usize::from(dst_rect.x());
        let dy0 = usize::from(dst_rect.y());
        let dy1 = dy0 + dh;
        if dx0 + dw > usize::from(LCD_W) || dy1 > usize::from(LCD_H) {
            return false;
        }
        let src_bytes = src.bytes();
        let src_ptr = src_bytes.as_ptr();
        let src_len = src_bytes.len();

        let Some((slice, band_y0, band_h)) = dst_band_slice(dst, dy0, dy1) else {
            return false;
        };
        if ranges_overlap(slice.as_ptr(), slice.len(), src_ptr, src_len) {
            return false;
        }

        let mut guard = self.ppa.borrow_mut();
        let eng = &mut *guard;
        if !eng.slice_in_dma_ram(src_bytes) {
            return false;
        }
        let Some((in_fmt, byte_swap, rgb_swap)) = map_srm_format(src_format, eng.rgba8888_srm_swap)
        else {
            return false;
        };

        let (src_data, src_input_h, crop_y) = {
            let row_bytes = usize::from(LCD_W) * 2;
            if src_format == ColorFormat::RGB565
                && src_w == usize::from(LCD_W)
                && src_h == usize::from(LCD_H)
                && src_bytes.len() >= src_h * row_bytes
            {
                let sy1 = sy0 + sh;
                let band_sy0 = sy0 & !1;
                let band_sy1 = ((sy1 + 1) & !1).min(src_h);
                let s_off = band_sy0 * row_bytes;
                let e_off = band_sy1 * row_bytes;
                (
                    &src_bytes[s_off..e_off],
                    band_sy1 - band_sy0,
                    sy0 - band_sy0,
                )
            } else {
                (src_bytes, src_h, sy0)
            }
        };

        let cfg = PpaSrmConfig::default()
            .with_scale_x(scale_x_q4 as f32 / 16.0)
            .with_scale_y(scale_y_q4 as f32 / 16.0)
            .with_crop_offset(PpaOffset { x: sx0, y: crop_y })
            .with_crop_size(PpaSize {
                width: sw,
                height: sh,
            })
            .with_byte_swap(byte_swap)
            .with_rgb_swap(rgb_swap);

        let mut srm = PpaSrm::new(eng.ppa.reborrow(), eng.tx0.reborrow(), eng.rx0.reborrow());
        let t0 = crate::board::now_us();
        let ok = srm
            .run(
                PpaSrmInput {
                    data: src_data,
                    size: PpaSize {
                        width: src_w,
                        height: src_input_h,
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
            .is_ok();
        let dt = crate::board::now_us().saturating_sub(t0) as u32;
        if ok {
            PPA_SRM_CALLS.fetch_add(1, Ordering::Relaxed);
            PPA_SRM_PX.fetch_add((dw * dh) as u32, Ordering::Relaxed);
            PPA_SRM_US.fetch_add(dt, Ordering::Relaxed);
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
        // Keep smaller widget interiors (< 24,576 px) in hot L1 D-Cache so
        // immediately following CPU glyph blending avoids cache-invalidation stalls,
        // while routing large background/panel clears through 212 MB/s PPA::fill.
        if color.a != 255 || fw < 160 || fh < 32 || fw * fh < 24_576 {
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
        let t0 = crate::board::now_us();
        let ok = fill
            .run(out, PpaFillColor::Rgb565(pack_color_565(color)))
            .is_ok();
        let dt = crate::board::now_us().saturating_sub(t0) as u32;
        if ok {
            PPA_FILL_CALLS.fetch_add(1, Ordering::Relaxed);
            PPA_FILL_PX.fetch_add((fw * fh) as u32, Ordering::Relaxed);
            PPA_FILL_US.fetch_add(dt, Ordering::Relaxed);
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
        let row_bytes = usize::from(LCD_W) * 2;
        let w = usize::from(src_rect.width());
        let h = usize::from(src_rect.height());
        if src.direct_format() == Some(ColorFormat::RGB565)
            && dst.format() == ColorFormat::RGB565
            && dst.alpha_mode() == AlphaMode::Opaque
            && dst_origin.0 == 0
            && src_rect.x() == 0
            && w == usize::from(LCD_W)
            && h >= 16
            && dst.width() == LCD_W
            && dst.height() == LCD_H
            && dst.stride() == row_bytes
            && src.stride() == row_bytes
        {
            let dst_y0 = usize::from(dst_origin.1);
            let dst_y1 = dst_y0 + h;
            let src_y0 = usize::from(src_rect.y());
            let src_y1 = src_y0 + h;
            if dst_y1 <= usize::from(LCD_H) && src_y1 <= usize::from(src.height()) {
                let align_dst_y0 = (dst_y0 + 1) & !1;
                let align_dst_y1 = dst_y1 & !1;
                if align_dst_y1 > align_dst_y0 {
                    let leading = align_dst_y0 - dst_y0;
                    let dma_rows = align_dst_y1 - align_dst_y0;
                    let rx_start = align_dst_y0 * row_bytes;
                    let rx_len = dma_rows * row_bytes;
                    let tx_start = (src_y0 + leading) * row_bytes;
                    let src_bytes = src.bytes();
                    let dst_buf = dst.bytes_mut();
                    let dst_ptr = dst_buf[rx_start..rx_start + rx_len].as_ptr();
                    let src_ptr = src_bytes[tx_start..tx_start + rx_len].as_ptr();
                    if ((dst_ptr as usize) & 127) == 0
                        && (rx_len & 127) == 0
                        && !ranges_overlap(dst_ptr, rx_len, src_ptr, rx_len)
                    {
                        let mut guard = self.ppa.borrow_mut();
                        let eng = &mut *guard;
                        if eng.slice_in_dma_ram(&src_bytes[tx_start..tx_start + rx_len])
                            && let Some(m2m) = eng.m2m.as_mut()
                        {
                            let t0 = crate::board::now_us();
                            let ok = m2m
                                .start_transfer(
                                    &mut dst_buf[rx_start..rx_start + rx_len],
                                    &src_bytes[tx_start..tx_start + rx_len],
                                )
                                .and_then(|xfer| xfer.wait())
                                .is_ok();
                            if ok {
                                if leading == 1 {
                                    let d0 = dst_y0 * row_bytes;
                                    let s0 = src_y0 * row_bytes;
                                    dst_buf[d0..d0 + row_bytes]
                                        .copy_from_slice(&src_bytes[s0..s0 + row_bytes]);
                                }
                                if align_dst_y1 < dst_y1 {
                                    let d1 = align_dst_y1 * row_bytes;
                                    let s1 = (src_y0 + (align_dst_y1 - dst_y0)) * row_bytes;
                                    dst_buf[d1..d1 + row_bytes]
                                        .copy_from_slice(&src_bytes[s1..s1 + row_bytes]);
                                }
                                let dt = crate::board::now_us().saturating_sub(t0) as u32;
                                PPA_SRM_CALLS.fetch_add(1, Ordering::Relaxed);
                                PPA_SRM_PX.fetch_add((w * h) as u32, Ordering::Relaxed);
                                PPA_SRM_US.fetch_add(dt, Ordering::Relaxed);
                                return true;
                            }
                        }
                    }
                }
            }
        }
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
        let sx0 = usize::from(src_rect.x());
        let sy0 = usize::from(src_rect.y());
        let src_w = usize::from(src.width());
        let src_h = usize::from(src.height());
        if sx0.saturating_add(w) > src_w || sy0.saturating_add(h) > src_h {
            return false;
        }
        let dx0 = usize::from(dst_origin.0);
        let dy0 = usize::from(dst_origin.1);
        let dy1 = dy0 + h;
        if dx0 + w > usize::from(LCD_W) || dy1 > usize::from(LCD_H) {
            return false;
        }
        let src_bytes = src.bytes();
        let src_ptr = src_bytes.as_ptr();
        let src_len = src_bytes.len();

        let Some((slice, band_y0, band_h)) = dst_band_slice(dst, dy0, dy1) else {
            return false;
        };
        if ranges_overlap(slice.as_ptr(), slice.len(), src_ptr, src_len) {
            return false;
        }

        let mut guard = self.ppa.borrow_mut();
        let eng = &mut *guard;
        // Reject Flash `.rodata` sources and unverified formats upfront before copying into PSRAM.
        if !eng.slice_in_dma_ram(src_bytes) {
            return false;
        }
        let Some((fg_fmt, byte_swap, rgb_swap)) =
            map_blend_fg_format(src_format, eng.rgba8888_blend_swap)
        else {
            return false;
        };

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
        // Require at least 2x2 source taps for bilinear PPA SRM; 1px stretched
        // 9-slice spans fall back to the fast SW `fill_565_opaque_span` + row-memcpy path.
        if sw < 2 || sh < 2 {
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
