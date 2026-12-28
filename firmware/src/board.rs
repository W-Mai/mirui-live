use embedded_hal::spi::SpiBus;
use esp_hal::gpio::Output;
use mirui::prelude::PhysicalRect;
use mirui_live::wire::{XrayRect, XrayState};

/// Displayed at boot and reported to Studio on every transport.
pub const DEVICE_NAME: &str = "ESP32-C3";
const _: () = assert!(!DEVICE_NAME.is_empty() && DEVICE_NAME.len() <= 48);

pub const W: u16 = 128;
pub const H: u16 = 128;

pub struct St7735<'a, S: SpiBus<u8>> {
    pub spi: S,
    pub dc: Output<'a>,
    pub cs: Output<'a>,
}

impl<'a, S: SpiBus<u8>> St7735<'a, S> {
    pub fn cmd(&mut self, c: u8) {
        self.cs.set_low();
        self.dc.set_low();
        let _ = self.spi.write(&[c]);
        self.cs.set_high();
    }

    pub fn data(&mut self, d: &[u8]) {
        self.cs.set_low();
        self.dc.set_high();
        let _ = self.spi.write(d);
        self.cs.set_high();
    }

    pub fn init(&mut self, rst: &mut Output) {
        rst.set_low();
        delay_ms(10);
        rst.set_high();
        delay_ms(120);
        self.cmd(0x01);
        delay_ms(150);
        self.cmd(0x11);
        delay_ms(500);
        self.cmd(0xB1);
        self.data(&[0x01, 0x01, 0x01]);
        self.cmd(0xB2);
        self.data(&[0x01, 0x01, 0x01]);
        self.cmd(0xB3);
        self.data(&[0x01, 0x01, 0x01, 0x01, 0x01, 0x01]);
        self.cmd(0xB4);
        self.data(&[0x07]);
        self.cmd(0xC0);
        self.data(&[0xA2, 0x02, 0x84]);
        self.cmd(0xC1);
        self.data(&[0xC5]);
        self.cmd(0xC2);
        self.data(&[0x0A, 0x00]);
        self.cmd(0xC3);
        self.data(&[0x8A, 0x2A]);
        self.cmd(0xC4);
        self.data(&[0x8A, 0xEE]);
        self.cmd(0xC5);
        self.data(&[0x0E]);
        self.cmd(0x20);
        self.cmd(0x36);
        self.data(&[0xC8]);
        self.cmd(0x3A);
        self.data(&[0x05]);
        self.cmd(0x13);
        delay_ms(10);
        self.cmd(0x29);
        delay_ms(100);
    }

    pub fn set_window(&mut self, x0: u16, y0: u16, x1: u16, y1: u16) {
        let (xo, yo) = (2u16, 3u16);
        self.cmd(0x2A);
        self.data(&[
            ((x0 + xo) >> 8) as u8,
            (x0 + xo) as u8,
            ((x1 + xo) >> 8) as u8,
            (x1 + xo) as u8,
        ]);
        self.cmd(0x2B);
        self.data(&[
            ((y0 + yo) >> 8) as u8,
            (y0 + yo) as u8,
            ((y1 + yo) >> 8) as u8,
            (y1 + yo) as u8,
        ]);
        self.cmd(0x2C);
    }

