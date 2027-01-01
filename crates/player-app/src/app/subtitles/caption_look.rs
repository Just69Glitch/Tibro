//! The look of one subtitle, as the lists and sliders of its panel offer it.
use super::*;

/// The first one stands for the font of the file. Windows has all the others.
pub(super) const FONTS: [&str; 14] = [
    "",
    "Arial",
    "Calibri",
    "Cambria",
    "Comic Sans MS",
    "Consolas",
    "Courier New",
    "Georgia",
    "Impact",
    "Segoe UI",
    "Tahoma",
    "Times New Roman",
    "Trebuchet MS",
    "Verdana",
];
pub(in crate::app) const COLORS: [[u8; 4]; 6] = [
    [255, 255, 255, 255],
    [255, 230, 64, 255],
    [90, 235, 255, 255],
    [0, 255, 0, 255],
    [255, 128, 0, 255],
    [0, 0, 0, 255],
];
/// None, black, half see-through black, white.
const BOXES: [Option<[u8; 4]>; 4] = [
    None,
    Some([0, 0, 0, 255]),
    Some([0, 0, 0, 128]),
    Some([255, 255, 255, 255]),
];
/// As in the file, then rows of the picture from below: middle, left, right.
const PLACES: [Option<u8>; 8] = [
    None,
    Some(2),
    Some(5),
    Some(8),
    Some(1),
    Some(3),
    Some(7),
    Some(9),
];

pub(in crate::app) fn font(index: i32) -> Option<String> {
    let name = usize::try_from(index).ok().and_then(|i| FONTS.get(i));
    name.filter(|name| !name.is_empty())
        .map(|name| (*name).to_owned())
}
/// -1 for one that is not in the list.
pub(in crate::app) fn font_index(font: Option<&str>) -> i32 {
    place_in(&FONTS, &font.unwrap_or(""))
}
fn place_in<T: PartialEq>(list: &[T], value: &T) -> i32 {
    list.iter()
        .position(|v| v == value)
        .map_or(-1, |place| place as i32)
}
fn color_index(color: [u8; 4]) -> i32 {
    match place_in(&COLORS, &color) {
        -1 => interface::color_index(color),
        place => place,
    }
}
pub(in crate::app) fn change(
    style: &mut player_subtitles::SubtitleStyle,
    part: CaptionPart,
    value: f32,
) {
    let at = value as usize;
    let length = |most: f32| Some(value.clamp(0.0, most) as u32);
    match part {
        CaptionPart::Font => style.font_family = font(value as i32),
        CaptionPart::OutlineColor => {
            style.outline_color = COLORS.get(at).copied().or(style.outline_color)
        }
        CaptionPart::Box => {
            style.background = BOXES.get(at).copied().flatten();
            // Room around the letters. It stays the outline without a box.
            style.background_size = style
                .background
                .map(|_| style.outline.unwrap_or(0.0).max(2.0));
        }
        CaptionPart::Place => style.alignment = PLACES.get(at).copied().flatten(),
        CaptionPart::Height => style.margin_vertical = length(1000.0),
        CaptionPart::Sides => {
            style.margin_left = length(1000.0);
            style.margin_right = style.margin_left;
        }
    }
}
pub(in crate::app) fn show(window: &PlayerWindow, style: &player_subtitles::SubtitleStyle) {
    window.set_subtitle_size(style.font_size.unwrap_or(24.0) as f32);
    window.set_subtitle_outline(style.outline.unwrap_or(1.0) as f32);
    window.set_subtitle_font(font_index(style.font_family.as_deref()));
    window.set_subtitle_color(color_index(style.color.unwrap_or([255; 4])));
    window.set_subtitle_outline_color(color_index(style.outline_color.unwrap_or([0, 0, 0, 255])));
    window.set_subtitle_box(place_in(&BOXES, &style.background));
    window.set_subtitle_place(place_in(&PLACES, &style.alignment));
    window.set_subtitle_height(style.margin_vertical.unwrap_or(24) as f32);
    window.set_subtitle_sides(style.margin_left.unwrap_or(20) as f32);
}
