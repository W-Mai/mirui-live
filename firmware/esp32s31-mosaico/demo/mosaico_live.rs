//! Interactive OLED Orbital Telemetry Scope for ESP32-S31 (240x240 @ 2.0x HiDPI,
//! `safe_insets = 11 lpx`, `screen_radius = 34 lpx`).
//!
//! Designed for pure `mircc live upload` / `mircc live watch` over direct USB-HS
//! serial or Studio Bridge multiplexing. Demonstrates fixed-point `Canvas` radar
//! rendering, `Slider`, reactive `Button`s, `animated!` transitions, and pure OLED
//! `#000000` surface aesthetics respecting device `safe_insets`.

use mirui::info;
use mirui::prelude::*;
use mirui::ui::ComputedRect;
use mirui::ui::widgets::{Button, Canvas, Slider, Text};

const BG_OLED: Color = Color::rgb(0, 0, 0);
const PANEL_BG: Color = Color::rgb(13, 17, 24);
const SCOPE_BG: Color = Color::rgb(8, 11, 17);
const BORDER_SUBTLE: Color = Color::rgb(28, 36, 49);
const GRID_DIM: Color = Color::rgb(24, 35, 50);
const GRID_AXIS: Color = Color::rgb(34, 48, 68);
const TEXT_PRIMARY: Color = Color::rgb(238, 242, 248);
const TEXT_MUTED: Color = Color::rgb(132, 146, 166);
const CYAN: Color = Color::rgb(56, 189, 248);
const CYAN_ECHO_1: Color = Color::rgb(28, 102, 138);
const CYAN_ECHO_2: Color = Color::rgb(18, 62, 86);
const CYAN_ECHO_3: Color = Color::rgb(12, 38, 54);
const EMERALD: Color = Color::rgb(52, 211, 153);
const CORAL: Color = Color::rgb(251, 113, 133);
const CORAL_ECHO_1: Color = Color::rgb(136, 56, 72);
const CORAL_ECHO_2: Color = Color::rgb(82, 34, 46);
const CORAL_ECHO_3: Color = Color::rgb(48, 22, 30);
const AMBER: Color = Color::rgb(251, 191, 36);
const BTN_IDLE: Color = Color::rgb(22, 28, 39);
const BTN_ACTIVE_CYAN: Color = Color::rgb(20, 68, 94);
const BTN_ACTIVE_CORAL: Color = Color::rgb(96, 32, 46);

#[model(export)]
pub struct MosaicoLiveState {
    pub angle: i32,
    #[observe]
    pub speed: i32,
    #[observe]
    pub harmonics: i32,
    #[observe]
    pub running: bool,
    #[observe]
    pub pulse_mode: bool,
    #[observe]
    pub taps: i32,
}

#[model]
impl MosaicoLiveState {
    pub fn new() -> Self {
        Self {
            angle: 35,
            speed: 4,
            harmonics: 3,
            running: true,
            pulse_mode: false,
            taps: 0,
        }
    }

    pub fn tick(&mut self) {
        if self.running {
            self.angle = (self.angle + self.speed) % 360;
        }
    }

    pub fn angle_deg(&self) -> i32 {
        self.angle
    }

    pub fn toggle_run(&mut self) {
        self.running = !self.running;
        self.taps += 1;
        info!(target: "live", "running={}", self.running);
    }

    pub fn set_speed(&mut self, speed: i32) {
        self.speed = speed.clamp(1, 16);
    }

    pub fn set_harmonics(&mut self, harmonics: i32) {
        self.harmonics = harmonics.clamp(1, 6);
    }

    pub fn toggle_pulse(&mut self) {
        self.pulse_mode = !self.pulse_mode;
        self.taps += 1;
        info!(target: "live", "pulse_mode={}", self.pulse_mode);
    }

    pub fn reset(&mut self) {
        self.speed = 4;
        self.harmonics = 3;
        self.running = true;
        self.pulse_mode = false;
        self.taps += 1;
        info!(target: "live", "reset");
    }
}

#[component]
struct OrbitalScope;

#[timer(every = 16, export)]
fn orbital_tick(state: model!(MosaicoLiveState)) {
    state.tick();
}

