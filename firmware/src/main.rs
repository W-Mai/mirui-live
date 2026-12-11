#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;

use esp_hal::{
    gpio::{Level, Output, OutputConfig},
    spi::{
        Mode as SpiMode,
        master::{Config as SpiConfig, Spi},
    },
    time::{Instant, Rate},
};
use mirui::core::cache::MaxSize;
use mirui::core::i18n::Locale;
use mirui::core::resource::ResourceManager;
use mirui::prelude::*;
use mirui::render::font::{Font, FontManager, FontToken};
use mirui::render::texture::ColorFormat;
use mirui::surface::framebuf::FramebufSurface;
use mirui::surface::{InputEvent, PointerKind};
use mirui::ui::layout::{AlignItems, JustifyContent};
use mirui::ui::widgets::Text;
use mirui_live_protocol::{
    MAX_DECODED_FRAME, MAX_MODULE_BYTES, MSG_ACK, MSG_LOG, MSG_MODULE_BEGIN, MSG_MODULE_CHUNK,
    MSG_MODULE_COMMIT, MSG_MODULE_STATUS, MSG_PING, MSG_POINTER, MSG_PONG, MSG_RESET_COLOR_TOKENS,
    MSG_SELECT_PREVIEW, MSG_SET_COLOR_TOKEN, MSG_SET_MODEL_FIELD, MSG_SET_PLAYBACK, MSG_SET_THEME,
    MSG_SET_XRAY, MSG_TELEMETRY, POINTER_DOWN, POINTER_MOVE, POINTER_UP, XrayState, crc32,
    decode_color_token_payload, decode_xray_payload,
};
use mirvm::format::{ExportKind, INIT_MODEL_SLOT, ModuleView};
use mirvm::{
    MirvmAppExt, ModelSlotId, Module, ModuleId, ModuleResourcesPlugin, Val, VmRuntime, mount,
};

mod board;
mod palette;
mod serial;

use board::{H, St7735, W};
use serial::LiveSerial;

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

fn esp_clock_ms() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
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
                "Waiting Web...",
                font_size: 10,
                text_color: ColorToken::OnSurfaceVariant
            )
        }
    }
}

#[compose]
fn stage_shell(target: String) -> Entity {
    ui! {
        Column (
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 0,
            align: AlignItems::Stretch,
            justify: JustifyContent::Center,
            bg_color: ColorToken::SurfaceVariant
        ) {
            mount (target)
        }
    }
}

struct RxTransfer {
    active: bool,
    expected_len: usize,
    expected_crc32: u32,
    received: usize,
    buf: Vec<u8>,
}

impl RxTransfer {
    fn new() -> Self {
        Self {
            active: false,
            expected_len: 0,
            expected_crc32: 0,
            received: 0,
            buf: Vec::new(),
        }
    }

    fn begin(&mut self, total_len: usize, expected_crc32: u32) -> Result<(), u8> {
        let free = esp_alloc::HEAP.free();
        if total_len == 0 || total_len > 20 * 1024 || total_len + 24 * 1024 > free {
            self.active = false;
            return Err(1);
        }
        self.buf.clear();
        if self.buf.capacity() < total_len {
            let extra = total_len - self.buf.capacity();
            if self.buf.try_reserve(extra).is_err() {
                self.active = false;
                return Err(2);
            }
        }
        self.buf.resize(total_len, 0);
        self.expected_len = total_len;
        self.expected_crc32 = expected_crc32;
        self.received = 0;
        self.active = true;
        Ok(())
    }

    fn write_chunk(&mut self, offset: usize, data: &[u8]) -> Result<usize, u8> {
        if !self.active || offset + data.len() > self.expected_len {
            return Err(3);
        }
        self.buf[offset..offset + data.len()].copy_from_slice(data);
        let end = offset + data.len();
        if end > self.received {
            self.received = end;
        }
        Ok(end)
    }

