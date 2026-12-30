//! Minimalist 60 FPS `mirui` OLED boot splash & standby canvas for ESP-Mosaico.
//!
//! Industrial-design craft principles:
//! - Pure `#000000` AMOLED true black so the active panel disappears invisibly into
//!   the glossy black glass bezel (no boxed cards, no blue-tinted panels, no divider bars).
//! - Explicitly honors `FramebufSurface`'s auto-derived [`SafeAreaInsets`] (`~11px`
//!   clearance from `1px` straight-edge bezel overhang plus `DisplayContour` for
//!   ESP-Mosaico's `34px` rounded AMOLED corners) via `[SafeAreaPadding::all()]`.
//! - Renders the exact official `mirui` optical-aperture emblem (`Path::from_static`
//!   vector geometry from `docs/assets/logo-dark.svg`) and the exact official `"mirui"`
//!   product wordmark (`assets/mirui_wordmark.mirx`, with `#e5533b` vermilion dot above
//!   the first `i` and `#6f82ff` cobalt dot above the second `i`, zero-copy borrowed).
//!
//! Embedded discipline:
//! - Zero per-frame heap allocations (`Path::from_static` + static borrowed MIRX `RGB565`).
//! - `invalidation = Visual` on `MiruiBootStage` so animation triggers zero layout
//!   recalculation (`lay = 0 us`) and repaints only the centered hero lockup.
//! - Once the 1.15 s intro completes, the stage stops requesting frames and only the
//!   whisper-quiet `4x4` standby jewel breathes (~12 Hz, <1 ms dirty rect).

use mirui::app::App;
use mirui::core::cache::Handle;
use mirui::ecs::DeltaTimeMs;
use mirui::prelude::*;
use mirui::render::command::DrawCommand;
use mirui::render::path::{Path, PathCmd};
use mirui::render::texture::Texture;
use mirui::render::{FillRule, Paint, RendererFactory};
use mirui::surface::Surface;
use mirui::types::Transform;
use mirui::ui::{IgnoreSafeArea, SafeAreaPadding};
use mirui_live_esp32s31_mosaico::pure::{
    splash_breathe_alpha, splash_ease_out_back_q12, splash_ease_out_cubic_q12, splash_ramp_u8,
};

use crate::usb_stream::is_usb_online;

const SPLASH_INTRO_MS: u32 = 1160;
const EMBLEM_VIEWBOX: i32 = 124;

/// Official `"mirui"` product wordmark (`208x80` physical = `104x40` logical `@2x` Retina
/// opaque `RGB565` on `#000000`, extracted directly from `docs/assets/logo-dark.svg`).
const MIRUI_WORDMARK_MIRX: &[u8] = include_bytes!("../assets/mirui_wordmark.mirx");
const WORDMARK_LOGICAL_W: i32 = 104;
const WORDMARK_LOGICAL_H: i32 = 40;

const BG_OLED_BLACK: Color = Color::rgb(0, 0, 0);
const MIRUI_INK: Color = Color::rgb(238, 240, 244); // #eef0f4
const MIRUI_VERMILION: Color = Color::rgb(229, 83, 59); // #e5533b
const INK_TITANIUM: Color = Color::rgb(108, 112, 120);
const ACCENT_EMERALD: Color = Color::rgb(42, 208, 108);

#[inline]
const fn pt10(x10: i32, y10: i32) -> Point {
    Point {
        x: Fixed::from_ratio(x10, 10),
        y: Fixed::from_ratio(y10, 10),
    }
}

// Official `mirui` upper-left mitered optical wing (from `docs/assets/logo-dark.svg`,
// centered inside a 124.0 x 124.0 viewbox).
const MIRUI_WING_TL_CMDS: &[PathCmd] = &[
    PathCmd::MoveTo(pt10(416, 5)),
    PathCmd::LineTo(pt10(987, 495)),
    PathCmd::LineTo(pt10(499, 252)),
    PathCmd::LineTo(pt10(319, 609)),
    PathCmd::LineTo(pt10(114, 609)),
    PathCmd::Close,
];

