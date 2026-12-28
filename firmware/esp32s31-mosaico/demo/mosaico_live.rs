//! 480x480 AMOLED Capacitive-Touch Interactive Live App for ESP-Mosaico (ESP32-S31).
//!
//! Hot-pushed over High-Speed USB-HS (`mirui-live`) into the full `NativeProfile::default()`
//! Open-Host firmware. Showcases live fixed-point `Canvas` rendering, `Slider`, `Switch`,
//! `Button`, `animated!` spring transitions, and Dark / Light semantic `ColorToken` themes.

use mirui::info;
use mirui::prelude::*;
use mirui::ui::ComputedRect;
use mirui::ui::widgets::{Button, Canvas, Slider, Switch, Text};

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
            angle: 0,
            speed: 5,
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

    pub fn set_running(&mut self, running: bool) {
        self.running = running;
        self.taps += 1;
        info!(target: "live", "running={}", self.running);
    }

    pub fn set_speed(&mut self, speed: i32) {
        self.speed = speed.clamp(1, 16);
    }

    pub fn set_harmonics(&mut self, harmonics: i32) {
        self.harmonics = harmonics.clamp(1, 6);
    }

    pub fn step_speed(&mut self, delta: i32) {
        self.speed = (self.speed + delta).clamp(1, 16);
        self.taps += 1;
    }

    pub fn toggle_pulse(&mut self) {
        self.pulse_mode = !self.pulse_mode;
        self.taps += 1;
        info!(target: "live", "pulse_mode={}", self.pulse_mode);
    }

    pub fn reset(&mut self) {
        self.speed = 5;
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
    theme: res!(Theme),
    rows: query!(mut Canvas, ComputedRect; with OrbitalScope;),
) {
    let angle = state.angle_deg();
    let harm = state.harmonics();
    let pulse = state.pulse_mode();

    let primary = theme.resolve(ColorToken::Primary);
    let success = theme.resolve(ColorToken::Success);
    let secondary = theme.resolve(ColorToken::Secondary);
    let error = theme.resolve(ColorToken::Error);
    let outline = theme.resolve(ColorToken::Outline);
    let surface = theme.resolve(ColorToken::SurfaceVariant);

    let beam_color = if pulse { secondary } else { primary };
    let sat_color = if pulse { error } else { success };

    for (canvas, rect) in rows {
        let w = rect.0.w;
        let h = rect.0.h;
        let cx = w / 2;
        let cy = h / 2;
        let max_r = (w.min(h) / 2 - Fixed::from_int(10)).max(Fixed::from_int(16));

        canvas.clear();
        canvas.fill_rounded_rect(0, 0, w, h, 14, surface);

        // Concentric radar grid + crosshair.
        canvas.stroke_circle(cx, cy, max_r, 1, outline);
        canvas.stroke_circle(cx, cy, (max_r * 2) / 3, 1, outline);
        canvas.stroke_circle(cx, cy, max_r / 3, 1, outline);
        canvas.line(cx - max_r, cy, cx + max_r, cy, 1, outline);
        canvas.line(cx, cy - max_r, cx, cy + max_r, 1, outline);

        // Trailing sweep arc echoes.
        let mut echo = 1;
        while echo <= 4 {
            let e_deg: Fixed = ((angle + 360 - echo * 12) % 360).into();
            let ex = cx + Fixed::cos_deg(e_deg) * max_r;
            let ey = cy + Fixed::sin_deg(e_deg) * max_r;
            canvas.line(cx, cy, ex, ey, 1, outline);
            echo += 1;
        }

        // Primary radar sweep beam.
        let deg: Fixed = angle.into();
        let tx = cx + Fixed::cos_deg(deg) * max_r;
        let ty = cy + Fixed::sin_deg(deg) * max_r;
        canvas.line(cx, cy, tx, ty, 3, beam_color);
        canvas.fill_circle(tx, ty, 5, beam_color);

        // Harmonic orbital satellites (count controlled live by slider!).
        let mut idx = 0;
        while idx < harm {
            let phase = (angle * (idx + 2) + idx * 60) % 360;
            let p_deg: Fixed = phase.into();
            let orbit_r = (max_r * (idx + 2)) / (harm + 2);
            let sx = cx + Fixed::cos_deg(p_deg) * orbit_r;
            let sy = cy + Fixed::sin_deg(p_deg) * orbit_r;
            let dot_r = if pulse { 6 } else { 4 };
            let col = if idx % 2 == 0 { sat_color } else { primary };
            canvas.fill_circle(sx, sy, dot_r, col);
            idx += 1;
        }

        // Center beacon.
        canvas.fill_circle(cx, cy, 4, sat_color);
    }
}

#[install(export)]
fn setup(app: &mut Setup<'_>, state: model!(MosaicoLiveState)) {
    app.add_timer(orbital_tick::timer(state.clone()));
    app.add_system(paint_orbital::system(state));
}

const BTN_STYLE: StylePreset = style! {
    grow: 1,
    height: 44,
    padding: 0,
    border_radius: 10,
};

