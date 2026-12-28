#![no_std]
#![no_main]

extern crate alloc;

use core::cell::Cell;
use critical_section::Mutex;
#[cfg(feature = "ble")]
use embassy_executor::Spawner;
#[cfg(not(feature = "ble"))]
use esp_hal::delay::Delay;
#[cfg(feature = "ble")]
use esp_hal::timer::timg::TimerGroup;
use esp_hal::{
    clock::CpuClock,
    gpio::{Level, Output, OutputConfig},
    spi::{
        Mode as SpiMode,
        master::{Config as SpiConfig, Spi, SpiDma},
    },
    time::{Instant, Rate},
};
use mirui::app::StepOutcome;
use mirui::core::cache::MaxSize;
use mirui::prelude::*;
use mirui::render::SwQuality;
use mirui::render::font::{Font, FontManager, FontToken};
use mirui::render::texture::ColorFormat;
use mirui::surface::framebuf::{FramebufSurface, NoInput};
use mirui::ui::layout::{AlignItems, JustifyContent};
use mirui_live::device::{LiveHost, LiveLimits, LivePollReport, LivePreview};
#[cfg(not(feature = "ble"))]
use mirui_live::wire::{CobsLink, DEFAULT_MAX_ENCODED_FRAME};
use mirui_live::wire::{DeviceShell, ShellKind};
use mirvm::{VerifyLimits, VmLimits};

#[cfg(feature = "audio")]
mod audio;
#[cfg(feature = "ble")]
mod ble;
mod board;
#[cfg(feature = "ble")]
mod dual;
mod palette;
mod serial;

use board::{DEVICE_NAME, H, St7735, W};
use serial::UsbSerialStream;

esp_bootloader_esp_idf::esp_app_desc!();

#[cfg(not(feature = "audio"))]
const ESP32C3_PROFILE: mirvm::NativeProfile = include!("esp32c3_profile.rs");
#[cfg(feature = "audio")]
const ESP32C3_PROFILE: mirvm::NativeProfile = include!("esp32c3_audio_profile.rs");

const UI_FONT_MIRX: &[u8] = include_bytes!("../assets/ui_geist.mirx");

#[repr(C, align(32))]
struct StaticFramebuf([u8; W as usize * H as usize * 2]);

static FRAMEBUF_TAKEN: Mutex<Cell<bool>> = Mutex::new(Cell::new(false));
static mut FRAMEBUF: StaticFramebuf = StaticFramebuf([0u8; W as usize * H as usize * 2]);