// Official `mirui` lower-right mirrored optical wing (180° point-symmetric twin).
const MIRUI_WING_BR_CMDS: &[PathCmd] = &[
    PathCmd::MoveTo(pt10(924, 631)),
    PathCmd::LineTo(pt10(1127, 631)),
    PathCmd::LineTo(pt10(827, 1234)),
    PathCmd::LineTo(pt10(255, 745)),
    PathCmd::LineTo(pt10(743, 988)),
    PathCmd::Close,
];

const MIRUI_WING_TL: Path = Path::from_static(MIRUI_WING_TL_CMDS);
const MIRUI_WING_BR: Path = Path::from_static(MIRUI_WING_BR_CMDS);

#[mirui::component]
#[derive(Clone)]
pub struct MiruiBootStage {
    pub elapsed_ms: u32,
    pub wordmark: Option<Handle<Texture<'static>>>,
}

#[mirui::model]
pub struct SplashState {
    #[observe]
    pub caption_alpha: u8,
    #[observe]
    pub pulse_alpha: u8,
    #[observe]
    pub usb_online: bool,
    pub elapsed_ms: u32,
    pub pulse_phase_ms: u32,
    pub replay_gen: u32,
}

#[mirui::model]
impl SplashState {
    pub fn new(usb_online: bool) -> Self {
        Self {
            caption_alpha: 0,
            pulse_alpha: 255,
            usb_online,
            elapsed_ms: 0,
            pulse_phase_ms: 0,
            replay_gen: 0,
        }
    }

    pub fn replay(&mut self) {
        self.elapsed_ms = 0;
        self.caption_alpha = 0;
        self.replay_gen = self.replay_gen.wrapping_add(1);
    }

    pub fn current_elapsed_ms(&self) -> u32 {
        self.elapsed_ms
    }

    pub fn advance(&mut self, dt_ms: u32, usb_now: bool) {
        if self.usb_online != usb_now {
            self.usb_online = usb_now;
        }
        if self.elapsed_ms < SPLASH_INTRO_MS {
            let step = dt_ms.clamp(1, 34);
            let next = self.elapsed_ms.saturating_add(step).min(SPLASH_INTRO_MS);
            self.elapsed_ms = next;
            let ca = splash_ramp_u8(next, 660, 440);
            if self.caption_alpha != ca {
                self.caption_alpha = ca;
            }
        } else {
            self.pulse_phase_ms = self.pulse_phase_ms.wrapping_add(dt_ms.min(100));
            let target = splash_breathe_alpha(self.pulse_phase_ms);
            if self.pulse_alpha.abs_diff(target) >= 4 {
                self.pulse_alpha = target;
            }
        }
    }
}

#[mirui::system(order = Animation)]
fn tick_splash(
    dt: res!(DeltaTimeMs),
    state: model!(SplashState),
    stages: query!(mut MiruiBootStage),
) {
    state.advance(u32::from(dt.0), is_usb_online());
    let next_ms = state.current_elapsed_ms();
    for mut stage in stages {
        if stage.elapsed_ms != next_ms {
            stage.elapsed_ms = next_ms;
        }
    }
}