    /// Push a dirty region to the ST7735 while compositing the synchronized
    /// 2D X-Ray overlay on the fly in a 256-byte stack row buffer (zero heap
    /// allocation, never mutates mirui's underlying framebuffer).
    pub fn push_region_with_xray(
        &mut self,
        rgb565: &[u8],
        fb_w: u16,
        area: PhysicalRect,
        xray: &XrayState,
    ) {
        let (x, y, w, h) = (area.x(), area.y(), area.width(), area.height());
        if w == 0 || h == 0 {
            return;
        }
        self.set_window(x, y, x + w - 1, y + h - 1);
        self.cs.set_low();
        self.dc.set_high();

        let stride = usize::from(fb_w) * 2;
        let row_bytes = usize::from(w) * 2;

        if !xray.enabled() {
            if x == 0 && w == fb_w {
                // Full-width dirty band is contiguous in the static BSS framebuffer:
                // stream it in a single zero-copy SPI DMA burst.
                let start = usize::from(y) * stride;
                let total_bytes = usize::from(h) * stride;
                let _ = self.spi.write(&rgb565[start..start + total_bytes]);
            } else {
                // Pack strided sub-width rows into a stack DRAM batch buffer to
                // amortize SPI DMA transaction setup without heap allocation.
                let mut batch = [0u8; 1024];
                if row_bytes <= batch.len() {
                    let mut filled = 0usize;
                    for r in 0..usize::from(h) {
                        if filled + row_bytes > batch.len() {
                            let _ = self.spi.write(&batch[..filled]);
                            filled = 0;
                        }
                        let src_off = (usize::from(y) + r) * stride + usize::from(x) * 2;
                        batch[filled..filled + row_bytes]
                            .copy_from_slice(&rgb565[src_off..src_off + row_bytes]);
                        filled += row_bytes;
                    }
                    if filled > 0 {
                        let _ = self.spi.write(&batch[..filled]);
                    }
                } else {
                    for r in 0..usize::from(h) {
                        let src_off = (usize::from(y) + r) * stride + usize::from(x) * 2;
                        let _ = self.spi.write(&rgb565[src_off..src_off + row_bytes]);
                    }
                }
            }
            self.cs.set_high();
            return;
        }

        let mut row_buf = [0u8; W as usize * 2];
        let x_start = x as i32;
        let x_end = x_start + w as i32;

        for r in 0..usize::from(h) {
            let py = y as i32 + r as i32;
            let src_off = (py as usize) * stride + usize::from(x) * 2;
            row_buf[..row_bytes].copy_from_slice(&rgb565[src_off..src_off + row_bytes]);

            composite_xray_scanline(&mut row_buf[..row_bytes], x_start, x_end, py, xray);

            let _ = self.spi.write(&row_buf[..row_bytes]);
        }
        self.cs.set_high();
    }
}

#[inline]
fn blend_pixel_rgb565_swapped(slot: &mut [u8], r: u8, g: u8, b: u8, alpha: u16) {
    // RGB565Swapped is big-endian u16 on wire: [hi, lo]
    let dst = u16::from_be_bytes([slot[0], slot[1]]);
    let dr = (dst >> 11) & 0x1F;
    let dg = (dst >> 5) & 0x3F;
    let db = dst & 0x1F;

    let sr = (r >> 3) as u16;
    let sg = (g >> 2) as u16;
    let sb = (b >> 3) as u16;

    let inv = 255 - alpha;
    let or = (sr * alpha + dr * inv + 127) / 255;
    let og = (sg * alpha + dg * inv + 127) / 255;
    let ob = (sb * alpha + db * inv + 127) / 255;

    let out = (or << 11) | (og << 5) | ob;
    let bytes = out.to_be_bytes();
    slot[0] = bytes[0];
    slot[1] = bytes[1];
}

#[inline]
fn set_pixel_rgb565_swapped(slot: &mut [u8], r: u8, g: u8, b: u8) {
    let out = (((r >> 3) as u16) << 11) | (((g >> 2) as u16) << 5) | ((b >> 3) as u16);
    let bytes = out.to_be_bytes();
    slot[0] = bytes[0];
    slot[1] = bytes[1];
}

#[inline]
fn blend_span(row: &mut [u8], x_start: i32, x0: i32, x1: i32, rgb: (u8, u8, u8), alpha: u16) {
    let row_w = (row.len() / 2) as i32;
    let a = (x0 - x_start).max(0);
    let b = (x1 - x_start).min(row_w);
    if a >= b {
        return;
    }
    if alpha >= 255 {
        for px in a..b {
            let off = (px as usize) * 2;
            set_pixel_rgb565_swapped(&mut row[off..off + 2], rgb.0, rgb.1, rgb.2);
        }
    } else {
        for px in a..b {
            let off = (px as usize) * 2;
            blend_pixel_rgb565_swapped(&mut row[off..off + 2], rgb.0, rgb.1, rgb.2, alpha);
        }
    }
}

fn draw_rect_outline_scanline(
    row: &mut [u8],
    x_start: i32,
    py: i32,
    rect: XrayRect,
    rgb: (u8, u8, u8),
    alpha: u16,
    thickness: i32,
) {
    if rect.is_empty() {
        return;
    }
    let rx0 = rect.x as i32;
    let ry0 = rect.y as i32;
    let rx1 = rx0 + rect.w as i32;
    let ry1 = ry0 + rect.h as i32;
    if py < ry0 || py >= ry1 {
        return;
    }
    let on_horiz = py < ry0 + thickness || py >= ry1 - thickness;
    if on_horiz {
        blend_span(row, x_start, rx0, rx1, rgb, alpha);
    } else {
        blend_span(row, x_start, rx0, (rx0 + thickness).min(rx1), rgb, alpha);
        blend_span(row, x_start, (rx1 - thickness).max(rx0), rx1, rgb, alpha);
    }
}

