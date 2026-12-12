#![no_std]
#![no_main]

extern crate alloc;

#[cfg(feature = "ble")]
use embassy_executor::Spawner;
#[cfg(feature = "ble")]
use esp_hal::clock::CpuClock;
#[cfg(feature = "ble")]
use esp_hal::timer::timg::TimerGroup;
use esp_hal::{
    gpio::{Level, Output, OutputConfig},
    spi::{
        Mode as SpiMode,
        master::{Config as SpiConfig, Spi},
    },
    time::{Instant, Rate},
};
use mirui::core::cache::MaxSize;
use mirui::prelude::*;
use mirui::render::font::{Font, FontManager, FontToken};
use mirui::render::texture::ColorFormat;
use mirui::surface::framebuf::FramebufSurface;
use mirui::ui::layout::{AlignItems, JustifyContent};
use mirui::ui::widgets::Text;
use mirui_live::device::{LiveHost, LiveLimits};
#[cfg(feature = "ble")]
use mirui_live::wire::ByteStream;
use mirui_live::wire::{CobsLink, DEFAULT_MAX_ENCODED_FRAME};
use mirvm::VmRuntime;

#[cfg(feature = "ble")]
mod ble;
mod board;
mod palette;
mod serial;

use board::{H, St7735, W};
use serial::UsbSerialStream;

esp_bootloader_esp_idf::esp_app_desc!();

const UI_FONT_MIRX: &[u8] = include_bytes!("../assets/ui_geist.mirx");

struct UsjPanicWriter;

impl UsjPanicWriter {
    fn write_bytes(&mut self, bytes: &[u8]) {
        const EP1: *mut u32 = 0x6004_3000 as *mut u32;
        const EP1_CONF: *mut u32 = 0x6004_3004 as *mut u32;
        for &b in bytes {
            let mut spins = 0u32;
            while unsafe { core::ptr::read_volatile(EP1_CONF) } & 0x02 == 0 {
                spins += 1;
                if spins > 200_000 {
                    return;
                }
            }
            unsafe { core::ptr::write_volatile(EP1, u32::from(b)) };
        }
        unsafe { core::ptr::write_volatile(EP1_CONF, 0x01) };
    }

    fn write_u32(&mut self, mut v: u32) {
        let mut buf = [0u8; 10];
        let mut i = buf.len();
        if v == 0 {
            self.write_bytes(b"0");
            return;
        }
        while v > 0 {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.write_bytes(&buf[i..]);
    }
    fn write_hex(&mut self, v: u32) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut buf = [0u8; 8];
        for i in 0..8 {
            buf[i] = HEX[((v >> ((7 - i) * 4)) & 0xF) as usize];
        }
        self.write_bytes(&buf);
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    let mut fp: u32;
    let sp: u32;
    unsafe {
        core::arch::asm!("mv {0}, s0", "mv {1}, sp", out(reg) fp, out(reg) sp);
    }
    let mut w = UsjPanicWriter;
    w.write_bytes(b"\r\n!!! PANIC free=");
    w.write_u32(esp_alloc::HEAP.free() as u32);
    w.write_bytes(b" sp=0x");
    w.write_hex(sp);
    w.write_bytes(b" bt=");
    for _ in 0..10 {
        if fp < 0x3fc8_0000 || fp > 0x3fce_0000 || (fp & 3) != 0 {
            break;
        }
        let ret_addr = unsafe { ((fp - 4) as *const u32).read_volatile() };
        let prev_fp = unsafe { ((fp - 8) as *const u32).read_volatile() };
        w.write_bytes(b"0x");
        w.write_hex(ret_addr);
        w.write_bytes(b",");
        if prev_fp <= fp {
            break;
        }
        fp = prev_fp;
    }
    w.write_bytes(b"\r\n");
    for _ in 0..4_000_000u32 {
        core::hint::spin_loop();
    }
    esp_hal::system::software_reset()
}

fn esp_clock_ns() -> u64 {
    Instant::now()
        .duration_since_epoch()
        .as_micros()
        .saturating_mul(1000)
}

/// Dual-transport [`ByteStream`] multiplexing USB-Serial-JTAG and BLE NUS.
///
/// Automatically routes replies back over whichever link received the latest bytes,
/// so both Web Serial / Bridge WS and Web Bluetooth (BLE) work out of the box.
#[cfg(feature = "ble")]
struct DualStream<'d> {
    usb: UsbSerialStream<'d>,
    ble: ble::BleNusStream,
    active_ble: bool,
}

#[cfg(feature = "ble")]
impl<'d> DualStream<'d> {
    fn new(usb: UsbSerialStream<'d>, ble: ble::BleNusStream) -> Self {
        Self {
            usb,
            ble,
            active_ble: false,
        }
    }
}