#[mirui::view(component = MiruiBootStage, invalidation = Visual)]
fn paint_boot_stage(stage: component!(), paint: paint!()) {
    let rect = paint.rect();
    if rect.w <= Fixed::ZERO || rect.h <= Fixed::ZERO {
        return;
    }

    let t = stage.elapsed_ms;
    if t < SPLASH_INTRO_MS {
        paint.request_frame();
    }

    // Upper region: centered 74x74 logical optical aperture emblem.
    let emblem_side = Fixed::from_int(74);
    let scale = emblem_side / Fixed::from_int(EMBLEM_VIEWBOX);
    let ox = rect.x + (rect.w - emblem_side) / Fixed::from_int(2);
    let oy = rect.y + Fixed::from_int(7);
    let base_xform = paint
        .transform()
        .compose(&Transform::translate(ox, oy))
        .compose(&Transform::scale(scale, scale));

    // 1. Delicate vermilion focus ring pulse (220..820 ms, expands & fades cleanly).
    if (220..820).contains(&t) {
        let ring_p = i32::from(splash_ease_out_cubic_q12(t, 220, 600));
        let ring_opa = (((4096 - ring_p) * 115) / 4096).clamp(0, 255) as u8;
        if ring_opa > 2 {
            let r_vb = Fixed::from_ratio(160 + (ring_p * 340) / 4096, 10);
            let r_px = r_vb * scale;
            let cx = ox + Fixed::from_int(62) * scale;
            let cy = oy + Fixed::from_int(62) * scale;
            paint.draw(&DrawCommand::Border {
                area: Rect::new(
                    cx - r_px,
                    cy - r_px,
                    r_px * Fixed::from_int(2),
                    r_px * Fixed::from_int(2),
                ),
                transform: paint.transform(),
                quad: None,
                color: MIRUI_VERMILION,
                width: Fixed::ONE,
                radius: r_px,
                opa: ring_opa,
            });
        }
    }

    // 2. Official `mirui` opposing diamond chevron wings sliding into optical lock-in (0..520 ms).
    let wing_p = i32::from(splash_ease_out_cubic_q12(t, 0, 520));
    let wing_opa = splash_ramp_u8(t, 0, 320);
    if wing_opa > 0 {
        let off10 = ((4096 - wing_p) * 115) / 4096; // 11.5 -> 0.0 viewbox units (unclipped)
        let dx = Fixed::from_ratio(off10, 10);
        let wing_paint = Paint::Color(MIRUI_INK);

        let tl_xform = base_xform.compose(&Transform::translate(-dx, -dx));
        paint.draw(&DrawCommand::FillPath {
            path: &MIRUI_WING_TL,
            transform: tl_xform,
            paint: &wing_paint,
            opa: wing_opa,
            fill_rule: FillRule::NonZero,
        });

        let br_xform = base_xform.compose(&Transform::translate(dx, dx));
        paint.draw(&DrawCommand::FillPath {
            path: &MIRUI_WING_BR,
            transform: br_xform,
            paint: &wing_paint,
            opa: wing_opa,
            fill_rule: FillRule::NonZero,
        });
    }

    // 3. Vermilion optical iris blooming with gentle spring settle (240..680 ms).
    let iris_q = splash_ease_out_back_q12(t, 240, 440);
    let iris_opa = splash_ramp_u8(t, 240, 170);
    if iris_q > 32 && iris_opa > 0 {
        let r_vb = Fixed::from_ratio((98 * iris_q) / 4096, 10);
        let r_px = r_vb * scale;
        let cx = ox + Fixed::from_ratio(704, 10) * scale;
        let cy = oy + Fixed::from_ratio(571, 10) * scale;
        paint.draw(&DrawCommand::Fill {
            area: Rect::new(
                cx - r_px,
                cy - r_px,
                r_px * Fixed::from_int(2),
                r_px * Fixed::from_int(2),
            ),
            transform: paint.transform(),
            quad: None,
            color: MIRUI_VERMILION,
            radius: r_px,
            opa: iris_opa,
        });
    }

    // 4. Crisp white specular catch-light glint inside upper-right iris (420..660 ms).
    let glint_q = i32::from(splash_ease_out_cubic_q12(t, 420, 240));
    let glint_opa = splash_ramp_u8(t, 420, 170);
    if glint_q > 64 && glint_opa > 0 {
        let r_vb = Fixed::from_ratio((33 * glint_q) / 4096, 10);
        let r_px = r_vb * scale;
        let cx = ox + Fixed::from_ratio(737, 10) * scale;
        let cy = oy + Fixed::from_ratio(533, 10) * scale;
        paint.draw(&DrawCommand::Fill {
            area: Rect::new(
                cx - r_px,
                cy - r_px,
                r_px * Fixed::from_int(2),
                r_px * Fixed::from_int(2),
            ),
            transform: paint.transform(),
            quad: None,
            color: Color::rgb(255, 255, 255),
            radius: r_px,
            opa: glint_opa,
        });
    }

    // 5. Official `"mirui"` product wordmark (vermilion dot over 1st `i`, cobalt dot over 2nd `i`)
    //    rising gently 5 -> 0 px and fading cleanly from true `#000000` (420..920 ms).
    let word_opa = splash_ramp_u8(t, 420, 500);
    if word_opa > 0
        && let Some(tex) = stage.wordmark.as_ref()
    {
        let word_p = i32::from(splash_ease_out_cubic_q12(t, 420, 500));
        let slide_y = Fixed::from_ratio(((4096 - word_p) * 50) / 4096, 10);
        let ww = Fixed::from_int(WORDMARK_LOGICAL_W);
        let wh = Fixed::from_int(WORDMARK_LOGICAL_H);
        let wx = rect.x + (rect.w - ww) / Fixed::from_int(2);
        let wy = oy + emblem_side + Fixed::from_int(14) + slide_y;
        paint.blit(tex, Rect::new(wx, wy, ww, wh), word_opa);
    }
}

