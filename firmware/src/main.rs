#![no_std]
#![no_main]

extern crate alloc;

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
use mirui_live::wire::{CobsLink, DEFAULT_MAX_ENCODED_FRAME};
use mirvm::VmRuntime;

mod board;
mod palette;
mod serial;

use board::{H, St7735, W};
use serial::UsbSerialStream;

esp_bootloader_esp_idf::esp_app_desc!();

const UI_FONT_MIRX: &[u8] = include_bytes!("../assets/ui_geist.mirx");

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    esp_hal::system::software_reset()
}

fn esp_clock_ns() -> u64 {
    Instant::now()
        .duration_since_epoch()
        .as_micros()
        .saturating_mul(1000)
}

#[compose]
fn splash_view() -> Entity {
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
                "Waiting Host...",
                font_size: 10,
                text_color: ColorToken::OnSurfaceVariant
            )
        }
    }
}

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

    let spi = Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(32))
            .with_mode(SpiMode::_0),
    )
    .unwrap()
    .with_sck(peripherals.GPIO5)
    .with_mosi(peripherals.GPIO4);

    let cs = Output::new(peripherals.GPIO6, Level::High, OutputConfig::default());
    let dc = Output::new(peripherals.GPIO7, Level::Low, OutputConfig::default());
    let mut rst = Output::new(peripherals.GPIO3, Level::High, OutputConfig::default());
    let mut bl = Output::new(peripherals.GPIO2, Level::Low, OutputConfig::default());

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
        let fonts = FontManager::new(MaxSize::Bytes(24 * 1024), base_font.clone());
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
