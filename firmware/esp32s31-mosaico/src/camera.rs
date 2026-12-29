//! Live 8-bit DVP camera driver for ESP-Mosaico (`H2` left slot, EEPROM `0x50`).
//!
//! Verified against official Espressif `esp-mosaico-bsp/components/mosaico_module_camera`
//! and `espressif/esp-video-components` (`ov3640` & `sc101iot`):
//! - Auto-detects **OV3640** (V1.2, SCCB `0x3C`, PID `0x364C`/`0x3641`) or
//!   **SC101IOT** (V1.4, SCCB `0x68`, PID `0xDA4A`, paged via `0xF0`) over `I2C1` @ 100 kHz.
//! - Uses onboard 24 MHz module oscillator (`LCD_CAM` DVP 8-bit slave mode, `VhdeMode::De`,
//!   `EofMode::VsyncSignal`) + `DMA_AXI_CH1` into a single pre-carved 128-byte-aligned PSRAM
//!   buffer (`640 * 480 * 2 + 128` B, zero per-frame heap allocation).
//! - Temporarily disables the `USB_SERIAL_JTAG` pad while streaming so `GPIO33` (`DVP_D2`)
//!   is clean (without affecting `USB_OTG_HS`), releases `GPIO14` (`DVP_D4`) as input while
//!   active (Camera AT24C02 is internally fixed at `0x50`), and restores all pins on stop.
//! - Downsamples each complete VSYNC-aligned `640x480` capture by 4x4 into alternating
//!   double-buffered `160x120` native LE `RGB565` `SharedTexturePixels` (`Handle<Texture>`),
//!   publishing zero-copy frames straight into `MosaicoPlugin`.

use esp_hal::{
    Blocking,
    delay::Delay,
    dma::{
        DmaDescriptor, DmaRxBuf,
        aligned::{DmaAlignedMut, InternalMemory},
    },
    gpio::{Flex, InputConfig, OutputConfig, Pull, interconnect::InputSignal},
    lcd_cam::{
        LcdCam,
        cam::{Camera, CameraTransfer, Config as CamConfig, EofMode, VhdeMode},
    },
    peripherals::{DMA_AXI_CH1, LCD_CAM},
    time::Rate,
};
use mirui::core::cache::Handle;
use mirui::render::texture::{AlignedBytes, ColorFormat, SharedTexturePixels, Texture};
use mirui_live_esp32s31_mosaico::pure::{
    downsample_rgb565_640x480_to_160x120, downsample_uyvy_640x480_to_rgb565_160x120,
};
use static_cell::StaticCell;

use crate::board::now_ms;
use crate::subboard::SlotBus;

/// Capture dimensions (`640x480` 2 bytes/pixel = 614,400 bytes) + 128-byte frame tail
/// matching Espressif `esp-idf-dvp-frame-capture-stability.patch` (multiple of 128 B).
pub const CAM_SRC_W: usize = 640;
pub const CAM_SRC_H: usize = 480;
pub const CAM_FRAME_BYTES: usize = CAM_SRC_W * CAM_SRC_H * 2;
pub const CAM_DMA_BYTES: usize = CAM_FRAME_BYTES + 128;

/// Published zero-copy texture dimensions (`160x120` native LE `RGB565` = 38,400 bytes).
pub const CAM_OUT_W: u16 = 160;
pub const CAM_OUT_H: u16 = 120;
const CAM_OUT_BYTES: usize = (CAM_OUT_W as usize) * (CAM_OUT_H as usize) * 2;

/// 160 internal-SRAM descriptors cover `160 * 4032 = 645,120 B > CAM_DMA_BYTES` (64 B aligned).
const CAM_DESC_COUNT: usize = 160;
static CAM_DESCRIPTORS: StaticCell<InternalMemory<[DmaDescriptor; CAM_DESC_COUNT]>> =
    StaticCell::new();

const OV3640_SCCB_ADDR: u8 = 0x3C;
const OV3640_PID_1: u16 = 0x364C;
const OV3640_PID_2: u16 = 0x3641;

const SC101IOT_SCCB_ADDR: u8 = 0x68;
const SC101IOT_PID: u16 = 0xDA4A;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraSensorKind {
    None,
    Ov3640,
    Sc101iot,
}

impl CameraSensorKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Ov3640 => "OV3640",
            Self::Sc101iot => "SC101IOT",
        }
    }
}