#[cfg(feature = "ble")]
impl ByteStream for DualStream<'_> {
    type Error = ();

    fn read_nonblocking(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        if ble::is_connected() {
            let n = self.ble.read_nonblocking(buf)?;
            if n > 0 {
                self.active_ble = true;
                return Ok(n);
            }
        } else {
            self.active_ble = false;
        }

        let n = self.usb.read_nonblocking(buf)?;
        if n > 0 {
            self.active_ble = false;
        }
        Ok(n)
    }

    fn write_nonblocking(&mut self, data: &[u8]) -> Result<usize, ()> {
        if self.active_ble && ble::is_connected() {
            self.ble.write_nonblocking(data)
        } else {
            self.usb.write_nonblocking(data)
        }
    }

    fn flush(&mut self) -> Result<(), ()> {
        if self.active_ble && ble::is_connected() {
            self.ble.flush()
        } else {
            self.usb.flush()
        }
    }
}

#[compose]
fn splash_view() -> Entity {
    #[cfg(feature = "ble")]
    let subtitle = "USB + BLE mirui-c3";
    #[cfg(not(feature = "ble"))]
    let subtitle = "Waiting Host...";

    ui! {
        Column (
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 10,
            gap: 6,
            align: AlignItems::Center,
            justify: JustifyContent::Center,
            bg_color: ColorToken::Surface
        ) {
            Text (
                "mirui live",
                font_size: 16,
                text_color: ColorToken::Primary
            )
            Text (
                "ESP32-C3 mirvm",
                font_size: 12,
                text_color: ColorToken::OnSurface
            )
            Column (
                padding: Padding::hv(8, 4),
                border_radius: 6,
                bg_color: ColorToken::SurfaceVariant,
                align: AlignItems::Center
            ) {
                Text (
                    "128x128 READY",
                    font_size: 10,
                    text_color: ColorToken::Success
                )
            }
            Text (
                subtitle,
                font_size: 10,
                text_color: ColorToken::OnSurfaceVariant
            )
        }
    }
}

fn setup_display_and_app<L>(
    spi2: esp_hal::peripherals::SPI2<'static>,
    gpio5: esp_hal::peripherals::GPIO5<'static>,
    gpio4: esp_hal::peripherals::GPIO4<'static>,
    gpio6: esp_hal::peripherals::GPIO6<'static>,
    gpio7: esp_hal::peripherals::GPIO7<'static>,
    gpio3: esp_hal::peripherals::GPIO3<'static>,
    gpio2: esp_hal::peripherals::GPIO2<'static>,
    live: &mut LiveHost<L>,
) -> App<FramebufSurface<impl FnMut(&[u8], PhysicalRect) + use<L>>>
where
    L: mirui_live::wire::LiveLink,
{
    let spi = Spi::new(
        spi2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(32))
            .with_mode(SpiMode::_0),
    )
    .unwrap()
    .with_sck(gpio5)
    .with_mosi(gpio4);

    let cs = Output::new(gpio6, Level::High, OutputConfig::default());
    let dc = Output::new(gpio7, Level::Low, OutputConfig::default());
    let mut rst = Output::new(gpio3, Level::High, OutputConfig::default());
    let mut bl = Output::new(gpio2, Level::Low, OutputConfig::default());

    let mut lcd = St7735 { spi, dc, cs };
    lcd.init(&mut rst);
    bl.set_high();

    let xray_for_flush = live.xray_shared();
    let surface = FramebufSurface::with_format(
        W,
        H,
        ColorFormat::RGB565Swapped,
        move |buf: &[u8], area: PhysicalRect| {
            let xray = xray_for_flush.borrow();
            lcd.push_region_with_xray(
                buf,
                W,
                area.x(),
                area.y(),
                area.width(),
                area.height(),
                &xray,
            );
        },
    );

    let mut app = App::new(surface);
    app.with_theme(palette::studio(true));
    app.with_default_widgets().with_default_systems();
    app.with_offscreen_pool_budget(0);

    // Zero-copy static Geist 12px font borrowed straight from Flash.
    let limits = &mirx::reader::PayloadLimits::HOST;
    if let Ok(base_font) = Font::from_mirx("Geist Studio", 12, UI_FONT_MIRX, limits) {
        #[cfg(feature = "ble")]
        let font_cache_bytes = 16 * 1024;
        #[cfg(not(feature = "ble"))]
        let font_cache_bytes = 24 * 1024;

        let fonts = FontManager::new(MaxSize::Bytes(font_cache_bytes), base_font.clone());
        fonts.add_static(FontToken::Heading, base_font.clone());
        fonts.add_static(FontToken::Mono, base_font);
        app.with_fonts(fonts);
    }

    mirui::core::time::set_clock(esp_clock_ns);
    app.add_resource(MonoClock::manual(0));
    live.attach(&mut app);

    if let Some(rt) = app.world.resource_mut::<VmRuntime>() {
        let mut lim = rt.vm_limits();
        lim.max_call_depth = 12;
        lim.value_stack_slots = 8 * 64;
        lim.string_bytes = 8 * 1024;
        lim.heap_bytes = 8 * 1024;
        rt.set_vm_limits(lim);
    }

    let root = app.spawn_root().id();
    app.compose(root, splash_view());
    let _ = app.prepare_text_layout();
    app.step();
    let _ = app.render();

    app
}

