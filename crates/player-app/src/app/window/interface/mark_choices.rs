//! Which colours and shapes the player offers for marks. Marks that have another one keep it.
use super::*;
use crate::words::key;
use player_state::{MARK_ICONS, USUAL_MARK_COLORS};

/// As many as the panel shows in three lines.
const MOST_COLORS: usize = 36;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MarkChoices {
    pub(super) colors: Vec<[u8; 3]>,
    /// Every shape in its order, and whether it is offered.
    pub(super) shapes: Vec<(u8, bool)>,
}
impl Default for MarkChoices {
    fn default() -> Self {
        Self {
            colors: USUAL_MARK_COLORS.to_vec(),
            shapes: (0..MARK_ICONS).map(|shape| (shape, true)).collect(),
        }
    }
}
impl MarkChoices {
    pub(super) fn read(value: &Value) -> Self {
        let usual = Self::default();
        let colors = value["colors"].as_array().into_iter().flatten();
        let colors = colors.filter_map(|c| color(c.as_str()?).map(|[r, g, b, _]| [r, g, b]));
        let colors: Vec<_> = colors.take(MOST_COLORS).collect();
        let mut shapes: Vec<(u8, bool)> = Vec::new();
        for row in value["shapes"].as_array().into_iter().flatten() {
            let shape = row[0].as_u64().and_then(|shape| u8::try_from(shape).ok());
            if let Some(shape) = shape.filter(|shape| *shape < MARK_ICONS)
                && !shapes.iter().any(|(known, _)| *known == shape)
            {
                shapes.push((shape, row[1] != false));
            }
        }
        // Those that came with a newer version.
        let missing = (0..MARK_ICONS).filter(|n| !shapes.iter().any(|(known, _)| known == n));
        let missing: Vec<_> = missing.map(|shape| (shape, true)).collect();
        shapes.extend(missing);
        if !shapes.iter().any(|(_, shown)| *shown) {
            shapes = usual.shapes;
        }
        Self {
            colors: if colors.is_empty() {
                usual.colors
            } else {
                colors
            },
            shapes,
        }
    }
    pub(super) fn write(&self) -> Value {
        let colors = self.colors.iter();
        let colors: Vec<_> = colors
            .map(|[r, g, b]| color_text([*r, *g, *b, 255]))
            .collect();
        json!({"colors": colors, "shapes": self.shapes})
    }
    fn offered(&self) -> Vec<u8> {
        let shown = self.shapes.iter().filter(|(_, shown)| *shown);
        shown.map(|(shape, _)| *shape).collect()
    }
    fn edit_color(&mut self, what: &str, at: usize, paint: [u8; 3]) {
        match what {
            "add" if self.colors.len() < MOST_COLORS => self.colors.push(paint),
            "set" if at < self.colors.len() => self.colors[at] = paint,
            // One has to be left.
            "delete" if at < self.colors.len() && self.colors.len() > 1 => {
                self.colors.remove(at);
            }
            _ => {}
        }
    }
    /// Shows or hides one. The last one stays.
    fn switch_shape(&mut self, at: usize) {
        let others = (self.shapes.iter().enumerate()).any(|(n, (_, shown))| n != at && *shown);
        if let Some((_, shown)) = self.shapes.get_mut(at) {
            *shown = !*shown || !others;
        }
    }
    fn show(&self, window: &PlayerWindow, state: &RefCell<State>) {
        let colors = self.colors.iter().copied().map(paint).collect();
        window.set_mark_colors(show_rows(window.get_mark_colors(), colors, |_| ()));
        let shapes = self.shapes.iter().map(|(icon, shown)| MarkShape {
            icon: i32::from(*icon),
            shown: *shown,
        });
        window.set_mark_shapes(show_rows(
            window.get_mark_shapes(),
            shapes.collect(),
            |_| (),
        ));
        let icons = self.offered().into_iter().map(i32::from).collect();
        window.set_mark_icons(show_rows(window.get_mark_icons(), icons, |_| ()));
        let mut state = state.borrow_mut();
        (state.marks).choices(self.colors.clone(), self.offered());
    }
}
fn put<T>(list: &mut Vec<T>, from: usize, to: usize) {
    if from.max(to) < list.len() {
        let one = list.remove(from);
        list.insert(to, one);
    }
}
pub(in crate::app) fn paint([r, g, b]: [u8; 3]) -> slint::Color {
    slint::Color::from_rgb_u8(r, g, b)
}
/// For a tip, and for those who hear the colours.
pub(super) fn color_name(color: slint::Color) -> &'static str {
    let hsva = color.to_hsva();
    match (hsva.hue, hsva.saturation, hsva.value) {
        (_, _, value) if value < 0.15 => key::COLORS_BLACK,
        (_, strength, value) if strength < 0.15 && value > 0.9 => key::COLORS_WHITE,
        (_, strength, _) if strength < 0.15 => key::COLORS_GREY,
        (hue, ..) => match hue {
            15.0..38.0 => key::COLORS_ORANGE,
            38.0..50.0 => key::COLORS_GOLD,
            50.0..68.0 => key::COLORS_YELLOW,
            68.0..95.0 => key::COLORS_LIME,
            95.0..160.0 => key::COLORS_GREEN,
            160.0..190.0 => key::COLORS_TURQUOISE,
            190.0..215.0 => key::COLORS_LIGHT_BLUE,
            215.0..250.0 => key::COLORS_BLUE,
            250.0..295.0 => key::COLORS_VIOLET,
            295.0..345.0 => key::COLORS_PINK,
            _ => key::COLORS_RED,
        },
    }
}

pub(super) fn install(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    interface: &Rc<Interface>,
    save: impl Fn(&Interface) + Clone + 'static,
) {
    interface.look.borrow().marks.show(window, state);
    let change = {
        let (weak, own, told) = (window.as_weak(), interface.clone(), state.clone());
        move |edit: &dyn Fn(&mut MarkChoices)| {
            let Some(window) = weak.upgrade() else { return };
            edit(&mut own.look.borrow_mut().marks);
            own.look.borrow().marks.show(&window, &told);
            save(&own);
        }
    };
    let edit = change.clone();
    window.on_mark_color_choice_requested(move |what, at, color| {
        let (at, color) = (at as usize, [color.red(), color.green(), color.blue()]);
        edit(&|marks| marks.edit_color(&what, at, color));
    });
    let edit = change.clone();
    window.on_mark_shape_choice_requested(move |at| {
        edit(&|marks| marks.switch_shape(at as usize));
    });
    let edit = change.clone();
    window.on_mark_order_requested(move |colors, from, to| {
        let (from, to) = (from as usize, to as usize);
        edit(&|marks| match colors {
            true => put(&mut marks.colors, from, to),
            false => put(&mut marks.shapes, from, to),
        });
    });
    window.on_mark_choices_reset_requested(move || change(&|marks| *marks = Default::default()));
}