/// Official `espressif/esp-video-components` OV3640 640x480 RGB565_LE @ 7.5 fps (24 MHz XCLK).
const OV3640_VGA_RGB565_LE: &[(u16, u8)] = &[
    (0x3012, 0x80),
    (0x304D, 0x45),
    (0x30A7, 0x5E),
    (0x3087, 0x16),
    (0x30AA, 0x45),
    (0x30B0, 0xFF),
    (0x30B1, 0xFF),
    (0x30B2, 0x10),
    (0x300E, 0x32),
    (0x300F, 0x21),
    (0x3010, 0x20),
    (0x3011, 0x01),
    (0x304C, 0x82),
    (0x30D7, 0x10),
    (0x30D9, 0x0D),
    (0x30DB, 0x08),
    (0x3016, 0x82),
    (0x3018, 0x38),
    (0x3019, 0x30),
    (0x301A, 0x61),
    (0x307D, 0x00),
    (0x3087, 0x02),
    (0x3082, 0x20),
    (0x3015, 0x14),
    (0x3014, 0x0C),
    (0x3013, 0xF7),
    (0x303C, 0x08),
    (0x303D, 0x18),
    (0x303E, 0x06),
    (0x303F, 0x0C),
    (0x3030, 0x62),
    (0x3031, 0x26),
    (0x3032, 0xE6),
    (0x3033, 0x6E),
    (0x3034, 0xEA),
    (0x3035, 0xAE),
    (0x3036, 0xA6),
    (0x3037, 0x6A),
    (0x3104, 0x02),
    (0x3105, 0xFD),
    (0x3106, 0x00),
    (0x3107, 0xFF),
    (0x3300, 0x12),
    (0x3301, 0xDE),
    (0x3302, 0xCF),
    (0x3312, 0x26),
    (0x3314, 0x42),
    (0x3313, 0x2B),
    (0x3315, 0x42),
    (0x3310, 0xD0),
    (0x3311, 0xBD),
    (0x330C, 0x18),
    (0x330D, 0x18),
    (0x330E, 0x56),
    (0x330F, 0x5C),
    (0x330B, 0x1C),
    (0x3306, 0x5C),
    (0x3307, 0x11),
    (0x336A, 0x52),
    (0x3370, 0x46),
    (0x3376, 0x38),
    (0x3300, 0x13),
    (0x30B8, 0x20),
    (0x30B9, 0x17),
    (0x30BA, 0x04),
    (0x30BB, 0x08),
    (0x3507, 0x06),
    (0x350A, 0x4F),
    (0x3100, 0x02),
    (0x3301, 0xDE),
    (0x3304, 0x00),
    (0x3400, 0x01),
    (0x3404, 0x30),
    (0x3600, 0xC4),
    (0x3302, 0xEF),
    (0x335F, 0x68),
    (0x3360, 0x18),
    (0x3361, 0x0C),
    (0x3362, 0x12),
    (0x3363, 0x88),
    (0x3364, 0xE4),
    (0x3403, 0x42),
    (0x3088, 0x02),
    (0x3089, 0x80),
    (0x308A, 0x01),
    (0x308B, 0xE0),
    (0x308D, 0x04),
    (0x3086, 0x03),
    (0x3086, 0x00),
];

/// Official `mosaico_camera.c` OV3640 advanced AWB tuning.
const OV3640_ADVANCED_AWB: &[(u16, u8)] = &[
    (0x3317, 0x04),
    (0x3316, 0xF8),
    (0x3312, 0x26),
    (0x3314, 0x42),
    (0x3313, 0x2B),
    (0x3315, 0x42),
    (0x3310, 0xD0),
    (0x3311, 0xBD),
    (0x330C, 0x18),
    (0x330D, 0x18),
    (0x330E, 0x56),
    (0x330F, 0x5C),
    (0x330B, 0x1C),
    (0x3306, 0x5C),
    (0x3307, 0x11),
    (0x3308, 0x25),
];

