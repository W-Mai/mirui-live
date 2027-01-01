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
pub fn dial_card(state: model!(DialState)) -> Entity {
    let smooth_t = animated!(SMOOTH, state.temp());
    ui! {
        Column (
            frame: Dimension::FULL,
            align: AlignItems::Center,
            justify: JustifyContent::Center,
            bg_color: ColorToken::Surface
        ) {
            Column (
                id: "dial_root",
                frame: Dimension::FULL,
                max_width: @parent.height { (parent.height * 2).clamp(160.into(), 480.into()) },
                max_height: @parent.width { (parent.width * 3 / 2).clamp(112.into(), 352.into()) },
                padding: @(parent.width, parent.height) { panel_padding(parent.width.min(parent.height)) },
                font_size: @(parent.width, parent.height) { (5 + parent.width.min(parent.height).to_int() / 24).clamp(8, 16) as u16 },
                row_gap: @parent.height { (parent.height / 24).clamp(2.into(), 10.into()) }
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
                        visible: @parent.width { parent.width >= 88 },
                        text_color: ColorToken::OnSurfaceVariant
                    )
                    View (
                        id: "eco_pill",
                        padding: Padding::hv(4, 1),
                        border_radius: ${ if state.eco() { 8 } else { 4 } },
                        bg_color: ${ if state.eco() { ColorToken::Success } else { ColorToken::Primary } },
                        animate: (bg_color = SNAPPY, border_radius = SMOOTH)
                    ) {
                        Text (
                            "{}",
                            id: "eco_txt",
                            capacity: 6,
                            text_color: ColorToken::OnPrimary,
                            ${ if state.eco() { "ECO" } else { "HEAT" } }
                        )
                    }
                }
                Column (
                    id: "temp_stage",
                    width: Dimension::FULL,
                    grow: 1,
                    justify: JustifyContent::Center,
                    border_radius: 10,
                    align: AlignItems::Center,
                    bg_color: ColorToken::SurfaceVariant
                ) {
                    Text (
                        "{}C",
                        id: "temp_val",
                        font_size: @(parent.width, parent.height) { (parent.width.min(parent.height).to_int() / 2).clamp(12, 64) as u16 },
                        capacity: 8,
                        text_color: ColorToken::OnSurface,
                        smooth_t.get()
                    )
                    Text (
                        "Target",
                        id: "temp_sub",
                        visible: @parent.height { parent.height >= 48 },
                        text_color: ColorToken::OnSurfaceVariant
                    )
                }
                Row (
                    id: "dial_btns",
                    width: Dimension::FULL,
                    height: @(parent.width, parent.height) { (parent.width.min(parent.height) / 5).clamp(16.into(), 42.into()) },
                    gap: 4
                ) {
                    Button (id: "btn_cold", style: ACTION, "-") on Tap { state.cooler(); }
                    Button (id: "btn_hot", style: ACTION, "+") on Tap { state.warmer(); }
                    Button (id: "btn_eco", style: ACTION, "Eco") on Tap { state.toggle_eco(); }
                }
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
