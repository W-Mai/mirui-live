use mirui::prelude::*;
use mirui::ui::widgets::{Button, Text};

#[model(export)]
pub struct HudState {
    #[observe]
    pub rpm: i32,
    #[observe]
    pub sport: bool,
}

#[model]
impl HudState {
    pub fn new() -> Self {
        Self {
            rpm: 4800,
            sport: true,
        }
    }

    pub fn rev_up(&mut self) {
        self.rpm = (self.rpm + 800).min(8000);
    }

    pub fn rev_down(&mut self) {
        self.rpm = (self.rpm - 800).max(800);
    }

    pub fn toggle_mode(&mut self) {
        self.sport = !self.sport;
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
pub fn hud_card(state: model!(HudState)) -> Entity {
    ui! {
        Column (
            frame: Dimension::FULL,
            align: AlignItems::Center,
            justify: JustifyContent::Center,
            bg_color: ColorToken::Surface
        ) {
            Column (
                id: "hud_root",
                frame: Dimension::FULL,
                max_width: @parent.height { (parent.height * 2).clamp(160.into(), 480.into()) },
                max_height: @parent.width { (parent.width * 3 / 2).clamp(112.into(), 352.into()) },
                padding: @(parent.width, parent.height) { panel_padding(parent.width.min(parent.height)) },
                font_size: @(parent.width, parent.height) { (5 + parent.width.min(parent.height).to_int() / 24).clamp(8, 16) as u16 },
                row_gap: @parent.height { (parent.height / 24).clamp(2.into(), 10.into()) }
            ) {
                Row (
                    id: "hud_header",
                    width: Dimension::FULL,
                    justify: JustifyContent::SpaceBetween,
                    align: AlignItems::Center
                ) {
                    Text (
                        "MIRUI HUD",
                        id: "title",
                        visible: @parent.width { parent.width >= 96 },
                        text_color: ColorToken::OnSurfaceVariant
                    )
                    View (
                        id: "mode_badge",
                        padding: Padding::hv(4, 1),
                        border_radius: 4,
                        bg_color: ${ if state.sport() { ColorToken::Primary } else { ColorToken::Success } }
                    ) {
                        Text (
                            "{}",
                            id: "mode_txt",
                            capacity: 8,
                            text_color: ColorToken::OnPrimary,
                            ${ if state.sport() { "SPORT" } else { "ECO" } }
                        )
                    }
                }
                Column (
                    id: "readout_box",
                    width: Dimension::FULL,
                    grow: 1,
                    justify: JustifyContent::Center,
                    gap: 2
                ) {
                    Row (align: AlignItems::Center, gap: 4) {
                        Text (
                            "{}",
                            id: "rpm_val",
                            font_size: @(id(readout_box).width, id(readout_box).height) { (readout_box.height / 2).min(readout_box.width / 4).to_int().clamp(10, 56) as u16 },
                            capacity: 8,
                            text_color: ${ if state.rpm() >= 6400 { ColorToken::Error } else { ColorToken::OnSurface } },
                            ${ state.rpm() }
                        )
                        Text (
                            "RPM",
                            id: "rpm_unit",
                            visible: @id(readout_box).width { readout_box.width >= 78 },
                            text_color: ColorToken::OnSurfaceVariant
                        )
                    }
                    Row (
                        id: "rpm_bar",
                        width: Dimension::FULL,
                        height: @parent.height { (parent.height / 6).clamp(4.into(), 18.into()) },
                        gap: 2
                    ) {
                        View (
                            id: "seg_1",
                            grow: 1,
                            height: Dimension::FULL,
                            border_radius: 2,
                            bg_color: ${ if state.rpm() >= 1000 { ColorToken::Primary } else { ColorToken::SurfaceVariant } }
                        )
                        View (
                            id: "seg_2",
                            grow: 1,
                            height: Dimension::FULL,
                            border_radius: 2,
                            bg_color: ${ if state.rpm() >= 2500 { ColorToken::Primary } else { ColorToken::SurfaceVariant } }
                        )
                        View (
                            id: "seg_3",
                            grow: 1,
                            height: Dimension::FULL,
                            border_radius: 2,
                            bg_color: ${ if state.rpm() >= 4000 { ColorToken::Primary } else { ColorToken::SurfaceVariant } }
                        )
                        View (
                            id: "seg_4",
                            grow: 1,
                            height: Dimension::FULL,
                            border_radius: 2,
                            bg_color: ${ if state.rpm() >= 5500 { ColorToken::Success } else { ColorToken::SurfaceVariant } }
                        )
                        View (
                            id: "seg_5",
                            grow: 1,
                            height: Dimension::FULL,
                            border_radius: 2,
                            bg_color: ${ if state.rpm() >= 7000 { ColorToken::Error } else { ColorToken::SurfaceVariant } }
                        )
                    }
                }
                Row (
                    id: "controls",
                    width: Dimension::FULL,
                    height: @(parent.width, parent.height) { (parent.width.min(parent.height) / 5).clamp(16.into(), 42.into()) },
                    gap: 4
                ) {
                    Button (id: "btn_dec", style: ACTION, "-") on Tap { state.rev_down(); }
                    Button (id: "btn_inc", style: ACTION, "+") on Tap { state.rev_up(); }
                    Button (id: "btn_mode", style: ACTION, "M") on Tap { state.toggle_mode(); }
                }
            }
        }
    }
}

#[preview(name = "Dark · 128×128", size = (128, 128), theme = "dark")]
#[preview(name = "Light · 128×128", size = (128, 128), theme = "light")]
pub fn hud_preview(state: model!(HudState)) -> Entity {
    ui! {
        hud_card (state)
    }
}