/// Official `espressif/esp-video-components` SC101IOT 640x480 UYVY @ 15 fps (paged via `0xF0`).
const SC101IOT_VGA_UYVY: &[(u8, u8)] = &[
    (0xF0, 0x30),
    (0x01, 0xFF),
    (0x02, 0xE0),
    (0x30, 0x10),
    (0x3F, 0x81),
    (0xF0, 0x00),
    (0x70, 0x6B),
    (0x72, 0x30),
    (0x84, 0xB4),
    (0x8B, 0x00),
    (0x8C, 0x20),
    (0x8D, 0x02),
    (0x8E, 0xEC),
    (0x9E, 0x10),
    (0xB0, 0xC1),
    (0xC8, 0x10),
    (0xC9, 0x10),
    (0xC6, 0x00),
    (0xE0, 0x0F),
    (0xB5, 0xF0),
    (0xDE, 0x80),
    (0xB5, 0xF0),
    (0xDE, 0x80),
    (0xB2, 0x50),
    (0xB3, 0xFC),
    (0xB4, 0x40),
    (0xB5, 0xC0),
    (0xB6, 0x50),
    (0xB7, 0xFC),
    (0xB8, 0x40),
    (0xB9, 0xC0),
    (0xBA, 0xFF),
    (0xBB, 0xCC),
    (0xBC, 0xA9),
    (0xBD, 0x7D),
    (0xC1, 0x77),
    (0xF0, 0x01),
    (0x70, 0x40),
    (0x71, 0xC0),
    (0x72, 0x31),
    (0x73, 0x78),
    (0x74, 0x58),
    (0x75, 0x20),
    (0x76, 0x81),
    (0x77, 0x8C),
    (0x78, 0x81),
    (0xF4, 0x01),
    (0xF5, 0x00),
    (0xF6, 0x00),
    (0xF0, 0x36),
    (0x40, 0x03),
    (0x41, 0x01),
    (0xF0, 0x39),
    (0x02, 0x70),
    (0xF0, 0x32),
    (0x41, 0x00),
    (0x43, 0x01),
    (0x48, 0x02),
    (0xF0, 0x45),
    (0x09, 0x20),
    (0xF0, 0x33),
    (0x33, 0x10),
    (0xF0, 0x30),
    (0x38, 0x44),
    (0xF0, 0x39),
    (0x07, 0x00),
    (0x08, 0x19),
    (0x47, 0x00),
    (0x48, 0x00),
    (0xF0, 0x37),
    (0x24, 0x31),
    (0xF0, 0x34),
    (0x9F, 0x02),
    (0xA6, 0x51),
    (0xA7, 0x57),
    (0xE8, 0x5F),
    (0xA8, 0x50),
    (0xA9, 0x50),
    (0xE9, 0x50),
    (0xF0, 0x33),
    (0xB3, 0x58),
    (0xB2, 0x78),
    (0xF0, 0x34),
    (0x9F, 0x03),
    (0xA6, 0x51),
    (0xA7, 0x57),
    (0xAA, 0x01),
    (0xAB, 0x28),
    (0xAC, 0x01),
    (0xAD, 0x38),
    (0xF0, 0x33),
    (0x0A, 0x01),
    (0x0B, 0x28),
    (0xF0, 0x33),
    (0x64, 0x0F),
    (0xEC, 0x51),
    (0xED, 0x57),
    (0x06, 0x58),
    (0xE9, 0x58),
    (0xEB, 0x68),
    (0xF0, 0x33),
    (0x64, 0x0F),
    (0xF0, 0x36),
    (0x70, 0xDF),
    (0xB6, 0x40),
    (0xB7, 0x51),
    (0xB8, 0x53),
    (0xB9, 0x57),
    (0xBA, 0x5F),
    (0xB0, 0x84),
    (0xB1, 0x82),
    (0xB2, 0x84),
    (0xB3, 0x88),
    (0xB4, 0x90),
    (0xB5, 0x90),
    (0xF0, 0x36),
    (0x7E, 0x50),
    (0x7F, 0x51),
    (0x77, 0x81),
    (0x78, 0x86),
    (0x79, 0x89),
    (0xF0, 0x36),
    (0x70, 0xDF),
    (0x9C, 0x51),
    (0x9D, 0x57),
    (0x90, 0x54),
    (0x91, 0x54),
    (0x92, 0x56),
    (0xF0, 0x36),
    (0xA0, 0x51),
    (0xA1, 0x57),
    (0x96, 0x33),
    (0x97, 0x43),
    (0x98, 0x43),
    (0xF0, 0x36),
    (0x70, 0xDF),
    (0x7C, 0x40),
    (0x7D, 0x53),
    (0x74, 0xD0),
    (0x75, 0xF0),
    (0x76, 0xF0),
    (0xF0, 0x37),
    (0x0F, 0xD5),
    (0x7A, 0x40),
    (0x7B, 0x57),
    (0x71, 0x09),
    (0x72, 0x09),
    (0x73, 0x05),
    (0xF0, 0x33),
    (0x01, 0x44),
    (0xF0, 0x36),
    (0x37, 0xFB),
    (0xF0, 0x36),
    (0x3C, 0x0D),
    (0xF0, 0x33),
    (0x14, 0x95),
    (0xF0, 0x33),
    (0x8F, 0x80),
    (0xF0, 0x37),
    (0x27, 0x14),
    (0x28, 0x03),
    (0xF0, 0x36),
    (0x37, 0xF4),
    (0xF0, 0x33),
    (0x01, 0x44),
    (0xF0, 0x36),
    (0x79, 0x89),
    (0xF0, 0x34),
    (0xAC, 0x01),
    (0xAD, 0x40),
    (0xF0, 0x33),
    (0xEB, 0x70),
    (0xF0, 0x34),
    (0xA8, 0x50),
    (0xA9, 0x50),
    (0xF0, 0x33),
    (0xB3, 0x58),
    (0xF0, 0x36),
    (0x11, 0x80),
    (0xF0, 0x36),
    (0x41, 0x51),
    (0xF0, 0x3F),
    (0x03, 0x09),
    (0xF0, 0x32),
    (0x0C, 0x06),
    (0x0D, 0x82),
    (0x0E, 0x02),
    (0x0F, 0xEE),
    (0xF0, 0x36),
    (0xEA, 0x09),
    (0xEB, 0xF5),
    (0xEC, 0x11),
    (0xED, 0x27),
    (0xE9, 0x20),
    (0xF0, 0x01),
    (0x79, 0x02), // UYVY
    (0xF0, 0x31),
    (0x00, 0x00), // sleep mode before stream on
];