fn take_framebuf() -> &'static mut [u8] {
    let first = critical_section::with(|cs| {
        let taken = FRAMEBUF_TAKEN.borrow(cs);
        if taken.get() {
            false
        } else {
            taken.set(true);
            true
        }
    });
    assert!(first, "static framebuffer already acquired");
    // SAFETY: `FRAMEBUF_TAKEN` guarantees this mutable reference is created at most once.
    unsafe { &mut (*core::ptr::addr_of_mut!(FRAMEBUF)).0 }
}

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
        if !(0x3fc8_0000..=0x3fce_0000).contains(&fp) || (fp & 3) != 0 {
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

#[compose]
fn splash_view() -> Entity {
    #[cfg(feature = "ble")]
    let subtitle = "USB + BLE";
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
                DEVICE_NAME,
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

type Display = St7735<'static, SpiDma<'static, esp_hal::Blocking>>;

#[allow(clippy::too_many_arguments)]
fn init_display(
    spi2: esp_hal::peripherals::SPI2<'static>,
    dma_ch1: esp_hal::peripherals::DMA_CH1<'static>,
    gpio5: esp_hal::peripherals::GPIO5<'static>,
    gpio4: esp_hal::peripherals::GPIO4<'static>,
    gpio6: esp_hal::peripherals::GPIO6<'static>,
    gpio7: esp_hal::peripherals::GPIO7<'static>,
    gpio3: esp_hal::peripherals::GPIO3<'static>,
    gpio2: esp_hal::peripherals::GPIO2<'static>,
) -> Display {
    // DRAM slices (the static BSS framebuffer and stack buffers) use zero-copy
    // in-place GDMA directly; tiny copy buffers only cover Flash `.rodata` slices,
    // and transfers < 32 B use direct SPI FIFO writes without DMA setup overhead.
    let rx_buf = esp_hal::dma_rx_buffer!(16).expect("spi dma rx");
    let tx_buf = esp_hal::dma_tx_buffer!(64).expect("spi dma tx");
    let spi = Spi::new(
        spi2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(32))
            .with_mode(SpiMode::_0)
            .with_min_async_transfer_size(32),
    )
    .unwrap()
    .with_sck(gpio5)
    .with_mosi(gpio4)
    .with_dma(dma_ch1)
    .with_buffers(rx_buf, tx_buf);

    let cs = Output::new(gpio6, Level::High, OutputConfig::default());
    let dc = Output::new(gpio7, Level::Low, OutputConfig::default());
    let mut rst = Output::new(gpio3, Level::High, OutputConfig::default());
    let mut bl = Output::new(gpio2, Level::Low, OutputConfig::default());

    let mut lcd = St7735 { spi, dc, cs };
    lcd.init(&mut rst);
    bl.set_high();

    lcd
}

/// Keep frequent small edits in RAM. With two mapped slots the running
/// program need not share its receive buffer with the next upload.
fn device_host<L: mirui_live::wire::LiveLink>(
    link: L,
    flash: esp_hal::peripherals::FLASH<'static>,
    window_size: u8,
) -> LiveHost<L> {
    const RAM_UPLOAD: usize = 16 * 1024;
    let mut limits = LiveLimits::mcu_256k();
    limits.window_size = window_size;
    let mut live = LiveHost::new(link)
        .with_device_name(DEVICE_NAME)
        .with_free_heap_fn(|| esp_alloc::HEAP.free())
        .with_theme_resolver(palette::studio)
        .with_shell(DeviceShell {
            kind: ShellKind::DevBoard,
            ..DeviceShell::default()
        });
    if let Ok(storage) = mirui_live_esp32c3::open(flash) {
        limits.max_module_bytes = mirui_live_esp32c3::CAPACITY;
        live = live.with_module_storage(storage, RAM_UPLOAD);
    }
    live.with_limits(limits)
}

fn build_preview<L, F, S>(
    live: &mut LiveHost<L>,
    surface: FramebufSurface<F, NoInput, S>,
) -> App<FramebufSurface<F, NoInput, S>>
where
    L: mirui_live::wire::LiveLink,
    F: FnMut(&[u8], PhysicalRect),
    S: AsRef<[u8]> + AsMut<[u8]>,
{
    let builder = App::builder(surface)
        .config(AppConfig::mcu_standard())
        .sw_quality(SwQuality::CRISP)
        .theme(palette::studio(true))
        .manual_clock();

    // Zero-copy static Geist 12px font borrowed straight from Flash.
    let limits = &mirx::reader::PayloadLimits::HOST;
    let mut app =
        if let Ok(base_font) = Font::from_mirx_with("Geist Studio", 12, UI_FONT_MIRX, limits) {
            #[cfg(feature = "ble")]
            let font_cache_bytes = 16 * 1024;
            #[cfg(not(feature = "ble"))]
            let font_cache_bytes = 24 * 1024;

            let fonts = FontManager::new(MaxSize::Bytes(font_cache_bytes), base_font.clone());
            fonts.add_static(FontToken::Heading, base_font.clone());
            fonts.add_static(FontToken::Mono, base_font);
            builder.fonts(fonts).build()
        } else {
            builder.build()
        };

    let vm = live.attach_with_profile(&mut app, ESP32C3_PROFILE);
    // The control-flow verifier uses at most six bytes per instruction
    // of the largest function. Keep that temporary buffer within 12 KiB.
    vm.limits = VerifyLimits {
        max_function_instructions: 2048,
        max_instructions: 32768,
        ..VerifyLimits::default()
    };
    vm.set_vm_limits(VmLimits::mcu_standard());

    app
}

fn display_surface<L>(
    mut lcd: Display,
    live: &LiveHost<L>,
) -> FramebufSurface<impl FnMut(&[u8], PhysicalRect) + use<L>, NoInput, &'static mut [u8]>
where
    L: mirui_live::wire::LiveLink,
{
    mirui::core::time::set_clock(esp_clock_ns);
    let xray_for_flush = live.xray_shared();
    FramebufSurface::from_buffer(
        take_framebuf(),
        W,
        H,
        ColorFormat::RGB565Swapped,
        move |buf: &[u8], area: PhysicalRect| {
            let xray = xray_for_flush.borrow();
            lcd.push_region_with_xray(buf, W, area, &xray);
        },
    )
    .build()
    .expect("static framebuffer matches 128x128 RGB565")
}

fn start_preview<L, F, S>(
    surface: FramebufSurface<F, NoInput, S>,
    live: &mut LiveHost<L>,
    #[cfg(feature = "audio")] speaker: audio::Speaker,
) -> impl FnMut(&mut LiveHost<L>, u64) -> LivePollReport + use<L, F, S>
where
    L: mirui_live::wire::LiveLink,
    F: FnMut(&[u8], PhysicalRect),
    S: AsRef<[u8]> + AsMut<[u8]>,
{
    #[cfg(feature = "audio")]
    let output = speaker.clone();
    #[cfg(feature = "audio")]
    let build_preview = move |host: &mut LiveHost<L>, surface| {
        let mut app = build_preview(host, surface);
        app.add_plugin(output.plugin());
        app
    };
    let mut app = build_preview(live, surface);
    let root = app.spawn_root().id();
    app.compose(root, splash_view());
    let _ = app.prepare_text_layout();
    let _ = app.try_step();

    let mut preview = LivePreview::new(app, build_preview);
    move |live, now| {
        let report = preview.tick(live, now);
        #[cfg(feature = "audio")]
        speaker.pump();
        report
    }
}

#[cfg(feature = "ble")]
#[esp_rtos::main]
async fn main(spawner: Spawner) {
    // Module mounting and radio interrupts share the main stack. Leave
    // at least 32 KiB even with the optional MIRX API linked.
    // The 32 KiB framebuffer lives in static BSS rather than the heap.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 152 * 1024);

    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    spawner.spawn(ble::ble_task(peripherals.BT).expect("spawn ble_task"));

    let usb_stream = UsbSerialStream::new(
        peripherals.USB_DEVICE,
        peripherals.GPIO19,
        peripherals.GPIO18,
    );
    let link = dual::DualLink::new(usb_stream, ble::BleNusStream::new());

    let mut live = device_host(link, peripherals.FLASH, 6);

    let lcd = init_display(
        peripherals.SPI2,
        peripherals.DMA_CH1,
        peripherals.GPIO5,
        peripherals.GPIO4,
        peripherals.GPIO6,
        peripherals.GPIO7,
        peripherals.GPIO3,
        peripherals.GPIO2,
    );
    #[cfg(feature = "audio")]
    let speaker = audio::Speaker::new(
        peripherals.I2S0,
        peripherals.DMA_CH0,
        peripherals.GPIO0,
        peripherals.GPIO1,
        peripherals.GPIO10,
    );
    let mut tick = start_preview(
        display_surface(lcd, &live),
        &mut live,
        #[cfg(feature = "audio")]
        speaker,
    );

    let reason = esp_hal::system::reset_reason();
    live.send_log(
        0,
        &alloc::format!(
            "{DEVICE_NAME} ready (USB+BLE) reset={reason:?} free={}",
            esp_alloc::HEAP.free()
        ),
    );

    loop {
        let frame_t0 = esp_clock_ns();
        live.link_mut().set_ble_connection(ble::connection_id());
        let report = tick(&mut live, frame_t0);
        if matches!(report.step, Some(Ok(StepOutcome::Presented))) {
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
    // The 32 KiB framebuffer lives in static BSS rather than the heap.
    esp_alloc::heap_allocator!(size: 208 * 1024);
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));

    let usb_stream = UsbSerialStream::new(
        peripherals.USB_DEVICE,
        peripherals.GPIO19,
        peripherals.GPIO18,
    );
    let link = CobsLink::<_, DEFAULT_MAX_ENCODED_FRAME>::new(usb_stream);

    let mut live = device_host(link, peripherals.FLASH, 4);

    let lcd = init_display(
        peripherals.SPI2,
        peripherals.DMA_CH1,
        peripherals.GPIO5,
        peripherals.GPIO4,
        peripherals.GPIO6,
        peripherals.GPIO7,
        peripherals.GPIO3,
        peripherals.GPIO2,
    );
    #[cfg(feature = "audio")]
    let speaker = audio::Speaker::new(
        peripherals.I2S0,
        peripherals.DMA_CH0,
        peripherals.GPIO0,
        peripherals.GPIO1,
        peripherals.GPIO10,
    );
    let mut tick = start_preview(
        display_surface(lcd, &live),
        &mut live,
        #[cfg(feature = "audio")]
        speaker,
    );

    live.send_log(0, "mirui-live host ready");

    let delay = Delay::new();
    let frame_interval_ns = LiveLimits::mcu_256k().frame_interval_ns;
    let mut last_step_ns = esp_clock_ns();

    loop {
        let frame_t0 = esp_clock_ns();
        let report = tick(&mut live, frame_t0);
        if let Some(step) = report.step {
            last_step_ns = frame_t0;
            if matches!(step, Ok(StepOutcome::Presented)) {
                let elapsed_us = (esp_clock_ns().saturating_sub(frame_t0) / 1000) as u32;
                if elapsed_us > 0 {
                    live.record_frame_us(elapsed_us);
                }
            }
        }
        // Stay responsive to USB RX during active transfers/traffic; otherwise wait in
        // short sub-ms slices bounded by the next frame deadline.
        if !report.transfer_active
            && report.frames_handled == 0
            && report.model_deltas_sent == 0
            && report.step.is_none()
        {
            let next_step_ns = last_step_ns.saturating_add(frame_interval_ns);
            let remaining_us = next_step_ns.saturating_sub(esp_clock_ns()) / 1000;
            let wait_us = remaining_us.min(500) as u32;
            if wait_us > 0 {
                delay.delay_micros(wait_us);
            }
        }
    }
}
