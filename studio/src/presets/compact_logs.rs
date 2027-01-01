use mirui::prelude::*;
use mirui::ui::widgets::{Button, Text};
use mirui::{info, warn};

#[model(export)]
pub struct LogLab {
    #[observe]
    pub value: i32,
}

#[model]
impl LogLab {
    pub fn new() -> Self {
        info!(target: "lab", "Ready. Tap +1, +5, Burst or Reset.");
        Self { value: 0 }
    }

    pub fn step(&mut self) {
        self.value += 1;
        info!(target: "count", "+1  total = {}", self.value);
    }

    pub fn jump(&mut self) {
        self.value += 5;
        warn!(target: "count", "+5  total = {}", self.value);
    }

    pub fn burst(&mut self) {
        for i in 1..10 {
            info!(target: "burst", "sample {}", i);
        }
        self.value += 9;
    }

    pub fn reset(&mut self) {
        info!(target: "count", "reset {} -> 0", self.value);
        self.value = 0;
    }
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
pub fn lab(state: model!(LogLab)) -> Entity {
    ui! {
        Column (
            frame: Dimension::FULL,
            align: AlignItems::Center,
            justify: JustifyContent::Center,
            bg_color: Color::rgb(15, 21, 31)
        ) {
            Column (
                frame: Dimension::FULL,
                max_width: @parent.height { (parent.height * 2).clamp(160.into(), 480.into()) },
                max_height: @parent.width { (parent.width * 3 / 2).clamp(112.into(), 352.into()) },
                padding: @(parent.width, parent.height) { panel_padding(parent.width.min(parent.height)) },
                font_size: @(parent.width, parent.height) { (5 + parent.width.min(parent.height).to_int() / 24).clamp(8, 16) as u16 },
                row_gap: @parent.height { (parent.height / 24).clamp(2.into(), 10.into()) }
            ) {
                Row (
                    visible: @parent.height { parent.height >= 88 },
                    width: Dimension::FULL,
                    justify: JustifyContent::SpaceBetween,
                    align: AlignItems::Center
                ) {
                    Text (
                        "LOG LAB",
                        text_color: Color::rgb(179, 198, 221)
                    )
                    Text (
                        "LIVE",
                        visible: @parent.width { parent.width >= 88 },
                        text_color: Color::rgb(102, 233, 186)
                    )
                }
                Text (
                    "{}",
                    id: "total",
                    font_size: @(parent.width, parent.height) { (parent.width.min(parent.height).to_int() / 6).clamp(10, 48) as u16 },
                    text_color: Color::rgb(248, 251, 255),
                    capacity: 12,
                    ${ state.value() }
                )
                Row (width: Dimension::FULL, gap: 3, grow: 1) {
                    Button (
                        "+1",
                        id: "step",
                        style: ACTION,
                        normal_color: Color::rgb(45, 92, 195),
                        text_color: Color::rgb(255, 255, 255)
                    ) on Tap { state.step(); }
                    Button (
                        "+5",
                        id: "jump",
                        style: ACTION,
                        normal_color: Color::rgb(255, 191, 96),
                        text_color: Color::rgb(46, 28, 4)
                    ) on Tap { state.jump(); }
                }
                Row (width: Dimension::FULL, gap: 3, grow: 1) {
                    Button (
                        "Burst",
                        id: "burst",
                        style: ACTION,
                        normal_color: Color::rgb(43, 55, 74),
                        text_color: Color::rgb(234, 240, 250)
                    ) on Tap { state.burst(); }
                    Button (
                        "Reset",
                        id: "reset",
                        style: ACTION,
                        normal_color: Color::rgb(43, 55, 74),
                        text_color: Color::rgb(234, 240, 250)
                    ) on Tap { state.reset(); }
                }
            }
        }
    }
}

#[preview(name = "Log Lab", size = (128, 128), theme = "dark")]
pub fn preview(state: model!(LogLab)) -> Entity {
    ui! {
        lab (state)
    }
}
