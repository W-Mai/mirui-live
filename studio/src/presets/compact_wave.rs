use mirui::prelude::*;
use mirui::ui::ComputedRect;
use mirui::ui::widgets::{Button, Canvas, Text};

#[model(export)]
pub struct WaveState {
    #[observe]
    pub phase: i32,
    #[observe]
    pub dots: i32,
    #[observe]
    pub running: bool,
}

#[model]
impl WaveState {
    pub fn new() -> Self {
        Self {
            phase: 0,
            dots: 9,
            running: true,
        }
    }

    pub fn step(&mut self) {
        if self.running {
            self.phase = (self.phase + 6) % 360;
        }
    }

    pub fn toggle(&mut self) {
        self.running = !self.running;
    }

    pub fn more(&mut self) {
        self.dots = if self.dots >= 13 { 5 } else { self.dots + 2 };
    }
}

#[component]
struct WavePlot;

#[timer(every = 33, export)]
fn wave_tick(state: model!(WaveState)) {
    state.step();
}

#[system(order = Animation, export)]
fn paint_wave(
    state: model!(WaveState),
    theme: res!(Theme),
    rows: query!(mut Canvas, ComputedRect; with WavePlot;),
) {
    let phase = state.phase();
    let count = state.dots();
    let primary = theme.resolve(ColorToken::Primary);
    let success = theme.resolve(ColorToken::Success);
    let surface = theme.resolve(ColorToken::SurfaceVariant);
    let outline = theme.resolve(ColorToken::Outline);

    for (canvas, rect) in rows {
        let w = rect.0.w;
        let h = rect.0.h;
        let cy = h / 2;
        let amp = h / 3;
        let step_x = w / (count + 1);
        let margin = Fixed::from_int(6);

        canvas.clear();
        canvas.fill_rounded_rect(0, 0, w, h, 6, surface);
        canvas.line(margin, cy, w - margin, cy, 1, outline);

        let mut px = Fixed::ZERO;
        let mut py = cy;
        for i in 0..count {
            let x = step_x * (i + 1);
            let a: Fixed = ((phase + i * 36) % 360).into();
            let b: Fixed = ((phase * 2 + i * 54) % 360).into();
            let y1 = cy + Fixed::sin_deg(a) * amp;
            let y2 = cy + Fixed::cos_deg(b) * (amp / 2);
            if i > 0 {
                canvas.line(px, py, x, y1, 2, primary);
            }
            canvas.fill_circle(x, y1, 3, primary);
            canvas.fill_circle(x, y2, 2, success);
            px = x;
            py = y1;
        }
    }
}

#[install(export)]
fn setup(app: &mut Setup<'_>, state: model!(WaveState)) {
    app.add_timer(wave_tick::timer(state.clone()));
    app.add_system(paint_wave::system(state));
}

fn panel_padding(edge: Fixed) -> Padding {
    // Leave room for the corners of a round watch display.
    Padding::all(((edge - Fixed::from_int(96)) / 4).clamp(3.into(), 36.into()))
}

const ACTION: StylePreset = style! {
    grow: 1,
    height: Dimension::FULL,
    padding: 0,
    border_radius: 5,
};

#[compose(export)]
pub fn scope_panel(state: model!(WaveState)) -> Entity {
    ui! {
        Column (
            frame: Dimension::FULL,
            align: AlignItems::Center,
            justify: JustifyContent::Center,
            bg_color: ColorToken::Surface
        ) {
            Column (
                id: "scope_root",
                frame: Dimension::FULL,
                max_width: @parent.height { (parent.height * 2).clamp(160.into(), 480.into()) },
                max_height: @parent.width { (parent.width * 3 / 2).clamp(112.into(), 352.into()) },
                padding: @(parent.width, parent.height) { panel_padding(parent.width.min(parent.height)) },
                font_size: @(parent.width, parent.height) { (5 + parent.width.min(parent.height).to_int() / 24).clamp(8, 16) as u16 },
                row_gap: @parent.height { (parent.height / 24).clamp(2.into(), 10.into()) }
            ) {
                Row (
                    id: "scope_hdr",
                    width: Dimension::FULL,
                    justify: JustifyContent::SpaceBetween,
                    align: AlignItems::Center
                ) {
                    Text ("WAVE", id: "scope_lbl", text_color: ColorToken::OnSurface)
                    Text (
                        "N={}",
                        id: "scope_n",
                        capacity: 8,
                        text_color: ColorToken::Success,
                        ${ state.dots() }
                    )
                }
                Canvas (id: "scope_canvas", width: Dimension::FULL, grow: 1) [
                    WavePlot,
                ]
                Row (
                    id: "scope_btns",
                    width: Dimension::FULL,
                    height: @(parent.width, parent.height) { (parent.width.min(parent.height) / 5).clamp(16.into(), 42.into()) },
                    gap: 4
                ) {
                    Button (id: "btn_play", style: ACTION, "Play") on Tap { state.toggle(); }
                    Button (id: "btn_dots", style: ACTION, "Dots") on Tap { state.more(); }
                }
            }
        }
    }
}

#[preview(name = "Scope · Dark", size = (128, 128), theme = "dark")]
pub fn scope_preview(state: model!(WaveState)) -> Entity {
    ui! {
        scope_panel (state)
    }
}
