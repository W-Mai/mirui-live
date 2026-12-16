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

fn welcome() -> i32 {
    info!(target: "lab", "Ready. Tap +1, +5, Burst or Reset.");
    9
}

#[compose(export)]
pub fn lab(state: model!(LogLab)) -> Entity {
    let badge_size = welcome();
    ui! {
        Column (
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 7,
            gap: 4,
            bg_color: Color::rgb(15, 21, 31),
            justify: JustifyContent::SpaceBetween
        ) {
            Row (
                width: Dimension::FULL,
                justify: JustifyContent::SpaceBetween,
                align: AlignItems::Center
            ) {
                Text (
                    "LOG LAB",
                    font_size: 10,
                    text_color: Color::rgb(179, 198, 221)
                )
                Text (
                    "LIVE",
                    font_size: badge_size,
                    text_color: Color::rgb(102, 233, 186)
                )
            }
            Text (
                "{}",
                id: "total",
                font_size: 26,
                text_color: Color::rgb(248, 251, 255),
                capacity: 12,
                ${ state.value() }
            )
            Row (width: Dimension::FULL, gap: 4) {
                Button (
                    "+1",
                    id: "step",
                    width: 55,
                    height: 25,
                    normal_color: Color::rgb(45, 92, 195),
                    text_color: Color::rgb(255, 255, 255),
                    font_size: 12,
                    border_radius: 6
                ) on Tap { state.step(); }
                Button (
                    "+5",
                    id: "jump",
                    width: 55,
                    height: 25,
                    normal_color: Color::rgb(255, 191, 96),
                    text_color: Color::rgb(46, 28, 4),
                    font_size: 12,
                    border_radius: 6
                ) on Tap { state.jump(); }
            }
            Row (width: Dimension::FULL, gap: 4) {
                Button (
                    "Burst",
                    id: "burst",
                    width: 55,
                    height: 25,
                    normal_color: Color::rgb(43, 55, 74),
                    text_color: Color::rgb(234, 240, 250),
                    font_size: 11,
                    border_radius: 6
                ) on Tap { state.burst(); }
                Button (
                    "Reset",
                    id: "reset",
                    width: 55,
                    height: 25,
                    normal_color: Color::rgb(43, 55, 74),
                    text_color: Color::rgb(234, 240, 250),
                    font_size: 11,
                    border_radius: 6
                ) on Tap { state.reset(); }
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