#[compose(export)]
pub fn mosaico_live_view(state: model!(MosaicoLiveState)) -> Entity {
    let smooth_speed = animated!(SMOOTH, state.speed());
    let smooth_harm = animated!(SMOOTH, state.harmonics());

    ui! {
        Column (
            id: "live_root",
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 20,
            gap: 12,
            bg_color: ColorToken::Surface
        ) {
            // Top bar: title + live animated status pill.
            Row (
                id: "header",
                width: Dimension::FULL,
                justify: JustifyContent::SpaceBetween,
                align: AlignItems::Center
            ) {
                Column (gap: 2) {
                    Text ("MIRUI LIVE", font_size: 18, text_color: ColorToken::OnSurface)
                    Text (
                        "ESP32-S31 480x480 Hot-Reload",
                        font_size: 12,
                        text_color: ColorToken::OnSurfaceVariant
                    )
                }
                View (
                    id: "status_pill",
                    padding: Padding::hv(12, 6),
                    border_radius: ${ if state.pulse_mode() { 14 } else { 8 } },
                    bg_color: ${
                        if !state.running() {
                            ColorToken::Error
                        } else if state.pulse_mode() {
                            ColorToken::Secondary
                        } else {
                            ColorToken::Success
                        }
                    },
                    animate: (bg_color = SNAPPY, border_radius = SMOOTH)
                ) {
                    Text (
                        "{}",
                        capacity: 10,
                        font_size: 12,
                        text_color: ColorToken::OnPrimary,
                        ${
                            if !state.running() {
                                "PAUSED"
                            } else if state.pulse_mode() {
                                "PULSE"
                            } else {
                                "LIVE"
                            }
                        }
                    )
                }
            }

            // Live fixed-point 440x210 interactive Canvas scope.
            Canvas (
                id: "orbital_canvas",
                width: Dimension::FULL,
                height: 206
            ) [
                OrbitalScope,
            ]

            // Telemetry & sliders panel.
            Column (
                id: "controls_card",
                width: Dimension::FULL,
                padding: Padding::hv(14, 12),
                gap: 10,
                border_radius: 12,
                border_width: 1,
                border_color: ColorToken::Outline,
                bg_color: ColorToken::SurfaceVariant
            ) {
                Row (width: Dimension::FULL, justify: JustifyContent::SpaceBetween, align: AlignItems::Center) {
                    Text ("Sweep Speed", font_size: 13, text_color: ColorToken::OnSurface)
                    Text (
                        "{} deg/tick",
                        capacity: 14,
                        font_size: 12,
                        text_color: ColorToken::Primary,
                        smooth_speed.get()
                    )
                }
                Slider (
                    id: "speed_slider",
                    width: Dimension::FULL,
                    height: 28,
                    min: 1,
                    max: 16,
                    value: ${ state.speed() }
                ) on ValueChanged(|ev| {
                    state.set_speed(ev.new.to_int());
                })

                Row (width: Dimension::FULL, justify: JustifyContent::SpaceBetween, align: AlignItems::Center) {
                    Text ("Orbital Satellites", font_size: 13, text_color: ColorToken::OnSurface)
                    Text (
                        "{} nodes | {} taps",
                        capacity: 24,
                        font_size: 12,
                        text_color: ColorToken::Success,
                        smooth_harm.get(),
                        ${ state.taps() }
                    )
                }
                Slider (
                    id: "harm_slider",
                    width: Dimension::FULL,
                    height: 28,
                    min: 1,
                    max: 6,
                    value: ${ state.harmonics() }
                ) on ValueChanged(|ev| {
                    state.set_harmonics(ev.new.to_int());
                })
            }

            // Bottom touch action bar: Switch + step/mode/reset Buttons.
            Row (
                id: "action_bar",
                width: Dimension::FULL,
                gap: 10,
                align: AlignItems::Center
            ) {
                Row (
                    padding: Padding::hv(10, 8),
                    gap: 8,
                    border_radius: 10,
                    bg_color: ColorToken::SurfaceVariant,
                    align: AlignItems::Center
                ) {
                    Switch (
                        id: "run_switch",
                        on: ${ state.running() }
                    ) on Toggled(|ev| {
                        state.set_running(ev.now);
                    })
                    Text ("Run", font_size: 13, text_color: ColorToken::OnSurface)
                }
                Button (id: "btn_slow", style: BTN_STYLE, "-Spd") on Tap {
                    state.step_speed(-2);
                }
                Button (id: "btn_fast", style: BTN_STYLE, "+Spd") on Tap {
                    state.step_speed(2);
                }
                Button (id: "btn_pulse", style: BTN_STYLE, "Pulse") on Tap {
                    state.toggle_pulse();
                }
                Button (id: "btn_reset", style: BTN_STYLE, "Reset") on Tap {
                    state.reset();
                }
            }
        }
    }
}

#[preview(name = "Mosaico Live - Dark", size = (480, 480), theme = "dark")]
#[preview(name = "Mosaico Live - Light", size = (480, 480), theme = "light")]
pub fn mosaico_live_preview(state: model!(MosaicoLiveState)) -> Entity {
    ui! {
        mosaico_live_view (state)
    }
}
