use mirui::info;
use mirui::prelude::*;
use mirui::ui::widgets::ParagraphStyle;

const INK: Color = Color::rgb(15, 24, 36);
const PAPER: Color = Color::rgb(226, 236, 249);
const MINT: Color = Color::rgb(97, 234, 187);
const GOLD: Color = Color::rgb(255, 198, 108);
const TRACK: Color = Color::rgb(49, 65, 84);

const ACTION: StylePreset = style! {
    grow: 1,
    height: Dimension::FULL,
    padding: 0,
    border_radius: 7,
    text_color: ThemedColor::Raw(INK),
};

const CONTROL: StylePreset = style! {
    width: Dimension::FULL,
    grow: 1,
    max_height: 28,
};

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

    pub fn lower(&self) -> i32 {
        if self.high { 30 } else { 10 }
    }

    pub fn upper(&self) -> i32 {
        self.lower() + if self.tight { 2 } else { 10 }
    }

    pub fn tab_count(&self) -> u8 {
        if self.tight {
            2
        } else if self.high {
            7
        } else {
            4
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

#[compose]
fn range_slider(m: model!(RangeLab)) -> Entity {
    ui! {
        Column (grow: 1, justify: JustifyContent::Center, gap: 3) {
            Text (
                "{} to {}",
                text_color: PAPER,
                visible: @parent.height { parent.height >= 28 },
                capacity: 12,
                ${ m.lower() },
                ${ m.upper() }
            )
            Slider (
                style: CONTROL,
                value: $if m.high() { 33 } else { 18 },
                max: ${ m.upper() },
                min: ${ m.lower() },
                track_color: TRACK,
                fill_color: MINT,
                thumb_color: PAPER
            ) on ValueChanged(|ev| {
                info!(target : "slider", "{} -> {}", ev.old.to_int(), ev.new.to_int());
            })
        }
    }
}

#[compose]
fn tab_picker(m: model!(RangeLab)) -> Entity {
    ui! {
        Column (grow: 1, justify: JustifyContent::Center, gap: 3) {
            Text (
                "{} tabs",
                text_color: PAPER,
                visible: @parent.height { parent.height >= 28 },
                capacity: 10,
                ${ m.tab_count() }
            )
            TabBar (
                style: CONTROL,
                bg_color: TRACK,
                selected: $if m.high() { 6u8 } else { 2u8 },
                count: ${ m.tab_count() },
                indicator_color: GOLD,
                indicator_height: 3
            ) {
                walk ${ 0..m.tab_count() } with i {
                    Text (
                        "{}",
                        grow: 1,
                        height: Dimension::FULL,
                        paragraph: ParagraphStyle::label(),
                        text_color: PAPER,
                        i + 1
                    )
                }
            } on SelectionChanged(|ev| {
                info!(target : "tab", "{} -> {}", ev.old, ev.new);
            })
        }
    }
}

fn column_gap(width: Fixed) -> Fixed {
    (width / 20).clamp(5.into(), 14.into())
}

fn panel_padding(edge: Fixed) -> Padding {
    // At 240 px the controls fit inside the round watch face.
    let margin = ((edge - Fixed::from_int(96)) / 4).clamp(4.into(), 36.into());
    Padding::all(margin)
}

#[compose(export)]
pub fn panel(m: model!(RangeLab)) -> Entity {
    ui! {
        Column (
            frame: Dimension::FULL,
            align: AlignItems::Center,
            justify: JustifyContent::Center,
            bg_color: INK
        ) {
            Column (
                frame: Dimension::FULL,
                max_width: 520,
                max_height: @parent.width { (parent.width * 3 / 2).clamp(128.into(), 288.into()) },
                padding: @(parent.width, parent.height) { panel_padding(parent.width.min(parent.height)) },
                font_size: @(parent.width, parent.height) { (3 + parent.width.min(parent.height).to_int() / 15).clamp(8, 18) as u16 },
                row_gap: @parent.height { (parent.height / 22).min(12.into()) }
            ) {
                View (
                    width: Dimension::FULL,
                    grow: 1,
                    align: AlignItems::Stretch,
                    column_gap: @parent.width { column_gap(parent.width) },
                    row_gap: 6,
                    direction: @(parent.width, parent.height) {
                        if parent.width >= 176 && (parent.height < 96 || parent.width >= parent.height * 2) {
                            FlexDirection::Row
                        } else {
                            FlexDirection::Column
                        }
                    }
                ) {
                    range_slider (m)
                    tab_picker (m)
                }
                Row (
                    width: Dimension::FULL,
                    column_gap: @parent.width { column_gap(parent.width) },
                    height: @(parent.width, parent.height) { (parent.width.min(parent.height) / 5).clamp(16.into(), 40.into()) }
                ) {
                    Button (
                        "Swap",
                        style: ACTION,
                        normal_color: MINT
                    ) on Tap { m.swap(); }
                    Button (
                        "Limit",
                        style: ACTION,
                        normal_color: GOLD
                    ) on Tap { m.clip(); }
                }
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