fn draw_rect_fill_scanline(
    row: &mut [u8],
    x_start: i32,
    py: i32,
    rect: XrayRect,
    rgb: (u8, u8, u8),
    alpha: u16,
) {
    if rect.is_empty() {
        return;
    }
    let rx0 = rect.x as i32;
    let ry0 = rect.y as i32;
    let rx1 = rx0 + rect.w as i32;
    let ry1 = ry0 + rect.h as i32;
    if py < ry0 || py >= ry1 {
        return;
    }
    blend_span(row, x_start, rx0, rx1, rgb, alpha);
}

fn draw_corner_ticks_scanline(
    row: &mut [u8],
    x_start: i32,
    py: i32,
    rect: XrayRect,
    rgb: (u8, u8, u8),
) {
    if rect.is_empty() {
        return;
    }
    let rx0 = rect.x as i32;
    let ry0 = rect.y as i32;
    let rx1 = rx0 + rect.w as i32;
    let ry1 = ry0 + rect.h as i32;
    let tick = 4.min(rect.w as i32 / 3).min(rect.h as i32 / 3).max(2);
    if py == ry0 || py == ry1 - 1 {
        blend_span(row, x_start, rx0, rx0 + tick, rgb, 255);
        blend_span(row, x_start, rx1 - tick, rx1, rgb, 255);
    } else if (py >= ry0 && py < ry0 + tick) || (py >= ry1 - tick && py < ry1) {
        blend_span(row, x_start, rx0, rx0 + 1, rgb, 255);
        blend_span(row, x_start, rx1 - 1, rx1, rgb, 255);
    }
}

fn kind_color(kind: u8) -> (u8, u8, u8) {
    match kind {
        1 => (52, 211, 153),  // Text: emerald
        2 => (251, 191, 36),  // Button / Interactive: amber
        3 => (167, 139, 250), // Canvas / Media: violet
        _ => (56, 189, 248),  // Layout container: cyan
    }
}

fn composite_xray_scanline(row: &mut [u8], x_start: i32, _x_end: i32, py: i32, xray: &XrayState) {
    // 1. All wireframe boxes (subtle color-coded 1px outlines)
    if xray.show_all() {
        for b in xray.active_boxes() {
            draw_rect_outline_scanline(row, x_start, py, b.rect, kind_color(b.kind), 145, 1);
        }
    }

    // 2. Padding band on active focus box (hovered takes precedence over selected for live hover inspection)
    let focus = if !xray.hovered.is_empty() {
        xray.hovered
    } else {
        xray.selected
    };
    if xray.show_padding() && !focus.is_empty() {
        let [pt, pr, pb, pl] = xray.pad;
        if pt > 0 || pr > 0 || pb > 0 || pl > 0 {
            let fx0 = focus.x as i32;
            let fy0 = focus.y as i32;
            let fx1 = fx0 + focus.w as i32;
            let fy1 = fy0 + focus.h as i32;
            if py >= fy0 && py < fy1 {
                let top_end = fy0 + pt as i32;
                let bot_start = fy1 - pb as i32;
                if py < top_end || py >= bot_start {
                    blend_span(row, x_start, fx0, fx1, (34, 197, 94), 85);
                } else {
                    if pl > 0 {
                        blend_span(
                            row,
                            x_start,
                            fx0,
                            (fx0 + pl as i32).min(fx1),
                            (34, 197, 94),
                            85,
                        );
                    }
                    if pr > 0 {
                        blend_span(
                            row,
                            x_start,
                            (fx1 - pr as i32).max(fx0),
                            fx1,
                            (34, 197, 94),
                            85,
                        );
                    }
                }
            }
        }
    }

    // 3. Selected box (vivid violet/indigo fill + 2px border + crisp white corner ticks)
    if !xray.selected.is_empty() {
        draw_rect_fill_scanline(row, x_start, py, xray.selected, (129, 140, 248), 72);
        draw_rect_outline_scanline(row, x_start, py, xray.selected, (168, 85, 247), 255, 2);
        draw_corner_ticks_scanline(row, x_start, py, xray.selected, (248, 250, 252));
    }

    // 4. Hovered box (bright cyan fill + crisp 1px border + bright cyan corner ticks)
    if !xray.hovered.is_empty() {
        draw_rect_fill_scanline(row, x_start, py, xray.hovered, (56, 189, 248), 60);
        draw_rect_outline_scanline(row, x_start, py, xray.hovered, (56, 189, 248), 255, 1);
        draw_corner_ticks_scanline(row, x_start, py, xray.hovered, (224, 242, 254));
    }
}

pub fn delay_ms(ms: u32) {
    esp_hal::delay::Delay::new().delay_millis(ms);
}