    fn verify_and_take(&mut self) -> Result<Rc<[u8]>, u8> {
        if !self.active || self.received < self.expected_len {
            return Err(4);
        }
        let actual_crc = crc32(&self.buf[..self.expected_len]);
        if actual_crc != self.expected_crc32 {
            return Err(5);
        }
        self.active = false;
        let rc: Rc<[u8]> = Rc::from(&self.buf[..self.expected_len]);
        self.buf.clear();
        self.buf.shrink_to_fit();
        Ok(rc)
    }
}

fn scheduled_installs(view: ModuleView<'_>) -> Vec<String> {
    let mut installs = Vec::new();
    for index in 0..view.export_count() {
        let Some(export) = view.get_export(index) else {
            continue;
        };
        if export.kind != ExportKind::Install {
            continue;
        }
        let Some(name) = view.get_str(export.name_str_idx) else {
            continue;
        };
        let Some(desc) = view.get_system(export.target_idx) else {
            continue;
        };
        let can_autobind = desc.init_param_types[..usize::from(desc.init_param_count)]
            .iter()
            .all(|&tag| tag == INIT_MODEL_SLOT);
        if can_autobind {
            installs.push(String::from(name));
        }
    }
    installs
}

fn send_ack(serial: &mut LiveSerial<'_>, kind: u8, arg: u32, status: u8) {
    let mut p = [0u8; 6];
    p[0] = kind;
    p[1..5].copy_from_slice(&arg.to_le_bytes());
    p[5] = status;
    serial.send_frame(MSG_ACK, &p);
}

fn send_module_status(
    serial: &mut LiveSerial<'_>,
    ok: bool,
    load_ms: u16,
    preview_count: u8,
    msg: &str,
) {
    let mut p = [0u8; 220];
    p[0] = u8::from(ok);
    p[1..3].copy_from_slice(&load_ms.to_le_bytes());
    let free = esp_alloc::HEAP.free() as u32;
    p[3..7].copy_from_slice(&free.to_le_bytes());
    p[7] = preview_count;
    let bytes = msg.as_bytes();
    let n = bytes.len().min(p.len() - 8);
    p[8..8 + n].copy_from_slice(&bytes[..n]);
    serial.send_frame(MSG_MODULE_STATUS, &p[..8 + n]);
}

fn send_log(serial: &mut LiveSerial<'_>, level: u8, msg: &str) {
    let mut p = [0u8; 160];
    p[0] = level;
    let bytes = msg.as_bytes();
    let n = bytes.len().min(p.len() - 1);
    p[1..1 + n].copy_from_slice(&bytes[..n]);
    serial.send_frame(MSG_LOG, &p[..1 + n]);
}

fn send_telemetry(
    serial: &mut LiveSerial<'_>,
    fps_x10: u16,
    reloads: u16,
    last_frame_us: u32,
    mirx_bytes: u32,
    xray_on: bool,
) {
    let mut p = [0u8; 17];
    let free = esp_alloc::HEAP.free() as u32;
    p[0..4].copy_from_slice(&free.to_le_bytes());
    p[4..6].copy_from_slice(&fps_x10.to_le_bytes());
    p[6..8].copy_from_slice(&reloads.to_le_bytes());
    p[8..12].copy_from_slice(&last_frame_us.to_le_bytes());
    p[12..16].copy_from_slice(&mirx_bytes.to_le_bytes());
    p[16] = u8::from(xray_on);
    serial.send_frame(MSG_TELEMETRY, &p);
}

fn parse_builtin_color_token(name: &str) -> Option<ColorToken> {
    match name {
        "Primary" => Some(ColorToken::Primary),
        "OnPrimary" => Some(ColorToken::OnPrimary),
        "Secondary" => Some(ColorToken::Secondary),
        "OnSecondary" => Some(ColorToken::OnSecondary),
        "Tertiary" => Some(ColorToken::Tertiary),
        "OnTertiary" => Some(ColorToken::OnTertiary),
        "Surface" => Some(ColorToken::Surface),
        "OnSurface" => Some(ColorToken::OnSurface),
        "SurfaceVariant" => Some(ColorToken::SurfaceVariant),
        "OnSurfaceVariant" => Some(ColorToken::OnSurfaceVariant),
        "Outline" => Some(ColorToken::Outline),
        "Error" => Some(ColorToken::Error),
        "Success" => Some(ColorToken::Success),
        _ => None,
    }
}