#[mirui::compose]
fn boot_splash_view(
    state: model!(SplashState),
    wordmark: Option<Handle<Texture<'static>>>,
) -> Entity {
    let stage = MiruiBootStage {
        elapsed_ms: 0,
        wordmark,
    };
    ui! {
        // Full-bleed `#000000` AMOLED canvas (zero outer gray frame) combining
        // `[IgnoreSafeArea::all(), SafeAreaPadding::all()]` so the true-black
        // backdrop reaches every physical corner while content honors auto-derived safe insets.
        Column (
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: Padding::hv(12, 14),
            bg_color: BG_OLED_BLACK,
            align: AlignItems::Center,
            justify: JustifyContent::SpaceBetween
        ) [IgnoreSafeArea::all(), SafeAreaPadding::all()] {
            // Optical top counter-balance inside safe area
            View (width: 1, height: 14)

            // Centerpiece: 60 FPS animated `mirui` diamond aperture + exact product wordmark
            View (
                width: 132,
                height: 140
            ) [stage] on Tap {
                state.replay();
            }

            // Whisper-quiet bottom-center signature (strictly clear of 28px rounded corners;
            // zero cards, zero borders, zero divider lines).
            Row (
                height: 14,
                gap: 6,
                align: AlignItems::Center,
                justify: JustifyContent::Center
            ) {
                View (
                    width: 4,
                    height: 4,
                    border_radius: 2,
                    bg_color: ${
                        let a = ((u16::from(state.caption_alpha()) * u16::from(state.pulse_alpha())) / 255) as u8;
                        let c = if state.usb_online() { ACCENT_EMERALD } else { INK_TITANIUM };
                        Color::rgba(c.r, c.g, c.b, a)
                    }
                )
                Text (
                    font_size: 8,
                    text_color: ${ Color::rgba(INK_TITANIUM.r, INK_TITANIUM.g, INK_TITANIUM.b, state.caption_alpha()) },
                    "ESP-MOSAICO"
                )
            }
        }
    }
}

/// Mount the minimalist 60 FPS `mirui` OLED boot splash onto `app`.
pub fn mount<B: Surface, F: RendererFactory<B>>(app: &mut App<B, F>, _board_rev: &'static str) {
    let state = app.add_model(SplashState::new(is_usb_online())).finish();
    let wordmark = Texture::from_mirx(MIRUI_WORDMARK_MIRX)
        .ok()
        .map(Handle::new);
    app.with_widget(paint_boot_stage::view().with_systems([tick_splash::system(state.clone())]));
    let root = app.spawn_root().id();
    app.compose(root, boot_splash_view(state, wordmark));
}
