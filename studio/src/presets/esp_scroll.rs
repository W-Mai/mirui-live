use mirui::info;
use mirui::input::event::scroll::ScrollConfig;
use mirui::prelude::*;
use mirui::ui::widgets::{Button, Text};

const MINT: Color = Color::rgb(120, 234, 197);
const SKY: Color = Color::rgb(137, 193, 255);
const LILAC: Color = Color::rgb(197, 168, 252);
const PEACH: Color = Color::rgb(255, 168, 128);
const HONEY: Color = Color::rgb(255, 211, 103);
const ROSE: Color = Color::rgb(251, 151, 184);

// Mounting Palette supplies ScrollConfig, then ScrollOffset.
#[component]
#[requires(ScrollConfig)]
pub struct Palette;

#[model(export)]
pub struct Lab {
    #[observe]
    pub y: i32,
    #[observe]
    pub ink: Color,
}

#[model]
impl Lab {
    pub fn new() -> Self {
        Self { y: 0, ink: MINT }
    }

    pub fn moved(&mut self, offset: Fixed) {
        let y = offset.to_int();
        if y / 16 != self.y / 16 {
            info!(target: "scroll", "y = {} px", y);
        }
        self.y = y;
    }

    pub fn pick(&mut self, name: &'static str, swatch: Color) {
        self.ink = swatch;
        info!(target: "palette", "selected {} at {} px", name, self.y);
    }
}

#[compose]
fn swatch(state: model!(Lab), name: &'static str, color: Color) -> Entity {
    ui! {
        Button (name, width: 114, height: 28, shrink: 0.0,
                border_radius: 6, font_size: 12,
                normal_color: color, text_color: Color::rgb(21, 29, 42))
            on Tap { state.pick(name, color); }
    }
}

#[compose(export)]
pub fn palette(state: model!(Lab)) -> Entity {
    ui! {
        Column (width: Dimension::FULL, height: Dimension::FULL,
                padding: 7, gap: 5, bg_color: Color::rgb(15, 21, 31)) {
            Row (width: Dimension::FULL, height: 15,
                 justify: JustifyContent::SpaceBetween,
                 align: AlignItems::Center) {
                Text ("DRAG + TAP", font_size: 10,
                      text_color: ${ state.ink() })
                Text ("{} px", id: "position", font_size: 10,
                      text_color: Color::rgb(223, 232, 247),
                      capacity: 10, ${ state.y() })
            }
            Column (id: "palette", width: 114, height: 94, gap: 5)
                [Palette] {
                swatch(state, "Mint", MINT)
                swatch(state, "Sky", SKY)
                swatch(state, "Lilac", LILAC)
                swatch(state, "Peach", PEACH)
                swatch(state, "Honey", HONEY)
                swatch(state, "Rose", ROSE)
            } on ScrollChanged(|ev| { state.moved(ev.new.y); })
        }
    }
}

#[preview(name = "Scroll Lab", size = (156, 156), theme = "dark")]
pub fn preview(state: model!(Lab)) -> Entity {
    ui! { palette(state) }
}