fn apply_theme_cmd<B: mirui::surface::Surface, F: mirui::app::RendererFactory<B>>(
    app: &mut App<B, F>,
    dark: bool,
    theme_name: &str,
) {
    if theme_name.is_empty() || theme_name == "studio" {
        app.with_theme(palette::studio(dark));
    } else if app.set_theme(theme_name.to_string()).is_err() {
        app.with_theme(palette::studio(dark));
    }
}

fn parse_scalar_val(raw: &str) -> Option<Val> {
    let s = raw.trim();
    if s == "true" {
        return Some(Val::bool(true));
    }
    if s == "false" {
        return Some(Val::bool(false));
    }
    if let Ok(n) = s.parse::<i32>() {
        return Some(Val::i32(n));
    }
    if let Ok(f) = s.parse::<f32>() {
        return Some(Val::fixed(Fixed::from_f32(f)));
    }
    None
}

#[esp_hal::main]
fn main() -> ! {
    esp_alloc::heap_allocator!(size: 252 * 1024);
    let peripherals = esp_hal::init(esp_hal::Config::default());

    let mut serial = LiveSerial::new(
        peripherals.USB_DEVICE,
        peripherals.GPIO19,
        peripherals.GPIO18,
    );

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

    let xray_shared = Rc::new(RefCell::new(XrayState::empty()));
    let xray_for_flush = Rc::clone(&xray_shared);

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

    // Zero-copy static Geist 12px font borrowed straight from Flash!
    let limits = &mirx::reader::PayloadLimits::HOST;
    if let Ok(base_font) = Font::from_mirx("Geist Studio", 12, UI_FONT_MIRX, limits) {
        let fonts = FontManager::new(MaxSize::Bytes(24 * 1024), base_font.clone());
        fonts.add_static(FontToken::Heading, base_font.clone());
        fonts.add_static(FontToken::Mono, base_font);
        app.with_fonts(fonts);
    }

    mirui::core::time::set_clock(esp_clock_ns);
    app.add_resource(MonoClock::manual(0));

    let pending_mirx: Rc<RefCell<Option<Rc<[u8]>>>> = Rc::new(RefCell::new(None));
    let sync_outcome: Rc<RefCell<Option<Result<ModuleId, String>>>> = Rc::new(RefCell::new(None));
    let loader_buf = Rc::clone(&pending_mirx);
    let observed_sync = Rc::clone(&sync_outcome);

    app.add_plugin(
        ModuleResourcesPlugin::new()
            .with_values_budget(MaxSize::Bytes(16 * 1024))
            .with_probes_budget(MaxSize::Count(4))
            .with_max_source_bytes(MAX_MODULE_BYTES)
            .with_byte_loader(move |token| {
                if token != "playground" {
                    return None;
                }
                let bytes = Rc::clone(loader_buf.borrow().as_ref()?);
                Some(Ok::<Rc<[u8]>, String>(bytes))
            })
            .on_sync(move |event| {
                if event.token == "playground" {
                    let outcome = match &event.error {
                        Some(error) => Err(error.clone()),
                        None => event
                            .module_id
                            .ok_or_else(|| String::from("Missing module_id")),
                    };
                    *observed_sync.borrow_mut() = Some(outcome);
                }
            }),
    );

    if let Some(rt) = app.world.resource_mut::<VmRuntime>() {
        let mut lim = rt.vm_limits();
        lim.max_call_depth = 12;
        lim.value_stack_slots = 8 * 64;
        lim.string_bytes = 8 * 1024;
        lim.heap_bytes = 8 * 1024;
        rt.set_vm_limits(lim);
    }

    let mut root = app.spawn_root().id();
    app.compose(root, splash_view());
    let _ = app.prepare_text_layout();
    app.step();
    let _ = app.render();

    send_log(&mut serial, 0, "ESP32-C3 mirvm live host ready");

    let mut transfer = RxTransfer::new();
    let mut active_module_id: Option<ModuleId> = None;
    let mut active_target: Option<String> = None;
    let mut base_theme: Option<Theme> = None;
    let mut current_mirx_bytes: u32 = 0;
    let mut reloads: u16 = 0;
    let mut paused = false;
    let mut time_scale_x100: u16 = 100;
    let mut sim_clock_ns: u64 = 0;

    let mut last_tick_ns = esp_clock_ns();
    let mut last_frame_us: u32 = 0;
    let mut fps_frames: u32 = 0;
    let mut fps_window_ms = esp_clock_ms();
    let mut fps_x10: u16 = 0;
    let mut last_telemetry_ms = esp_clock_ms();

    let mut decoded_buf = [0u8; MAX_DECODED_FRAME];

    loop {
        // 1. Drain all pending serial frames so chunk uploads & X-Ray updates stay instant
        let mut force_full_render = false;
        let mut handled_any = 0u32;
        while handled_any < 32 {
            let Some((msg_type, payload)) = serial.poll_frame(&mut decoded_buf) else {
                break;
            };
            handled_any += 1;

            match msg_type {
                MSG_PING => {
                    let seq = if payload.len() >= 2 {
                        u16::from_le_bytes([payload[0], payload[1]])
                    } else {
                        0
                    };
                    let mut p = [0u8; 15];
                    p[0..2].copy_from_slice(&seq.to_le_bytes());
                    p[2..4].copy_from_slice(&W.to_le_bytes());
                    p[4..6].copy_from_slice(&H.to_le_bytes());
                    let free = esp_alloc::HEAP.free() as u32;
                    p[6..10].copy_from_slice(&free.to_le_bytes());
                    p[10..12].copy_from_slice(&fps_x10.to_le_bytes());
                    p[12..14].copy_from_slice(&reloads.to_le_bytes());
                    p[14] = u8::from(xray_shared.borrow().enabled());
                    serial.send_frame(MSG_PONG, &p);
                }

                MSG_MODULE_BEGIN => {
                    if payload.len() >= 8 {
                        let total_len =
                            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                                as usize;
                        let crc =
                            u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                        match transfer.begin(total_len, crc) {
                            Ok(()) => send_ack(&mut serial, MSG_MODULE_BEGIN, 0, 0),
                            Err(code) => send_ack(&mut serial, MSG_MODULE_BEGIN, 0, code),
                        }
                    } else {
                        send_ack(&mut serial, MSG_MODULE_BEGIN, 0, 9);
                    }
                }

                MSG_MODULE_CHUNK => {
                    if payload.len() >= 4 {
                        let offset =
                            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                                as usize;
                        match transfer.write_chunk(offset, &payload[4..]) {
                            Ok(end) => send_ack(&mut serial, MSG_MODULE_CHUNK, end as u32, 0),
                            Err(code) => {
                                send_ack(&mut serial, MSG_MODULE_CHUNK, offset as u32, code)
                            }
                        }
                    }
                }

                MSG_MODULE_COMMIT => {
                    let t0 = esp_clock_ms();
                    let preview_idx = payload.first().copied().unwrap_or(0) as usize;
                    let dark = payload.get(1).copied().unwrap_or(1) != 0;
                    let theme_len = payload.get(2).copied().unwrap_or(0) as usize;
                    let theme_name = if payload.len() >= 3 + theme_len {
                        core::str::from_utf8(&payload[3..3 + theme_len]).unwrap_or("")
                    } else {
                        ""
                    };

                    match transfer.verify_and_take() {
                        Err(code) => {
                            let elapsed = (esp_clock_ms() - t0) as u16;
                            send_module_status(
                                &mut serial,
                                false,
                                elapsed,
                                0,
                                &format!("transfer verify failed (code {code})"),
                            );
                        }
                        Ok(mirx_rc) => {
                            let mirx_len = mirx_rc.len() as u32;
                            apply_theme_cmd(&mut app, dark, theme_name);

                            // Inspect previews directly from the .mirx and drop `Module` before reloading
                            let probe_res = {
                                match Module::from_mirx(mirx_rc.clone()) {
                                    Ok(m) => {
                                        let meta = m.meta();
                                        let pcount = meta.previews.len() as u8;
                                        if let Some(pv) = meta
                                            .previews
                                            .get(preview_idx)
                                            .or_else(|| meta.previews.first())
                                        {
                                            Ok((
                                                pcount,
                                                Some(format!("playground::{}", pv.fn_name)),
                                                pv.theme.clone(),
                                                pv.locale.clone(),
                                            ))
                                        } else if let Some(c) = meta.composes.first() {
                                            Ok((0, Some(format!("playground::{c}")), None, None))
                                        } else {
                                            Ok((0, None, None, None))
                                        }
                                    }
                                    Err(err) => Err(format!("invalid mirx: {err}")),
                                }
                            };
                            let (previews_count, next_target, preview_theme, preview_locale) =
                                match probe_res {
                                    Ok(v) => v,
                                    Err(msg) => {
                                        let elapsed = (esp_clock_ms() - t0) as u16;
                                        send_module_status(&mut serial, false, elapsed, 0, &msg);
                                        continue;
                                    }
                                };

                            let Some(next_target) = next_target else {
                                let elapsed = (esp_clock_ms() - t0) as u16;
                                send_module_status(
                                    &mut serial,
                                    false,
                                    elapsed,
                                    0,
                                    "module has no #[preview] or #[compose]",
                                );
                                continue;
                            };

                            if let Some(pt) = preview_theme.as_deref() {
                                if pt == "dark" {
                                    app.with_theme(palette::studio(true));
                                } else if pt == "light" {
                                    app.with_theme(palette::studio(false));
                                } else {
                                    let _ = app.set_theme(pt.to_string());
                                }
                            }
                            if let Some(tag) = preview_locale.as_deref() {
                                app.set_locale(Locale::from_tag(tag).unwrap_or(Locale::EnUs));
                            }

                            let target_changed =
                                active_target.as_deref() != Some(next_target.as_str());
                            let first_mount = active_module_id.is_none();

                            sync_outcome.borrow_mut().take();
                            *pending_mirx.borrow_mut() = Some(mirx_rc);

                            let load_result: Result<ModuleId, String> = if first_mount {
                                let new_root = app.spawn_root().id();
                                mirui::ui::despawn_subtree(&mut app.world, root);
                                root = new_root;
                                app.compose(root, stage_shell(next_target.clone()));
                                app.step();
                                pending_mirx.borrow_mut().take();
                                sync_outcome.borrow_mut().take().unwrap_or_else(|| {
                                    Err(String::from("initial mount did not sync"))
                                })
                            } else {
                                if target_changed {
                                    let placeholder = app.spawn_root().id();
                                    mirui::ui::despawn_subtree(&mut app.world, root);
                                    root = placeholder;
                                }
                                let res = match app.reload_module_token("playground") {
                                    Ok(()) => {
                                        app.step();
                                        pending_mirx.borrow_mut().take();
                                        sync_outcome.borrow_mut().take().unwrap_or_else(|| {
                                            Err(String::from("reload did not sync"))
                                        })
                                    }
                                    Err(err) => {
                                        pending_mirx.borrow_mut().take();
                                        Err(format!("reload token: {err:?}"))
                                    }
                                };
                                if res.is_ok() {
                                    // Always rebuild the mounted preview subtree after reload so
                                    // static literal edits (e.g. Text("RPM") -> Text("RPM2")) take
                                    // effect immediately while VmRuntime preserves Model slots.
                                    let new_root = app.spawn_root().id();
                                    mirui::ui::despawn_subtree(&mut app.world, root);
                                    root = new_root;
                                    app.compose(root, stage_shell(next_target.clone()));
                                    app.step();
                                }
                                res
                            };

                            match load_result {
                                Ok(mid) => {
                                    active_module_id = Some(mid);
                                    active_target = Some(next_target.clone());
                                    current_mirx_bytes = mirx_len;
                                    reloads = reloads.saturating_add(1);

                                    // Register any module timers/systems/installs
                                    let installs: Vec<String> = app
                                        .world
                                        .resource::<ResourceManager<Module>>()
                                        .and_then(|rm| {
                                            let m = rm.resolve("playground");
                                            m.view().map(scheduled_installs)
                                        })
                                        .unwrap_or_default();
                                    for name in installs {
                                        let _ = app.install_module((mid, name));
                                    }
                                    let _ = VmRuntime::install_scheduler_exports(&mut app, mid);
                                    let _ = app.prepare_text_layout();
                                    app.step();
                                    force_full_render = true;

                                    let elapsed = (esp_clock_ms() - t0) as u16;
                                    send_module_status(
                                        &mut serial,
                                        true,
                                        elapsed,
                                        previews_count,
                                        &next_target,
                                    );
                                }
                                Err(err) => {
                                    let elapsed = (esp_clock_ms() - t0) as u16;
                                    send_module_status(&mut serial, false, elapsed, 0, &err);
                                }
                            }
                        }
                    }
                }

                MSG_SELECT_PREVIEW => {
                    if let (Some(&idx), Some(mid)) = (payload.first(), active_module_id) {
                        let preview = app.world.resource::<VmRuntime>().and_then(|rt| {
                            rt.module_previews(mid).into_iter().nth(usize::from(idx))
                        });
                        if let Some(pv) = preview {
                            if let Some(pt) = pv.theme.as_deref() {
                                if pt == "dark" {
                                    app.with_theme(palette::studio(true));
                                } else if pt == "light" {
                                    app.with_theme(palette::studio(false));
                                } else {
                                    let _ = app.set_theme(pt.to_string());
                                }
                            }
                            if let Some(tag) = pv.locale.as_deref() {
                                app.set_locale(Locale::from_tag(tag).unwrap_or(Locale::EnUs));
                            }
                            let target = format!("playground::{}", pv.fn_name);
                            if active_target.as_deref() != Some(target.as_str()) {
                                let new_root = app.spawn_root().id();
                                mirui::ui::despawn_subtree(&mut app.world, root);
                                root = new_root;
                                app.compose(root, stage_shell(target.clone()));
                                active_target = Some(target);
                            }
                            let _ = app.prepare_text_layout();
                            app.step();
                            force_full_render = true;
                            send_ack(&mut serial, MSG_SELECT_PREVIEW, u32::from(idx), 0);
                        } else {
                            send_ack(&mut serial, MSG_SELECT_PREVIEW, u32::from(idx), 1);
                        }
                    }
                }

                MSG_SET_THEME => {
                    if payload.len() >= 2 {
                        let dark = payload[0] != 0;
                        let len = usize::from(payload[1]);
                        let name = if payload.len() >= 2 + len {
                            core::str::from_utf8(&payload[2..2 + len]).unwrap_or("")
                        } else {
                            ""
                        };
                        base_theme = None;
                        apply_theme_cmd(&mut app, dark, name);
                        app.step();
                        force_full_render = true;
                        send_ack(&mut serial, MSG_SET_THEME, u32::from(dark), 0);
                    }
                }

                MSG_SET_COLOR_TOKEN => {
                    if let Some((name, rgba)) = decode_color_token_payload(payload) {
                        let current = app.theme().clone();
                        if base_theme
                            .as_ref()
                            .is_none_or(|b| b.id().as_str() != current.id().as_str())
                        {
                            base_theme = Some(current.clone());
                        }
                        let mut next = current;
                        let color = Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
                        match parse_builtin_color_token(name) {
                            Some(tok) => {
                                next.set(tok, color);
                            }
                            None => {
                                next.set_custom(name, color);
                            }
                        }
                        app.with_theme(next);
                        app.step();
                        force_full_render = true;
                        send_ack(&mut serial, MSG_SET_COLOR_TOKEN, 0, 0);
                    }
                }

                MSG_RESET_COLOR_TOKENS => {
                    if let Some(base) = base_theme.take() {
                        app.with_theme(base);
                        app.step();
                        force_full_render = true;
                    }
                    send_ack(&mut serial, MSG_RESET_COLOR_TOKENS, 0, 0);
                }

                MSG_SET_XRAY => {
                    if let Some(next_xray) = decode_xray_payload(payload) {
                        let changed = *xray_shared.borrow() != next_xray;
                        if changed {
                            *xray_shared.borrow_mut() = next_xray;
                            force_full_render = true;
                        }
                    }
                }

                MSG_POINTER => {
                    if payload.len() >= 5 {
                        let kind = payload[0];
                        let x = i16::from_le_bytes([payload[1], payload[2]]) as i32;
                        let y = i16::from_le_bytes([payload[3], payload[4]]) as i32;
                        let fx = Fixed::from_int(x);
                        let fy = Fixed::from_int(y);
                        let ev = match kind {
                            POINTER_DOWN => Some(InputEvent::PointerDown {
                                kind: PointerKind::Touch,
                                id: 0,
                                x: fx,
                                y: fy,
                            }),
                            POINTER_MOVE => Some(InputEvent::PointerMove {
                                kind: PointerKind::Touch,
                                id: 0,
                                x: fx,
                                y: fy,
                            }),
                            POINTER_UP => Some(InputEvent::PointerUp {
                                kind: PointerKind::Touch,
                                id: 0,
                                x: fx,
                                y: fy,
                            }),
                            _ => None,
                        };
                        if let Some(ev) = ev {
                            app.send_input(ev);
                            app.step();
                            force_full_render = true;
                        }
                    }
                }

                MSG_SET_MODEL_FIELD => {
                    if payload.len() >= 7 {
                        let slot =
                            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                        let field_idx = u16::from_le_bytes([payload[4], payload[5]]);
                        let val_len = usize::from(payload[6]);
                        if payload.len() >= 7 + val_len {
                            if let Ok(raw) = core::str::from_utf8(&payload[7..7 + val_len]) {
                                if let Some(val) = parse_scalar_val(raw) {
                                    let _ = VmRuntime::set_model_field(
                                        &mut app.world,
                                        ModelSlotId(slot),
                                        field_idx,
                                        val,
                                    );
                                    let _ = app.prepare_text_layout();
                                    app.step();
                                    force_full_render = true;
                                }
                            }
                        }
                    }
                }

                MSG_SET_PLAYBACK => {
                    if payload.len() >= 3 {
                        paused = payload[0] != 0;
                        time_scale_x100 = u16::from_le_bytes([payload[1], payload[2]]).min(400);
                    }
                }

                _ => {}
            }
        }

        // 2. Step simulation & render (pause rendering while receiving a .mirx transfer so
        //    chunk ACKs run at full USB speed in ~50ms even during heavy Canvas animations)
        let now_ns = esp_clock_ns();
        let dt_ns = now_ns.saturating_sub(last_tick_ns);
        if !transfer.active && (force_full_render || dt_ns >= 16_000_000) {
            last_tick_ns = now_ns;
            if !paused {
                let capped_ns = dt_ns.min(100_000_000);
                let scaled = (capped_ns / 100).saturating_mul(u64::from(time_scale_x100));
                sim_clock_ns = sim_clock_ns.saturating_add(scaled);
                if let Some(clock) = app.world.resource_mut::<MonoClock>() {
                    clock.set_ns(sim_clock_ns);
                }
            }

            let frame_t0 = esp_clock_ns();
            let dirty = app.step();
            if force_full_render {
                let _ = app.render();
                last_frame_us = (esp_clock_ns().saturating_sub(frame_t0) / 1000) as u32;
                fps_frames = fps_frames.saturating_add(1);
            } else if dirty {
                let _ = app.render_dirty();
                last_frame_us = (esp_clock_ns().saturating_sub(frame_t0) / 1000) as u32;
                fps_frames = fps_frames.saturating_add(1);
            }
        }

        // 3. Telemetry heartbeat every 500ms
        let now_ms = esp_clock_ms();
        let fps_elapsed = now_ms.saturating_sub(fps_window_ms);
        if fps_elapsed >= 1000 {
            fps_x10 = ((fps_frames.saturating_mul(10_000)) / (fps_elapsed as u32).max(1)) as u16;
            fps_frames = 0;
            fps_window_ms = now_ms;
        }
        if now_ms.saturating_sub(last_telemetry_ms) >= 500 {
            last_telemetry_ms = now_ms;
            let xray_on = xray_shared.borrow().enabled();
            send_telemetry(
                &mut serial,
                fps_x10,
                reloads,
                last_frame_us,
                current_mirx_bytes,
                xray_on,
            );
        }
    }
}
