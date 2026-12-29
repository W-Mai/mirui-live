//! Professional ESP-Mosaico boot splash & 60 FPS `mirui` startup animation.
//!
//! Renders the official `mirui` diamond optical-aperture emblem (`Path::from_static`
//! zero-heap vector geometry extracted directly from `docs/assets/logo-dark.svg`),
//! vermilion optical iris (`#e5533b`), specular catch-light (`#ffffff`), and twin
//! signature brand dots (`#e5533b` + `#6f82ff`) over an anodized obsidian standby
//! launchpad showing live 2x10P expansion slot detection and USB-HS link status.
//!
//! Embedded discipline:
//! - Zero heap allocations per frame (`Path::from_static` + stack `DrawCommand`s).
//! - `invalidation = Visual` on `MiruiBootEmblem` so animation triggers zero layout
//!   recalculation (`lay = 0 us`) and repaints only the centered `108x108` emblem well.
//! - Once the 1.25 s intro completes, the emblem stops requesting frames and only the
//!   tiny `6x6` standby status jewel gently breathes (~12 Hz, <1 ms dirty rect).

use core::fmt;

use mirui::app::App;
use mirui::ecs::DeltaTimeMs;
use mirui::prelude::*;
use mirui::render::command::DrawCommand;
use mirui::render::path::{Path, PathCmd};
use mirui::render::{FillRule, Paint, RendererFactory};
use mirui::surface::Surface;
use mirui::types::Transform;
use mirui_live_esp32s31_mosaico::pure::{
    splash_breathe_alpha, splash_ease_out_back_q12, splash_ease_out_cubic_q12, splash_ramp_u8,
};
use mirui_mosaico::{Mosaico, SlotModuleKind};

use crate::usb_stream::is_usb_online;

const SPLASH_INTRO_MS: u32 = 1260;
const EMBLEM_VIEWBOX: i32 = 124;

// Official `mirui` dark-mode brand palette + obsidian studio hardware tones.
const BG_OBSIDIAN: Color = Color::rgb(8, 12, 16);
const BG_CARD: Color = Color::rgb(17, 21, 29);
const BORDER_CARD: Color = Color::rgb(38, 46, 62);
const HAIRLINE_MUTED: Color = Color::rgb(32, 39, 52);
const BRASS_ACCENT: Color = Color::rgb(214, 156, 46);

const MIRUI_INK: Color = Color::rgb(238, 240, 244); // #eef0f4
const MIRUI_VERMILION: Color = Color::rgb(229, 83, 59); // #e5533b
const MIRUI_COBALT: Color = Color::rgb(111, 130, 255); // #6f82ff
const INK_CHAMPAGNE: Color = Color::rgb(244, 198, 118);
const INK_MUTED: Color = Color::rgb(138, 150, 170);
const INK_DIM: Color = Color::rgb(86, 96, 116);
const ACCENT_EMERALD: Color = Color::rgb(42, 208, 108);
const ACCENT_CYAN: Color = Color::rgb(64, 196, 252);
const ACCENT_AMBER: Color = Color::rgb(245, 168, 42);

#[inline]
const fn pt10(x10: i32, y10: i32) -> Point {
    Point {
        x: Fixed::from_ratio(x10, 10),
        y: Fixed::from_ratio(y10, 10),
    }
}

struct BatFmt {
    ready: bool,
    charging: bool,
    percent: u8,
}

impl fmt::Display for BatFmt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.ready {
            f.write_str("--")
        } else if self.charging {
            write!(f, "{}%+", self.percent)
        } else {
            write!(f, "{}%", self.percent)
        }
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
#[derive(Clone, Copy, Default)]
pub struct MiruiBootEmblem {
    pub elapsed_ms: u32,
}

