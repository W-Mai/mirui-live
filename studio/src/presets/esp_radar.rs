use mirui::prelude::*;
use mirui::ui::ComputedRect;
use mirui::ui::widgets::{Button, Canvas, Text};

#[model(export)]
pub struct RadarState {
    #[observe]
    pub angle: i32,
    #[observe]
    pub speed: i32,
    #[observe]
    pub running: bool,
}

#[model]
impl RadarState {
    pub fn new() -> Self {
        Self {
            angle: 0,
            speed: 5,
            running: true,
        }
    }

    pub fn tick(&mut self) {
        if self.running {
            self.angle = (self.angle + self.speed) % 360;
        }
    }

    pub fn toggle(&mut self) {
        self.running = !self.running;
    }

    pub fn boost(&mut self) {
        self.speed = if self.speed >= 12 { 3 } else { self.speed + 3 };
    }
}

#[component]
struct RadarScope;

#[timer(every = 33, export)]
fn radar_tick(state: model!(RadarState)) {
    state.tick();
}

#[system(order = Animation, export)]
fn paint_radar(
    state: model!(RadarState),
    theme: res!(Theme),
    rows: query!(mut Canvas, ComputedRect; with RadarScope;),
) {
    let deg: Fixed = state.angle().into();
    let primary = theme.resolve(ColorToken::Primary);
    let success = theme.resolve(ColorToken::Success);
    let outline = theme.resolve(ColorToken::Outline);
    let surface = theme.resolve(ColorToken::SurfaceVariant);

    for (canvas, rect) in rows {
        let w = rect.0.w;
        let h = rect.0.h;
        let cx = w / 2;
        let cy = h / 2;
        let r = (w.min(h) / 2) - Fixed::from_int(6);

        canvas.clear();
        canvas.fill_rounded_rect(0, 0, w, h, 8, surface);
        canvas.stroke_circle(cx, cy, r, 1, outline);
        canvas.stroke_circle(cx, cy, (r * 2) / 3, 1, outline);
        canvas.stroke_circle(cx, cy, r / 3, 1, outline);
        canvas.line(cx - r, cy, cx + r, cy, 1, outline);
        canvas.line(cx, cy - r, cx, cy + r, 1, outline);

        let tx = cx + Fixed::cos_deg(deg) * r;
        let ty = cy + Fixed::sin_deg(deg) * r;
        canvas.line(cx, cy, tx, ty, 2, primary);
        canvas.fill_circle(tx, ty, 4, primary);

        let b_deg: Fixed = ((state.angle() * 2 + 120) % 360).into();
        let bx = cx + Fixed::cos_deg(b_deg) * ((r * 2) / 3);
        let by = cy + Fixed::sin_deg(b_deg) * ((r * 2) / 3);
        canvas.fill_circle(bx, by, 3, success);
        canvas.fill_circle(cx, cy, 2, success);
    }
}

#[install(export)]
fn setup(app: &mut Setup<'_>, state: model!(RadarState)) {
    app.add_timer(radar_tick::timer(state.clone()));
    app.add_system(paint_radar::system(state));
}

#[compose(export)]
pub fn radar_view(state: model!(RadarState)) -> Entity {
    ui! {
        Column (
            id: "radar_root",
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 6,
            gap: 5,
            bg_color: ColorToken::Surface
        ) {
            Row (
                id: "radar_top",
                width: Dimension::FULL,
                justify: JustifyContent::SpaceBetween,
                align: AlignItems::Center
            ) {
                Text (
                    "RADAR",
                    id: "radar_title",
                    font_size: 10,
                    text_color: ColorToken::OnSurface
                )
                Text (
                    "{:03}d",
                    id: "radar_deg",
                    font_size: 10,
                    capacity: 8,
                    text_color: ColorToken::Primary,
                    ${ state.angle() }
                )
            }
            Canvas (id: "radar_canvas", width: Dimension::FULL, grow: 1) [
                RadarScope,
            ]
            Row (id: "radar_bar", width: Dimension::FULL, gap: 4) {
                Button (id: "btn_run", grow: 1, height: 22, "Run") on Tap { state.toggle(); }
                Button (id: "btn_spd", grow: 1, height: 22, "Spd") on Tap { state.boost(); }
            }
        }
    }
}

#[preview(name = "Radar · Dark", size = (156, 156), theme = "dark")]
#[preview(name = "Radar · Light", size = (156, 156), theme = "light")]
pub fn radar_preview(state: model!(RadarState)) -> Entity {
    ui! {
        radar_view (state)
    }
}
