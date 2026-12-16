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

#[compose(export)]
pub fn hud_card(state: model!(HudState)) -> Entity {
    ui! {
        Column (
            id: "hud_root",
            width: Dimension::FULL,
            height: Dimension::FULL,
            padding: 8,
            gap: 6,
            justify: JustifyContent::SpaceBetween,
            bg_color: ColorToken::Surface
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
                    font_size: 10,
                    text_color: ColorToken::OnSurfaceVariant
                )
                View (
                    id: "mode_badge",
                    padding: Padding::hv(5, 2),
                    border_radius: 4,
                    bg_color: ${ if state.sport() { ColorToken::Primary } else { ColorToken::Success } }
                ) {
                    Text (
                        "{}",
                        id: "mode_txt",
                        font_size: 8,
                        capacity: 8,
                        text_color: ColorToken::OnPrimary,
                        ${ if state.sport() { "SPORT" } else { "ECO" } }
                    )
                }
            }
            Column (id: "readout_box", gap: 3) {
                Row (align: AlignItems::Center, gap: 4) {
                    Text (
                        "{}",
                        id: "rpm_val",
                        font_size: 24,
                        capacity: 8,
                        text_color: ${ if state.rpm() >= 6400 { ColorToken::Error } else { ColorToken::OnSurface } },
                        ${ state.rpm() }
                    )
                    Text (
                        "RPM",
                        id: "rpm_unit",
                        font_size: 9,
                        text_color: ColorToken::OnSurfaceVariant
                    )
                }
                Row (id: "rpm_bar", width: Dimension::FULL, height: 10, gap: 2) {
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
            Row (id: "controls", width: Dimension::FULL, gap: 4) {
                Button (id: "btn_dec", grow: 1, height: 24, "-") on Tap { state.rev_down(); }
                Button (id: "btn_inc", grow: 1, height: 24, "+") on Tap { state.rev_up(); }
                Button (id: "btn_mode", grow: 1, height: 24, "M") on Tap { state.toggle_mode(); }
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