#[mirui::model]
pub struct SplashState {
    #[observe]
    pub word_alpha: u8,
    #[observe]
    pub deck_alpha: u8,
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
            word_alpha: 0,
            deck_alpha: 0,
            pulse_alpha: 255,
            usb_online,
            elapsed_ms: 0,
            pulse_phase_ms: 0,
            replay_gen: 0,
        }
    }

    pub fn replay(&mut self) {
        self.elapsed_ms = 0;
        self.word_alpha = 0;
        self.deck_alpha = 0;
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
            let wa = splash_ramp_u8(next, 460, 440);
            if self.word_alpha != wa {
                self.word_alpha = wa;
            }
            let da = splash_ramp_u8(next, 680, 480);
            if self.deck_alpha != da {
                self.deck_alpha = da;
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
    emblems: query!(mut MiruiBootEmblem),
) {
    state.advance(u32::from(dt.0), is_usb_online());
    let next_ms = state.current_elapsed_ms();
    for mut emblem in emblems {
        if emblem.elapsed_ms != next_ms {
            emblem.elapsed_ms = next_ms;
        }
    }
}

#[mirui::view(component = MiruiBootEmblem, invalidation = Visual)]
fn paint_boot_emblem(emblem: component!(), paint: paint!()) {
    let rect = paint.rect();
    if rect.w <= Fixed::ZERO || rect.h <= Fixed::ZERO {
        return;
    }

    let t = emblem.elapsed_ms;
    if t < SPLASH_INTRO_MS {
        paint.request_frame();
    }

    let side = rect.w.min(rect.h);
    let draw_side = side - Fixed::from_int(22);
    if draw_side <= Fixed::ZERO {
        return;
    }
    let scale = draw_side / Fixed::from_int(EMBLEM_VIEWBOX);
    let ox = rect.x + (rect.w - draw_side) / Fixed::from_int(2);
    let oy = rect.y + (rect.h - draw_side) / Fixed::from_int(2);
    let base_xform = paint
        .transform()
        .compose(&Transform::translate(ox, oy))
        .compose(&Transform::scale(scale, scale));

    // 1. Subtle Leica-style optical calibration corner brackets (fade in 300..760 ms).
    let bracket_opa = ((u16::from(splash_ramp_u8(t, 300, 460)) * 135) / 255) as u8;
    if bracket_opa > 0 {
        let arm = Fixed::from_int(8);
        let thick = Fixed::ONE;
        let x0 = rect.x + Fixed::from_int(2);
        let y0 = rect.y + Fixed::from_int(2);
        let x1 = rect.x + rect.w - Fixed::from_int(2);
        let y1 = rect.y + rect.h - Fixed::from_int(2);
        let bracket_col = Color::rgb(98, 112, 134);
        let bars = [
            Rect::new(x0, y0, arm, thick),
            Rect::new(x0, y0, thick, arm),
            Rect::new(x1 - arm, y0, arm, thick),
            Rect::new(x1 - thick, y0, thick, arm),
            Rect::new(x0, y1 - thick, arm, thick),
            Rect::new(x0, y1 - arm, thick, arm),
            Rect::new(x1 - arm, y1 - thick, arm, thick),
            Rect::new(x1 - thick, y1 - arm, thick, arm),
        ];
        let xform = paint.transform();
        for area in bars {
            paint.draw(&DrawCommand::Fill {
                area,
                transform: xform,
                quad: None,
                color: bracket_col,
                radius: Fixed::ZERO,
                opa: bracket_opa,
            });
        }
    }

    // 2. Expanding delicate optical focus ring (240..860 ms, expands & fades cleanly).
    if (240..860).contains(&t) {
        let ring_p = i32::from(splash_ease_out_cubic_q12(t, 240, 620));
        let ring_opa = (((4096 - ring_p) * 140) / 4096).clamp(0, 255) as u8;
        if ring_opa > 2 {
            let r_vb = Fixed::from_ratio(160 + (ring_p * 360) / 4096, 10);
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

    // 3. Official `mirui` opposing diamond chevron wings sliding into optical lock-in (0..540 ms).
    let wing_p = i32::from(splash_ease_out_cubic_q12(t, 0, 540));
    let wing_opa = splash_ramp_u8(t, 0, 340);
    if wing_opa > 0 {
        let off10 = ((4096 - wing_p) * 140) / 4096; // 14.0 -> 0.0 viewbox units (stays strictly unclipped)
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

    // 4. Vermilion optical iris blooming with gentle spring overshoot (260..720 ms).
    let iris_q = splash_ease_out_back_q12(t, 260, 460);
    let iris_opa = splash_ramp_u8(t, 260, 180);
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

    // 5. Crisp white specular catch-light glint inside the upper-right iris (440..680 ms).
    let glint_q = i32::from(splash_ease_out_cubic_q12(t, 440, 240));
    let glint_opa = splash_ramp_u8(t, 440, 180);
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
}

fn slot_short_tag(kind: SlotModuleKind) -> &'static str {
    match kind {
        SlotModuleKind::Empty => "--",
        SlotModuleKind::Unknown => "UNK",
        SlotModuleKind::Joystick => "JOY",
        SlotModuleKind::Rotary => "ROT",
        SlotModuleKind::Interaction => "IO",
        SlotModuleKind::Environment => "ENV",
        SlotModuleKind::LedMatrix => "LED",
        SlotModuleKind::Camera => "CAM",
    }
}

#[mirui::compose]
fn boot_splash_view(
    state: model!(SplashState),
    hw: model!(Mosaico),
    board_rev: &'static str,
) -> Entity {
    ui! {
        Column (
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: Padding::hv(10, 8),
            bg_color: BG_OBSIDIAN,
            justify: JustifyContent::SpaceBetween
        ) {
            // Top micro-engraved hardware header
            Row (
                width: Dimension::FULL,
                height: 14,
                align: AlignItems::Center,
                justify: JustifyContent::SpaceBetween
            ) {
                Row (gap: 4, align: AlignItems::Center) {
                    Text (
                        font_size: 8,
                        text_color: ${ Color::rgba(INK_MUTED.r, INK_MUTED.g, INK_MUTED.b, state.deck_alpha()) },
                        "ESP-MOSAICO"
                    )
                    Text (
                        font_size: 8,
                        text_color: ${ Color::rgba(INK_CHAMPAGNE.r, INK_CHAMPAGNE.g, INK_CHAMPAGNE.b, state.deck_alpha()) },
                        board_rev
                    )
                }
                Text (
                    font_size: 8,
                    text_color: ${ Color::rgba(INK_DIM.r, INK_DIM.g, INK_DIM.b, state.deck_alpha()) },
                    "240x240 @2x"
                )
            }

            // Center Stage: Official Animated `mirui` Optical Emblem + Brand Lockup (tap to replay!)
            Column (
                width: Dimension::FULL,
                grow: 1,
                gap: 6,
                align: AlignItems::Center,
                justify: JustifyContent::Center
            ) {
                View (
                    width: 102,
                    height: 102
                ) [MiruiBootEmblem::default()] on Tap {
                    state.replay();
                }

                // Official `mirui` wordmark + twin vermilion/cobalt brand jewels + LIVE tag
                Row (gap: 6, align: AlignItems::Center) {
                    Text (
                        font_size: 21,
                        text_color: ${ Color::rgba(MIRUI_INK.r, MIRUI_INK.g, MIRUI_INK.b, state.word_alpha()) },
                        "mirui"
                    )
                    Row (gap: 3, align: AlignItems::Center) {
                        View (
                            width: 5,
                            height: 5,
                            border_radius: 3,
                            bg_color: ${ Color::rgba(MIRUI_VERMILION.r, MIRUI_VERMILION.g, MIRUI_VERMILION.b, state.word_alpha()) }
                        )
                        View (
                            width: 5,
                            height: 5,
                            border_radius: 3,
                            bg_color: ${ Color::rgba(MIRUI_COBALT.r, MIRUI_COBALT.g, MIRUI_COBALT.b, state.word_alpha()) }
                        )
                    }
                    Column (
                        padding: Padding::hv(5, 2),
                        border_radius: 4,
                        border_width: 1,
                        border_color: ${ Color::rgba(BRASS_ACCENT.r, BRASS_ACCENT.g, BRASS_ACCENT.b, state.word_alpha() / 2) },
                        bg_color: ${ Color::rgba(28, 24, 18, state.word_alpha()) }
                    ) {
                        Text (
                            font_size: 8,
                            text_color: ${ Color::rgba(INK_CHAMPAGNE.r, INK_CHAMPAGNE.g, INK_CHAMPAGNE.b, state.word_alpha()) },
                            "LIVE"
                        )
                    }
                }
            }

            // Bottom Precision Hardware Launchpad Deck
            Column (width: Dimension::FULL, gap: 6) {
                // Machined hairline divider with centered champagne-brass accent bar
                Stack (width: Dimension::FULL, height: 2) {
                    Column (width: Dimension::FULL, height: Dimension::FULL, justify: JustifyContent::Center) {
                        View (
                            width: Dimension::FULL,
                            height: 1,
                            bg_color: ${ Color::rgba(HAIRLINE_MUTED.r, HAIRLINE_MUTED.g, HAIRLINE_MUTED.b, state.deck_alpha()) }
                        )
                    }
                    Row (width: Dimension::FULL, height: Dimension::FULL, justify: JustifyContent::Center, align: AlignItems::Center) {
                        View (
                            width: 34,
                            height: 2,
                            border_radius: 1,
                            bg_color: ${ Color::rgba(BRASS_ACCENT.r, BRASS_ACCENT.g, BRASS_ACCENT.b, state.deck_alpha()) }
                        )
                    }
                }

                Column (
                    width: Dimension::FULL,
                    padding: Padding::hv(9, 6),
                    gap: 4,
                    border_radius: 8,
                    border_width: 1,
                    border_color: ${ Color::rgba(BORDER_CARD.r, BORDER_CARD.g, BORDER_CARD.b, state.deck_alpha()) },
                    bg_color: ${ Color::rgba(BG_CARD.r, BG_CARD.g, BG_CARD.b, state.deck_alpha()) }
                ) {
                    // Row 1: Live 2x10P pin-header slots + silicon acceleration badges
                    Row (
                        width: Dimension::FULL,
                        align: AlignItems::Center,
                        justify: JustifyContent::SpaceBetween
                    ) {
                        Row (gap: 8, align: AlignItems::Center) {
                            Text (
                                capacity: 8,
                                width: 44,
                                font_size: 8,
                                text_color: ${
                                    let a = state.deck_alpha();
                                    let c = if hw.slots().left_kind() != SlotModuleKind::Empty {
                                        ACCENT_EMERALD
                                    } else {
                                        INK_DIM
                                    };
                                    Color::rgba(c.r, c.g, c.b, a)
                                },
                                ${ format_args!("H2:{}", slot_short_tag(hw.slots().left_kind())) }
                            )
                            Text (
                                capacity: 8,
                                width: 44,
                                font_size: 8,
                                text_color: ${
                                    let a = state.deck_alpha();
                                    let c = if hw.slots().right_kind() != SlotModuleKind::Empty {
                                        ACCENT_EMERALD
                                    } else {
                                        INK_DIM
                                    };
                                    Color::rgba(c.r, c.g, c.b, a)
                                },
                                ${ format_args!("H1:{}", slot_short_tag(hw.slots().right_kind())) }
                            )
                        }
                        Text (
                            font_size: 8,
                            text_color: ${ Color::rgba(ACCENT_CYAN.r, ACCENT_CYAN.g, ACCENT_CYAN.b, state.deck_alpha()) },
                            "S31 320M  PPA"
                        )
                    }

                    // Row 2: Live USB-HS Link status + breathing jewel + battery readout
                    Row (
                        width: Dimension::FULL,
                        align: AlignItems::Center,
                        justify: JustifyContent::SpaceBetween
                    ) {
                        Row (gap: 5, align: AlignItems::Center) {
                            View (
                                width: 6,
                                height: 6,
                                border_radius: 3,
                                bg_color: ${
                                    let a = ((u16::from(state.deck_alpha()) * u16::from(state.pulse_alpha())) / 255) as u8;
                                    let c = if state.usb_online() { ACCENT_EMERALD } else { ACCENT_AMBER };
                                    Color::rgba(c.r, c.g, c.b, a)
                                }
                            )
                            Text (
                                capacity: 22,
                                width: 132,
                                font_size: 8,
                                text_color: ${
                                    let a = state.deck_alpha();
                                    let c = if state.usb_online() { MIRUI_INK } else { INK_MUTED };
                                    Color::rgba(c.r, c.g, c.b, a)
                                },
                                ${
                                    if state.usb_online() {
                                        "USB-HS LIVE-LINK READY"
                                    } else {
                                        "STANDBY  CONNECT USB"
                                    }
                                }
                            )
                        }
                        Text (
                            capacity: 6,
                            width: 30,
                            font_size: 8,
                            text_color: ${
                                let a = state.deck_alpha();
                                let c = if hw.power().charging() { ACCENT_EMERALD } else { INK_MUTED };
                                Color::rgba(c.r, c.g, c.b, a)
                            },
                            ${
                                format_args!(
                                    "{}",
                                    BatFmt {
                                        ready: hw.power().ready(),
                                        charging: hw.power().charging(),
                                        percent: hw.power().percent(),
                                    }
                                )
                            }
                        )
                    }
                }
            }
        }
    }
}

/// Mount the animated `mirui` boot splash & hardware standby launchpad onto `app`.
pub fn mount<B: Surface, F: RendererFactory<B>>(app: &mut App<B, F>, board_rev: &'static str) {
    let state = app.add_model(SplashState::new(is_usb_online())).finish();
    let hw = app
        .singleton_model::<Mosaico>()
        .expect("MosaicoPlugin must be installed before mounting boot splash");
    app.with_widget(paint_boot_emblem::view().with_systems([tick_splash::system(state.clone())]));
    let root = app.spawn_root().id();
    app.compose(root, boot_splash_view(state, hw, board_rev));
}
