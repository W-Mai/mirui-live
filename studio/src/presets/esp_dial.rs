use mirui::prelude::*;
use mirui::ui::widgets::{Button, Text};

#[model(export)]
pub struct DialState {
    #[observe]
    pub temp: i32,
    #[observe]
    pub eco: bool,
}

#[model]
impl DialState {
    pub fn new() -> Self {
        Self {
            temp: 22,
            eco: false,
        }
    }

    pub fn warmer(&mut self) {
        self.temp = (self.temp + 1).min(30);
    }

    pub fn cooler(&mut self) {
        self.temp = (self.temp - 1).max(16);
    }

    pub fn toggle_eco(&mut self) {
        self.eco = !self.eco;
    }
}

#[compose(export)]
pub fn dial_card(state: model!(DialState)) -> Entity {
    let smooth_t = animated!(SMOOTH, state.temp());
    ui! {
        Column (
            id: "dial_root",
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 8,
            gap: 6,
            justify: JustifyContent::SpaceBetween,
            bg_color: ColorToken::Surface
        ) {
            Row (
                id: "dial_top",
                width: Dimension::FULL,
                justify: JustifyContent::SpaceBetween,
                align: AlignItems::Center
            ) {
                Text (
                    "CLIMATE",
                    id: "dial_title",
                    font_size: 9,
                    text_color: ColorToken::OnSurfaceVariant
                )
                View (
                    id: "eco_pill",
                    padding: Padding::hv(5, 2),
                    border_radius: ${ if state.eco() { 8 } else { 4 } },
                    bg_color: ${ if state.eco() { ColorToken::Success } else { ColorToken::Primary } },
                    animate: (bg_color = SNAPPY, border_radius = SMOOTH)
                ) {
                    Text (
                        "{}",
                        id: "eco_txt",
                        font_size: 8,
                        capacity: 6,
                        text_color: ColorToken::OnPrimary,
                        ${ if state.eco() { "ECO" } else { "HEAT" } }
                    )
                }
            }
            Column (
                id: "temp_stage",
                width: Dimension::FULL,
                padding: Padding::hv(8, 8),
                border_radius: 10,
                align: AlignItems::Center,
                bg_color: ColorToken::SurfaceVariant
            ) {
                Text (
                    "{}C",
                    id: "temp_val",
                    font_size: 28,
                    capacity: 8,
                    text_color: ColorToken::OnSurface,
                    smooth_t.get()
                )
                Text (
                    "Target",
                    id: "temp_sub",
                    font_size: 9,
                    text_color: ColorToken::OnSurfaceVariant
                )
            }
            Row (id: "dial_btns", width: Dimension::FULL, gap: 4) {
                Button (id: "btn_cold", grow: 1, height: 24, "-") on Tap { state.cooler(); }
                Button (id: "btn_hot", grow: 1, height: 24, "+") on Tap { state.warmer(); }
                Button (id: "btn_eco", grow: 1, height: 24, "Eco") on Tap { state.toggle_eco(); }
            }
        }
    }
}

#[preview(name = "Dial · Dark", size = (128, 128), theme = "dark")]
#[preview(name = "Dial · Light", size = (128, 128), theme = "light")]
pub fn dial_preview(state: model!(DialState)) -> Entity {
    ui! {
        dial_card (state)
    }
}
