use mirui::info;
use mirui::prelude::*;
use mirui::ui::widgets::{Button, Slider, TabBar, Text};

const INK: Color = Color::rgb(15, 24, 36);
const PAPER: Color = Color::rgb(226, 236, 249);
const MINT: Color = Color::rgb(97, 234, 187);
const GOLD: Color = Color::rgb(255, 198, 108);

#[model(export)]
pub struct RangeLab {
    #[observe]
    pub high: bool,
    #[observe]
    pub tight: bool,
}

#[model]
impl RangeLab {
    pub fn new() -> Self {
        Self {
            high: false,
            tight: false,
        }
    }

    pub fn swap(&mut self) {
        self.high = !self.high;
        info!(target: "range", "high = {}", self.high);
    }

    pub fn clip(&mut self) {
        self.tight = !self.tight;
        info!(target: "range", "limited = {}", self.tight);
    }
}

#[compose(export)]
pub fn panel(m: model!(RangeLab)) -> Entity {
    ui! {
        Column (
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 7,
            justify: JustifyContent::SpaceBetween,
            bg_color: INK
        ) {
            Text (
                "{} to {}",
                font_size: 12,
                text_color: PAPER,
                capacity: 12,
                ${ if m.high() { 30 } else { 10 } },
                ${
                    if m.high() {
                        if m.tight() { 32 } else { 40 }
                    } else {
                        if m.tight() { 12 } else { 20 }
                    }
                }
            )
            Slider (
                width: 114,
                height: 14,
                value: $if m.high() { 33 } else { 18 },
                max: $if m.high() {
                    if m.tight() { 32 } else { 40 }
                } else {
                    if m.tight() { 12 } else { 20 }
                },
                min: $if m.high() { 30 } else { 10 },
                track_color: Color::rgb(49, 65, 84),
                fill_color: MINT,
                thumb_color: PAPER
            ) on ValueChanged(|ev| {
                info!(target : "slider", "{} -> {}", ev.old.to_int(), ev.new.to_int());
            })
            Text (
                "{} tabs",
                font_size: 11,
                text_color: PAPER,
                capacity: 10,
                ${ if m.tight() { 2 } else { if m.high() { 7 } else { 4 } } }
            )
            TabBar (
                width: 114,
                height: 18,
                bg_color: Color::rgb(49, 65, 84),
                selected: $if m.high() { 6u8 } else { 2u8 },
                count: $if m.tight() { 2u8 } else { if m.high() { 7u8 } else { 4u8 } },
                indicator_color: GOLD,
                indicator_height: 6
            ) on SelectionChanged(|ev| {
                info!(target : "tab", "{} -> {}", ev.old, ev.new);
            })
            Row (width: 114, height: 27, justify: JustifyContent::SpaceBetween) {
                Button (
                    "Swap",
                    width: 54,
                    height: 27,
                    font_size: 11,
                    border_radius: 6,
                    normal_color: MINT,
                    text_color: INK
                ) on Tap { m.swap(); }
                Button (
                    "Limit",
                    width: 54,
                    height: 27,
                    font_size: 11,
                    border_radius: 6,
                    normal_color: GOLD,
                    text_color: INK
                ) on Tap { m.clip(); }
            }
        }
    }
}

#[preview(name = "Range Lab", size = (128, 128), theme = "dark")]
pub fn preview(m: model!(RangeLab)) -> Entity {
    ui! {
        panel (m)
    }
}