#[system(order = Animation, export)]
fn paint_orbital(
    state: model!(MosaicoLiveState),
    rows: query!(mut Canvas, ComputedRect; with OrbitalScope;),
) {
    let angle = state.angle_deg();
    let harm = state.harmonics();
    let pulse = state.pulse_mode();

    let beam = if pulse { CORAL } else { CYAN };
    let echo1 = if pulse { CORAL_ECHO_1 } else { CYAN_ECHO_1 };
    let echo2 = if pulse { CORAL_ECHO_2 } else { CYAN_ECHO_2 };
    let echo3 = if pulse { CORAL_ECHO_3 } else { CYAN_ECHO_3 };
    let sat_alt = if pulse { AMBER } else { EMERALD };

    for (canvas, rect) in rows {
        let w = rect.0.w;
        let h = rect.0.h;
        let cx = w / 2;
        let cy = h / 2;
        let max_r = (w.min(h) / 2 - Fixed::from_int(7)).max(Fixed::from_int(14));

        canvas.clear();
        canvas.fill_rounded_rect(0, 0, w, h, 13, SCOPE_BG);

        // Concentric range rings & fine axes.
        canvas.stroke_circle(cx, cy, max_r, 1, GRID_AXIS);
        canvas.stroke_circle(cx, cy, (max_r * 2) / 3, 1, GRID_DIM);
        canvas.stroke_circle(cx, cy, max_r / 3, 1, GRID_DIM);
        canvas.line(cx - max_r, cy, cx + max_r, cy, 1, GRID_DIM);
        canvas.line(cx, cy - max_r, cx, cy + max_r, 1, GRID_DIM);

        // 12 compass tick marks along outer ring.
        let mut tick = 0;
        while tick < 12 {
            let t_deg: Fixed = (tick * 30).into();
            let c = Fixed::cos_deg(t_deg);
            let s = Fixed::sin_deg(t_deg);
            let r_in = if tick % 3 == 0 {
                max_r - Fixed::from_int(5)
            } else {
                max_r - Fixed::from_int(3)
            };
            canvas.line(
                cx + c * r_in,
                cy + s * r_in,
                cx + c * max_r,
                cy + s * max_r,
                1,
                GRID_AXIS,
            );
            tick += 1;
        }

        // Graded phosphor sweep trail.
        let mut echo = 5;
        while echo >= 1 {
            let e_deg: Fixed = ((angle + 360 - echo * 9) % 360).into();
            let ex = cx + Fixed::cos_deg(e_deg) * max_r;
            let ey = cy + Fixed::sin_deg(e_deg) * max_r;
            let col = if echo >= 4 {
                echo3
            } else if echo >= 2 {
                echo2
            } else {
                echo1
            };
            canvas.line(cx, cy, ex, ey, 1, col);
            echo -= 1;
        }

        // Primary sweep beam + tip lock dot.
        let deg: Fixed = angle.into();
        let tx = cx + Fixed::cos_deg(deg) * max_r;
        let ty = cy + Fixed::sin_deg(deg) * max_r;
        canvas.line(cx, cy, tx, ty, 2, beam);
        canvas.fill_circle(tx, ty, 3, beam);

        // Harmonic orbital satellites.
        let mut idx = 0;
        while idx < harm {
            let phase = (angle * (idx + 2) + idx * 60) % 360;
            let p_deg: Fixed = phase.into();
            let orbit_r = (max_r * (idx + 2)) / (harm + 2);
            let sx = cx + Fixed::cos_deg(p_deg) * orbit_r;
            let sy = cy + Fixed::sin_deg(p_deg) * orbit_r;
            let dot_r = if pulse { 4 } else { 3 };
            let col = if idx % 2 == 0 { sat_alt } else { beam };
            canvas.fill_circle(sx, sy, dot_r, col);
            idx += 1;
        }

        // Subtle lateral range ruler ticks inside the scope bezel.
        let mut ry = -2;
        while ry <= 2 {
            let y_tick = cy + Fixed::from_int(ry * 12);
            let tick_w = if ry == 0 {
                Fixed::from_int(9)
            } else {
                Fixed::from_int(5)
            };
            canvas.line(Fixed::from_int(8), y_tick, Fixed::from_int(8) + tick_w, y_tick, 1, GRID_AXIS);
            canvas.line(
                w - Fixed::from_int(8) - tick_w,
                y_tick,
                w - Fixed::from_int(8),
                y_tick,
                1,
                GRID_AXIS,
            );
            ry += 1;
        }

        // Center beacon.
        canvas.fill_circle(cx, cy, 3, TEXT_PRIMARY);
    }
}

#[install(export)]
fn setup(app: &mut Setup<'_>, state: model!(MosaicoLiveState)) {
    app.add_timer(orbital_tick::timer(state.clone()));
    app.add_system(paint_orbital::system(state));
}

