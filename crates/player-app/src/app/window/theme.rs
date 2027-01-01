//! Colours of the interface from a file, `theme.json` beside the settings. Both parts and every
//! colour in them can be left out:
//! `{"version":1,"dark":{"accent":"#e2b866","base":"#12161d"},"light":{"accent":"#8a5f0c"}}`
use super::*;
use crate::generated_ui::Colors;

/// Read once at the start, then the same for every window.
#[derive(Clone, Debug, Default, PartialEq)]
struct Theme {
    /// Accent and base, first dark, then light.
    parts: [[Option<[u8; 3]>; 2]; 2],
}
static THEME: std::sync::OnceLock<Theme> = std::sync::OnceLock::new();

impl Theme {
    /// What cannot be read stays as it is.
    fn read(text: &str) -> Self {
        let value: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        if value["version"] != 1 {
            return Self::default();
        }
        let color = |value: &serde_json::Value| {
            let [r, g, b, _] = interface::color(value.as_str()?)?;
            Some([r, g, b])
        };
        let parts = ["dark", "light"];
        let parts = parts.map(|part| ["accent", "base"].map(|name| color(&value[part][name])));
        Self { parts }
    }
}
/// Black or white, whatever can be read on the colour.
fn on([r, g, b]: [u8; 3]) -> slint::Color {
    let light = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
    match light > 140_000 {
        true => slint::Color::from_rgb_u8(0x1a, 0x14, 0x08),
        false => slint::Color::from_rgb_u8(255, 255, 255),
    }
}
pub(super) fn load(directory: &std::path::Path) {
    let file = std::fs::File::open(directory.join("theme.json"));
    let mut text = String::new();
    if let Ok(file) = file {
        // More than a theme needs is none.
        let _ = std::io::Read::read_to_string(&mut std::io::Read::take(file, 16384), &mut text);
    }
    let _ = THEME.set(Theme::read(&text));
}
pub(super) fn put(look: &crate::Look<'_>) {
    let Some(theme) = THEME.get() else {
        return;
    };
    let mix = |mut now: Colors, [accent, base]: [Option<[u8; 3]>; 2]| {
        let shown = |[r, g, b]: [u8; 3]| slint::Color::from_rgb_u8(r, g, b);
        if let Some(accent) = accent {
            now.accent = shown(accent);
            now.accent_ink = on(accent);
        }
        now.base = base.map_or(now.base, shown);
        now
    };
    look.set_dark_colors(mix(look.get_dark_colors(), theme.parts[0]));
    look.set_light_colors(mix(look.get_light_colors(), theme.parts[1]));
}