#[cfg(feature = "ble")]
#[esp_rtos::main]
async fn main(spawner: Spawner) {
    // Reclaim 64 KB bootloader DRAM + 220 KB main heap = 284 KB total heap,
    // leaving ~27 KB stack (measured peak stack during hot-reload is ~11.5 KB).
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 220 * 1024);

    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    spawner.spawn(ble::ble_task(peripherals.BT).expect("spawn ble_task"));

    let usb_stream = UsbSerialStream::new(
        peripherals.USB_DEVICE,
        peripherals.GPIO19,
        peripherals.GPIO18,
    );
    let dual_stream = DualStream::new(usb_stream, ble::BleNusStream::new());
    let link = CobsLink::<_, DEFAULT_MAX_ENCODED_FRAME>::new(dual_stream);

    let mut limits = LiveLimits::mcu_256k();
    limits.window_size = 6;

    let mut live = LiveHost::new(link)
        .with_device_name("ESP32-C3 BLE")
        .with_token("playground")
        .with_limits(limits)
        .with_free_heap_fn(|| esp_alloc::HEAP.free())
        .with_theme_resolver(palette::studio);

    let mut app = setup_display_and_app(
        peripherals.SPI2,
        peripherals.GPIO5,
        peripherals.GPIO4,
        peripherals.GPIO6,
        peripherals.GPIO7,
        peripherals.GPIO3,
        peripherals.GPIO2,
        &mut live,
    );

    let reason = esp_hal::system::reset_reason();
    live.send_log(
        0,
        &alloc::format!(
            "ESP32-C3 ready (USB+BLE) reset={reason:?} free={}",
            esp_alloc::HEAP.free()
        ),
    );

    loop {
        let frame_t0 = esp_clock_ns();
        let report = live.tick(&mut app, frame_t0);
        if !report.transfer_active {
            let elapsed_us = (esp_clock_ns().saturating_sub(frame_t0) / 1000) as u32;
            if elapsed_us > 0 {
                live.record_frame_us(elapsed_us);
            }
        }
        // Yield immediately during active wire/transfer traffic; sleep 1ms when idle
        // so the Embassy BLE HCI & GATT task stays ultra-responsive.
        if report.transfer_active || report.frames_handled > 0 || report.model_deltas_sent > 0 {
            embassy_futures::yield_now().await;
        } else {
            embassy_time::Timer::after_millis(1).await;
        }
    }
}

#[cfg(not(feature = "ble"))]
#[esp_hal::main]
fn main() -> ! {
    esp_alloc::heap_allocator!(size: 252 * 1024);
    let peripherals = esp_hal::init(esp_hal::Config::default());

    let usb_stream = UsbSerialStream::new(
        peripherals.USB_DEVICE,
        peripherals.GPIO19,
        peripherals.GPIO18,
    );
    let link = CobsLink::<_, DEFAULT_MAX_ENCODED_FRAME>::new(usb_stream);

    let mut live = LiveHost::new(link)
        .with_device_name("ESP32-C3")
        .with_token("playground")
        .with_limits(LiveLimits::mcu_256k())
        .with_free_heap_fn(|| esp_alloc::HEAP.free())
        .with_theme_resolver(palette::studio);

    let mut app = setup_display_and_app(
        peripherals.SPI2,
        peripherals.GPIO5,
        peripherals.GPIO4,
        peripherals.GPIO6,
        peripherals.GPIO7,
        peripherals.GPIO3,
        peripherals.GPIO2,
        &mut live,
    );

    live.send_log(0, "ESP32-C3 mirui-live host ready");

    loop {
        let frame_t0 = esp_clock_ns();
        let report = live.tick(&mut app, frame_t0);
        if !report.transfer_active {
            let elapsed_us = (esp_clock_ns().saturating_sub(frame_t0) / 1000) as u32;
            if elapsed_us > 0 {
                live.record_frame_us(elapsed_us);
            }
        }
    }
}