#[compose(export)]
pub fn mosaico_live_view(state: model!(MosaicoLiveState)) -> Entity {
    let smooth_speed = animated!(SMOOTH, state.speed());
    let smooth_harm = animated!(SMOOTH, state.harmonics());

    ui! {
        Column (
            id: "live_root",
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 3,
            gap: 6,
            bg_color: BG_OLED
        ) {
            // Top compact telemetry header (fits comfortably inside 212 lpx width).
            Row (
                id: "header",
                width: Dimension::FULL,
                height: 20,
                padding: Padding::hv(4, 0),
                justify: JustifyContent::SpaceBetween,
                align: AlignItems::Center
            ) {
                Row (gap: 6, align: AlignItems::Center) {
                    Text ("ORBITAL", font_size: 11, text_color: TEXT_PRIMARY)
                    Text (
                        "{}x | {}deg",
                        capacity: 14,
                        font_size: 9,
                        text_color: TEXT_MUTED,
                        smooth_harm.get(),
                        smooth_speed.get()
                    )
                }
                Row (
                    id: "status_pill",
                    padding: Padding::hv(7, 2),
                    gap: 4,
                    shrink: 0.0,
                    border_radius: 9,
                    border_width: 1,
                    border_color: BORDER_SUBTLE,
                    bg_color: PANEL_BG,
                    align: AlignItems::Center
                ) {
                    View (
                        width: 5,
                        height: 5,
                        border_radius: 3,
                        bg_color: ${
                            if !state.running() {
                                AMBER
                            } else if state.pulse_mode() {
                                CORAL
                            } else {
                                EMERALD
                            }
                        },
                        animate: (bg_color = SNAPPY)
                    )
                    Text (
                        "{}",
                        capacity: 6,
                        font_size: 9,
                        text_color: TEXT_PRIMARY,
                        ${
                            if !state.running() {
                                "HOLD"
                            } else if state.pulse_mode() {
                                "PULSE"
                            } else {
                                "LIVE"
                            }
                        }
                    )
                }
            }

            // Machined radar scope card (grows cleanly to fill center band).
            View (
                id: "scope_frame",
                width: Dimension::FULL,
                grow: 1,
                border_radius: 14,
                border_width: 1,
                border_color: BORDER_SUBTLE,
                bg_color: SCOPE_BG
            ) {
                Canvas (
                    id: "orbital_canvas",
                    width: Dimension::FULL,
                    height: Dimension::FULL
                ) [OrbitalScope]
            }

            // Compact dual-slider instrument deck.
            Column (
                id: "controls_card",
                width: Dimension::FULL,
                padding: Padding::hv(8, 5),
                gap: 3,
                border_radius: 12,
                border_width: 1,
                border_color: BORDER_SUBTLE,
                bg_color: PANEL_BG
            ) {
                Row (
                    width: Dimension::FULL,
                    gap: 6,
                    align: AlignItems::Center
                ) {
                    Text ("SPD", width: 24, font_size: 9, text_color: TEXT_MUTED)
                    Slider (
                        id: "speed_slider",
                        grow: 1,
                        height: 18,
                        min: 1,
                        max: 16,
                        value: ${ state.speed() }
                    ) on ValueChanged(|ev| {
                        state.set_speed(ev.new.to_int());
                    })
                    Text (
                        "{}",
                        width: 16,
                        capacity: 4,
                        font_size: 9,
                        text_color: CYAN,
                        smooth_speed.get()
                    )
                }
                Row (
                    width: Dimension::FULL,
                    gap: 6,
                    align: AlignItems::Center
                ) {
                    Text ("SAT", width: 24, font_size: 9, text_color: TEXT_MUTED)
                    Slider (
                        id: "harm_slider",
                        grow: 1,
                        height: 18,
                        min: 1,
                        max: 6,
                        value: ${ state.harmonics() }
                    ) on ValueChanged(|ev| {
                        state.set_harmonics(ev.new.to_int());
                    })
                    Text (
                        "{}",
                        width: 16,
                        capacity: 4,
                        font_size: 9,
                        text_color: EMERALD,
                        smooth_harm.get()
                    )
                }
            }

            // Tactile bottom bar (3 balanced buttons, zero wrapping).
            Row (
                id: "action_bar",
                width: Dimension::FULL,
                gap: 6,
                align: AlignItems::Center
            ) {
                Button (
                    id: "btn_run",
                    grow: 1,
                    height: 26,
                    padding: 0,
                    font_size: 10,
                    border_radius: 10,
                    normal_color: ${ if state.running() { BTN_ACTIVE_CYAN } else { BTN_IDLE } },
                    text_color: TEXT_PRIMARY,
                    ${ if state.running() { "PAUSE" } else { "RUN" } }
                ) on Tap {
                    state.toggle_run();
                }
                Button (
                    id: "btn_pulse",
                    grow: 1,
                    height: 26,
                    padding: 0,
                    font_size: 10,
                    border_radius: 10,
                    normal_color: ${ if state.pulse_mode() { BTN_ACTIVE_CORAL } else { BTN_IDLE } },
                    text_color: TEXT_PRIMARY,
                    "PULSE"
                ) on Tap {
                    state.toggle_pulse();
                }
                Button (
                    id: "btn_reset",
                    grow: 1,
                    height: 26,
                    padding: 0,
                    font_size: 10,
                    border_radius: 10,
                    normal_color: BTN_IDLE,
                    text_color: TEXT_MUTED,
                    "RESET"
                ) on Tap {
                    state.reset();
                }
            }
        }
    }
}

#[preview(name = "Mosaico Live 240", size = (240, 240), theme = "dark")]
#[preview(name = "Mosaico Safe 218", size = (218, 218), theme = "dark")]
pub fn mosaico_live_preview(state: model!(MosaicoLiveState)) -> Entity {
    ui! {
        mosaico_live_view (state)
    }
}