pub struct CameraInputSignals {
    pub pclk: InputSignal<'static>,
    pub vsync: InputSignal<'static>,
    pub h_enable: InputSignal<'static>,
    pub d0: InputSignal<'static>,
    pub d1: InputSignal<'static>,
    pub d2: InputSignal<'static>,
    pub d3: InputSignal<'static>,
    pub d4: InputSignal<'static>,
    pub d5: InputSignal<'static>,
    pub d6: InputSignal<'static>,
    pub d7: InputSignal<'static>,
}

enum DmaState {
    Idle(Camera<'static, Blocking>, DmaRxBuf),
    Receiving(CameraTransfer<'static, DmaRxBuf, Blocking>),
    Taken,
}

struct DoubleBufferedTextures {
    pixels: [SharedTexturePixels; 2],
    handles: [Handle<Texture<'static>>; 2],
    next_idx: usize,
}

impl DoubleBufferedTextures {
    fn allocate() -> Option<Self> {
        let a_bytes = AlignedBytes::zeroed(CAM_OUT_BYTES, 64)?;
        let b_bytes = AlignedBytes::zeroed(CAM_OUT_BYTES, 64)?;
        let a_px = SharedTexturePixels::new(a_bytes);
        let b_px = SharedTexturePixels::new(b_bytes);
        let a_tex =
            Texture::from_shared_pixels(a_px.clone(), CAM_OUT_W, CAM_OUT_H, ColorFormat::RGB565)
                .ok()?;
        let b_tex =
            Texture::from_shared_pixels(b_px.clone(), CAM_OUT_W, CAM_OUT_H, ColorFormat::RGB565)
                .ok()?;
        Some(Self {
            pixels: [a_px, b_px],
            handles: [Handle::new(a_tex), Handle::new(b_tex)],
            next_idx: 0,
        })
    }
}

/// Diagnostic telemetry snapshot for the `H2` DVP camera pipeline.
#[derive(Clone, Copy, Debug)]
pub struct CameraStats {
    pub sensor: CameraSensorKind,
    pub ok: u32,
    pub partial: u32,
    pub timeout: u32,
    pub arm_err: u32,
    pub upd_fail: u32,
    pub last_rx: usize,
    pub last_flags: u8,
    pub luma_min: u8,
    pub luma_max: u8,
}

pub struct DvpCamera {
    dma_state: DmaState,
    sensor: CameraSensorKind,
    streaming: bool,
    usj_pad_saved: bool,
    arm_ms: u64,
    frames_ok: u32,
    frames_partial: u32,
    frames_timeout: u32,
    frames_arm_err: u32,
    frames_upd_fail: u32,
    last_rx_bytes: usize,
    last_flags: u8,
    luma_min: u8,
    luma_max: u8,
    textures: Option<DoubleBufferedTextures>,
}

impl DvpCamera {
    pub fn new(
        lcd_cam: LCD_CAM<'static>,
        dma_ch: DMA_AXI_CH1<'static>,
        signals: CameraInputSignals,
        psram_dma_buf: &'static mut [u8],
    ) -> Self {
        let lcd_cam = LcdCam::new(lcd_cam);
        // Match Espressif `esp_cam_ctlr_dvp_cam.c` (`vsync` inverted, `DE` mode, VSYNC EOF).
        let cfg = CamConfig::default()
            .with_frequency(Rate::from_mhz(20))
            .with_vh_de_mode(VhdeMode::De)
            .with_eof_mode(EofMode::VsyncSignal)
            .with_invert_vsync(true);
        let camera = Camera::new(lcd_cam.cam, dma_ch, cfg)
            .expect("LCD_CAM Camera init")
            .with_pixel_clock(signals.pclk)
            .with_vsync(signals.vsync)
            .with_h_enable(signals.h_enable)
            .with_data0(signals.d0)
            .with_data1(signals.d1)
            .with_data2(signals.d2)
            .with_data3(signals.d3)
            .with_data4(signals.d4)
            .with_data5(signals.d5)
            .with_data6(signals.d6)
            .with_data7(signals.d7);

        let desc_mem =
            CAM_DESCRIPTORS.init(InternalMemory::new([DmaDescriptor::EMPTY; CAM_DESC_COUNT]));
        let aligned_buf =
            DmaAlignedMut::new(psram_dma_buf).expect("Camera PSRAM DMA buffer must be 64B aligned");
        let dma_buf =
            DmaRxBuf::new(desc_mem.get_mut().unsize(), aligned_buf).expect("Camera DmaRxBuf init");

        Self {
            dma_state: DmaState::Idle(camera, dma_buf),
            sensor: CameraSensorKind::None,
            streaming: false,
            usj_pad_saved: false,
            arm_ms: 0,
            frames_ok: 0,
            frames_partial: 0,
            frames_timeout: 0,
            frames_arm_err: 0,
            frames_upd_fail: 0,
            last_rx_bytes: 0,
            last_flags: 0,
            luma_min: 0,
            luma_max: 0,
            textures: None,
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    pub fn stats(&self) -> CameraStats {
        CameraStats {
            sensor: self.sensor,
            ok: self.frames_ok,
            partial: self.frames_partial,
            timeout: self.frames_timeout,
            arm_err: self.frames_arm_err,
            upd_fail: self.frames_upd_fail,
            last_rx: self.last_rx_bytes,
            last_flags: self.last_flags,
            luma_min: self.luma_min,
            luma_max: self.luma_max,
        }
    }

    fn set_usj_pad_for_dvp(&mut self, disable: bool) {
        // SAFETY: `USB_DEVICE` (`0x2039_1000`) is the built-in USB Serial/JTAG controller,
        // unused by our `USB_OTG_HS` link; disabling its pad frees `GPIO33` (`DVP_D2`)
        // matching Espressif `mosaico_camera.c`.
        let usj = unsafe { esp32s31::USB_DEVICE::steal() };
        if disable {
            self.usj_pad_saved = usj.conf0().read().usb_pad_enable().bit_is_set();
            usj.int_ena().write(|w| unsafe { w.bits(0) });
            usj.conf0().modify(|_, w| w.usb_pad_enable().clear_bit());
        } else if self.usj_pad_saved {
            usj.conf0().modify(|_, w| w.usb_pad_enable().set_bit());
        }
    }

    fn clear_axi_ch1_eof() {
        // SAFETY: `DMA_AXI_CH1` is exclusively owned by `DvpCamera`.
        let dma = unsafe { esp32s31::AXI_DMA::steal() };
        dma.in_ch(1).in_int().clr().write(|w| {
            w.in_suc_eof()
                .clear_bit_by_one()
                .in_err_eof()
                .clear_bit_by_one()
                .in_dscr_empty()
                .clear_bit_by_one()
                .in_dscr_err()
                .clear_bit_by_one()
        });
    }

    fn axi_ch1_int_flags() -> u8 {
        // SAFETY: `DMA_AXI_CH1` is exclusively owned by `DvpCamera`.
        let dma = unsafe { esp32s31::AXI_DMA::steal() };
        let raw = dma.in_ch(1).in_int().raw().read();
        u8::from(raw.in_suc_eof().bit_is_set())
            | (u8::from(raw.in_err_eof().bit_is_set()) << 1)
            | (u8::from(raw.in_dscr_empty().bit_is_set()) << 2)
            | (u8::from(raw.in_dscr_err().bit_is_set()) << 3)
    }

    /// Match Espressif `cam_ll_stop` + `esp-idf-dvp-frame-capture-stability.patch`:
    /// clear `cam_start`, latch with `cam_update`, and flush the async RX FIFO.
    fn stop_and_flush_cam_hw() {
        // SAFETY: `LCD_CAM` camera block is exclusively owned by `DvpCamera`.
        let lcd_cam = unsafe { esp32s31::LCD_CAM::steal() };
        lcd_cam.cam_ctrl1().modify(|_, w| w.cam_start().clear_bit());
        lcd_cam.cam_ctrl().modify(|_, w| w.cam_update().set_bit());
        lcd_cam
            .cam_ctrl1()
            .modify(|_, w| w.cam_afifo_reset().set_bit());
        lcd_cam
            .cam_ctrl1()
            .modify(|_, w| w.cam_afifo_reset().clear_bit());
    }

    fn sccb_read_a16v8(bus: &mut SlotBus, addr: u8, reg: u16) -> Option<u8> {
        let mut out = [0u8; 1];
        if bus.write_read(addr, &reg.to_be_bytes(), &mut out) {
            Some(out[0])
        } else {
            None
        }
    }

    fn sccb_write_a16v8(bus: &mut SlotBus, addr: u8, reg: u16, val: u8) -> bool {
        let [hi, lo] = reg.to_be_bytes();
        bus.write(addr, &[hi, lo, val])
    }

    fn sc101iot_read_a16v8(bus: &mut SlotBus, reg: u16) -> Option<u8> {
        let [page, lo] = reg.to_be_bytes();
        if !bus.write(SC101IOT_SCCB_ADDR, &[0xF0, page]) {
            return None;
        }
        let mut out = [0u8; 1];
        if bus.write_read(SC101IOT_SCCB_ADDR, &[lo], &mut out) {
            Some(out[0])
        } else {
            None
        }
    }

    fn sc101iot_write_a16v8(bus: &mut SlotBus, reg: u16, val: u8) -> bool {
        let [page, lo] = reg.to_be_bytes();
        bus.write(SC101IOT_SCCB_ADDR, &[0xF0, page]) && bus.write(SC101IOT_SCCB_ADDR, &[lo, val])
    }

    fn probe_and_init_sensor(bus: &mut SlotBus) -> CameraSensorKind {
        let delay = Delay::new();

        // 1. Try OV3640 (V1.2, SCCB 0x3C, PID 0x364C or 0x3641).
        if let (Some(h), Some(l)) = (
            Self::sccb_read_a16v8(bus, OV3640_SCCB_ADDR, 0x300A),
            Self::sccb_read_a16v8(bus, OV3640_SCCB_ADDR, 0x300B),
        ) {
            let pid = u16::from_be_bytes([h, l]);
            if pid == OV3640_PID_1 || pid == OV3640_PID_2 {
                for &(reg, val) in OV3640_VGA_RGB565_LE {
                    if !Self::sccb_write_a16v8(bus, OV3640_SCCB_ADDR, reg, val) {
                        return CameraSensorKind::None;
                    }
                    if reg == 0x3012 && val == 0x80 {
                        delay.delay_millis(5);
                    }
                }
                for &(reg, val) in OV3640_ADVANCED_AWB {
                    let _ = Self::sccb_write_a16v8(bus, OV3640_SCCB_ADDR, reg, val);
                }
                if let Some(awb) = Self::sccb_read_a16v8(bus, OV3640_SCCB_ADDR, 0x332B) {
                    let _ = Self::sccb_write_a16v8(bus, OV3640_SCCB_ADDR, 0x332B, awb & !0x08);
                }
                let _ = Self::sccb_write_a16v8(bus, OV3640_SCCB_ADDR, 0x3086, 0x00);
                return CameraSensorKind::Ov3640;
            }
        }

        // 2. Try SC101IOT (V1.4, SCCB 0x68, PID 0xDA4A via 0xF0 page register).
        if let (Some(h), Some(l)) = (
            Self::sc101iot_read_a16v8(bus, 0x31F7),
            Self::sc101iot_read_a16v8(bus, 0x31F8),
        ) {
            let pid = u16::from_be_bytes([h, l]);
            if pid == SC101IOT_PID {
                // Soft reset
                let _ = Self::sc101iot_write_a16v8(bus, 0x3103, 0x01);
                delay.delay_millis(6);
                for &(reg, val) in SC101IOT_VGA_UYVY {
                    if !bus.write(SC101IOT_SCCB_ADDR, &[reg, val]) {
                        return CameraSensorKind::None;
                    }
                }
                // Official ESP-Mosaico SC101IOT PCLK delay fix (`0x3640` bits [1:0] = 0).
                if let Some(cur) = Self::sc101iot_read_a16v8(bus, 0x3640) {
                    let _ = Self::sc101iot_write_a16v8(bus, 0x3640, cur & !0x03);
                }
                // Stream ON (`0x3100` bit 0 = 1).
                let cur = Self::sc101iot_read_a16v8(bus, 0x3100).unwrap_or(0);
                let _ = Self::sc101iot_write_a16v8(bus, 0x3100, cur | 0x01);
                return CameraSensorKind::Sc101iot;
            }
        }

        CameraSensorKind::None
    }

    /// Wake the `H2` camera sensor, configure SCCB format, and arm DVP DMA reception.
    pub fn start(
        &mut self,
        bus: &mut SlotBus,
        reset_pin: &mut Flex<'_>,
        pwdn_pin: &mut Flex<'_>,
        addr_d4_pin: &mut Flex<'_>,
    ) -> CameraSensorKind {
        if self.streaming {
            return self.sensor;
        }
        let delay = Delay::new();

        // Release `GPIO14` (`DVP_D4`) as floating input (Camera EEPROM is hardwired to `0x50`).
        addr_d4_pin.set_output_enable(false);
        addr_d4_pin.apply_input_config(&InputConfig::default().with_pull(Pull::None));
        addr_d4_pin.set_input_enable(true);

        // Free `GPIO33` (`DVP_D2`) from the built-in USB Serial/JTAG PHY.
        self.set_usj_pad_for_dvp(true);

        // Exact `mosaico_camera.c` board-level power-on reset sequence:
        //   RESET=0, PWDN=1 (12 ms) -> PWDN=0 (22 ms) -> RESET=1 (22 ms).
        reset_pin.apply_output_config(&OutputConfig::default());
        reset_pin.set_low();
        reset_pin.set_output_enable(true);
        pwdn_pin.apply_output_config(&OutputConfig::default());
        pwdn_pin.set_high();
        pwdn_pin.set_output_enable(true);
        delay.delay_millis(12);

        pwdn_pin.set_low();
        delay.delay_millis(22);

        reset_pin.set_high();
        delay.delay_millis(22);

        let sensor = Self::probe_and_init_sensor(bus);
        if sensor == CameraSensorKind::None {
            pwdn_pin.set_high();
            reset_pin.set_low();
            self.set_usj_pad_for_dvp(false);
            self.restore_addr_d4(addr_d4_pin);
            return CameraSensorKind::None;
        }

        if self.textures.is_none() {
            self.textures = DoubleBufferedTextures::allocate();
        }
        if self.textures.is_none() {
            pwdn_pin.set_high();
            reset_pin.set_low();
            self.set_usj_pad_for_dvp(false);
            self.restore_addr_d4(addr_d4_pin);
            return CameraSensorKind::None;
        }

        self.sensor = sensor;
        self.streaming = true;
        self.arm_next_transfer();
        sensor
    }

    fn restore_addr_d4(&self, addr_d4_pin: &mut Flex<'_>) {
        addr_d4_pin.apply_output_config(&OutputConfig::default());
        addr_d4_pin.set_low();
        addr_d4_pin.set_output_enable(true);
    }

    fn arm_next_transfer(&mut self) {
        let state = core::mem::replace(&mut self.dma_state, DmaState::Taken);
        match state {
            DmaState::Idle(camera, mut buf) => {
                buf.set_length(CAM_DMA_BYTES);
                Self::clear_axi_ch1_eof();
                match camera.receive(buf) {
                    Ok(xfer) => {
                        // Match Espressif `cam_hal.c` (`cam_ll_enable_stop_signal(hw, 0)`):
                        // prevent transient FIFO backpressure from permanently clearing `cam_start`.
                        // SAFETY: `LCD_CAM` camera block is exclusively owned by `DvpCamera`.
                        let lcd_cam = unsafe { esp32s31::LCD_CAM::steal() };
                        lcd_cam.cam_ctrl().modify(|_, w| {
                            w.cam_stop_en().clear_bit();
                            w.cam_update().set_bit()
                        });
                        self.arm_ms = now_ms();
                        self.dma_state = DmaState::Receiving(xfer);
                    }
                    Err((_, cam, b)) => {
                        self.frames_arm_err = self.frames_arm_err.wrapping_add(1);
                        self.dma_state = DmaState::Idle(cam, b);
                    }
                }
            }
            other => {
                self.dma_state = other;
            }
        }
    }

    /// Stop DVP capture, sleep the camera sensor (`PWDN=1`, `RESET=0`), and restore shared pins.
    pub fn stop(
        &mut self,
        reset_pin: &mut Flex<'_>,
        pwdn_pin: &mut Flex<'_>,
        addr_d4_pin: &mut Flex<'_>,
        keep_camera_sleep_pins: bool,
    ) {
        let state = core::mem::replace(&mut self.dma_state, DmaState::Taken);
        match state {
            DmaState::Receiving(xfer) => {
                let (cam, buf) = xfer.stop();
                Self::stop_and_flush_cam_hw();
                Self::clear_axi_ch1_eof();
                self.dma_state = DmaState::Idle(cam, buf);
            }
            other => {
                self.dma_state = other;
            }
        }
        if self.streaming {
            self.streaming = false;
            self.set_usj_pad_for_dvp(false);
        }
        if keep_camera_sleep_pins {
            pwdn_pin.apply_output_config(&OutputConfig::default());
            pwdn_pin.set_high();
            pwdn_pin.set_output_enable(true);
            reset_pin.apply_output_config(&OutputConfig::default());
            reset_pin.set_low();
            reset_pin.set_output_enable(true);
        } else {
            pwdn_pin.set_output_enable(false);
            reset_pin.set_output_enable(false);
        }
        self.restore_addr_d4(addr_d4_pin);
    }

    /// Non-blocking frame poll called from `SubboardManager::poll`.
    /// Returns `Some(Handle<Texture>)` whenever a complete VSYNC-aligned frame finishes.
    pub fn poll_frame(&mut self) -> Option<Handle<Texture<'static>>> {
        if !self.streaming {
            return None;
        }
        let (int_flags, cam_stopped) = match &self.dma_state {
            DmaState::Receiving(xfer) => (Self::axi_ch1_int_flags(), xfer.is_done()),
            DmaState::Idle(_, _) => {
                self.arm_next_transfer();
                return None;
            }
            DmaState::Taken => return None,
        };
        let finished = int_flags != 0 || cam_stopped;
        let timed_out = !finished && now_ms().saturating_sub(self.arm_ms) >= 1200;
        if !finished && !timed_out {
            return None;
        }
        self.last_flags = int_flags | (u8::from(cam_stopped) << 4) | (u8::from(timed_out) << 5);

        let state = core::mem::replace(&mut self.dma_state, DmaState::Taken);
        let DmaState::Receiving(xfer) = state else {
            self.dma_state = state;
            return None;
        };
        let (cam, buf) = xfer.stop();
        Self::stop_and_flush_cam_hw();
        Self::clear_axi_ch1_eof();

        // `number_of_received_bytes()` also runs `sync_received_from_dma()` (L1 D-cache
        // invalidation on descriptors + every received PSRAM buffer chunk).
        let rx_bytes = buf.number_of_received_bytes();
        self.last_rx_bytes = rx_bytes;

        let mut published = None;
        if timed_out {
            self.frames_timeout = self.frames_timeout.wrapping_add(1);
        } else if rx_bytes >= CAM_FRAME_BYTES {
            if let Some(tex) = self.textures.as_mut() {
                let idx = tex.next_idx;
                let src = &buf.as_slice()[..CAM_FRAME_BYTES];
                let sensor = self.sensor;
                let updated = tex.pixels[idx].update(|dst| {
                    match sensor {
                        CameraSensorKind::Ov3640 => {
                            downsample_rgb565_640x480_to_160x120(src, dst);
                        }
                        CameraSensorKind::Sc101iot => {
                            downsample_uyvy_640x480_to_rgb565_160x120(src, dst);
                        }
                        CameraSensorKind::None => {}
                    }
                    let mut lo = 255u8;
                    let mut hi = 0u8;
                    let step = (dst.len() / 2 / 64).max(1);
                    let mut p = 0usize;
                    while p * 2 + 1 < dst.len() {
                        let px = u16::from_le_bytes([dst[p * 2], dst[p * 2 + 1]]);
                        let g = (((px >> 5) & 0x3F) << 2) as u8;
                        if g < lo {
                            lo = g;
                        }
                        if g > hi {
                            hi = g;
                        }
                        p += step;
                    }
                    (lo, hi)
                });
                if let Some((lo, hi)) = updated {
                    self.luma_min = lo;
                    self.luma_max = hi;
                    tex.next_idx = idx ^ 1;
                    self.frames_ok = self.frames_ok.wrapping_add(1);
                    published = Some(tex.handles[idx].clone());
                } else {
                    self.frames_upd_fail = self.frames_upd_fail.wrapping_add(1);
                }
            }
        } else {
            // Partial startup frame (DMA armed mid-frame); discard and re-arm cleanly at VSYNC.
            self.frames_partial = self.frames_partial.wrapping_add(1);
        }

        self.dma_state = DmaState::Idle(cam, buf);
        self.arm_next_transfer();
        published
    }
}
