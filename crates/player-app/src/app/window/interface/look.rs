//! How the player looks and what it remembers about it.
use super::*;

/// Kept in a small file of its own beside the player's state.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Look {
    /// The place in `words::LANGUAGES`, or nothing for the language of Windows.
    pub language: Option<usize>,
    pub(super) controls_hide: bool,
    /// In seconds.
    pub(super) controls_hide_after: i32,
    /// Esc also leaves full screen.
    pub(super) escape: bool,
    pub(super) reduced_motion: bool,
    pub(super) transparency: bool,
    /// Place in `THEMES`.
    pub(super) theme: usize,
    /// Place in `PICTURES`.
    pub(super) picture: usize,
    pub(super) playlist_loop: bool,
    /// The bar of the player stands for the title bar of Windows.
    pub(super) one_bar: bool,
    pub(super) updates: bool,
    pub(super) update_interval: usize,
    /// Also versions that are still being tried.
    pub(super) beta: bool,
    /// What the player offers for marks.
    pub(super) marks: MarkChoices,
    /// Id and name, so that an output that is not connected can still be shown.
    pub(super) sound_output: Option<(String, String)>,
    /// Without one, subtitles look the way their file says.
    pub subtitles: Option<SubtitleLook>,
    /// For old subtitle files, see `external_subtitles::ALPHABETS`. 0 recognizes it.
    pub(super) alphabet: usize,
    /// Prepared files go when they are old or take too much room.
    pub(super) tidy: bool,
    pub(super) age: usize,
    pub(super) place: Option<Place>,
    /// Of the playlist in its own window.
    pub playlist: Option<Place>,
    /// The list opens in its own window.
    pub playlist_apart: bool,
    /// Of the settings.
    pub settings: Option<Place>,
}

/// How all subtitles look unless a film has its own settings. Sizes are for 360 lines.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SubtitleLook {
    pub font: Option<String>,
    pub size: f64,
    pub color: [u8; 4],
    pub outline: f64,
    pub outline_color: [u8; 4],
    pub background: Option<[u8; 4]>,
    /// Room between the letters and the end of the box.
    pub background_size: f64,
    pub height: f64,
}

impl Default for SubtitleLook {
    fn default() -> Self {
        Self {
            font: None,
            size: 24.0,
            color: [255; 4],
            outline: 1.5,
            outline_color: [0, 0, 0, 255],
            background: None,
            background_size: 2.0,
            height: 24.0,
        }
    }
}

pub(crate) fn color(text: &str) -> Option<[u8; 4]> {
    let digits = text.strip_prefix('#')?;
    let number = u32::from_str_radix(digits, 16).ok()?;
    let [r, g, b, a] = match digits.len() {
        6 => (number << 8 | 255).to_be_bytes(),
        8 => number.to_be_bytes(),
        _ => return None,
    };
    Some([r, g, b, a])
}

pub(super) fn color_text([r, g, b, a]: [u8; 4]) -> String {
    let cover = if a == 255 {
        String::new()
    } else {
        format!("{a:02x}")
    };
    format!("#{r:02x}{g:02x}{b:02x}{cover}")
}

pub(super) fn shown_color([r, g, b, _]: [u8; 4]) -> slint::Color {
    slint::Color::from_rgb_u8(r, g, b)
}

pub(super) fn chosen_color(color: slint::Color) -> [u8; 4] {
    [color.red(), color.green(), color.blue(), 255]
}

pub(crate) fn color_index(color: [u8; 4]) -> i32 {
    let text = color_text(color);
    COLORS
        .iter()
        .position(|c| *c == text)
        .map_or(-1, |i| i as i32)
}

impl SubtitleLook {
    pub(super) fn read(value: &Value) -> Option<Self> {
        value.as_object()?;
        let usual = Self::default();
        let number = |name: &str, usual: f64, most: f64| {
            value[name].as_f64().map_or(usual, |n| n.clamp(0.0, most))
        };
        let paint = |name: &str| value[name].as_str().and_then(color);
        let font = value["font"].as_str();
        let outline = number("outline", usual.outline, 32.0);
        Some(Self {
            font: font
                .filter(|name| caption_look::font_index(Some(name)) > 0)
                .map(Into::into),
            size: number("size", usual.size, 200.0).max(4.0),
            color: paint("color").unwrap_or(usual.color),
            outline,
            outline_color: paint("outline_color").unwrap_or(usual.outline_color),
            background: paint("background"),
            // Before it had its own size, the box was as large as the outline.
            background_size: number("background_size", outline.max(usual.background_size), 100.0),
            height: number("height", usual.height, 1000.0),
        })
    }
    pub(super) fn write(&self) -> Value {
        json!({
            "font": self.font,
            "size": self.size,
            "color": color_text(self.color),
            "outline": self.outline,
            "outline_color": color_text(self.outline_color),
            "background": self.background.map(color_text),
            "background_size": self.background_size,
            "height": self.height,
        })
    }
    pub(super) fn style(&self) -> player_subtitles::SubtitleStyle {
        player_subtitles::SubtitleStyle {
            font_family: self.font.clone(),
            font_size: Some(self.size),
            color: Some(self.color),
            outline: Some(self.outline),
            outline_color: Some(self.outline_color),
            background: self.background,
            background_size: Some(self.background_size),
            margin_vertical: Some(self.height as u32),
            ..Default::default()
        }
    }
}

pub(super) fn show_subtitles(window: &PlayerWindow, look: Option<&SubtitleLook>) {
    let usual = SubtitleLook::default();
    let shown = look.unwrap_or(&usual);
    window.set_all_subtitles(look.is_some());
    window.set_all_subtitles_font(caption_look::font_index(shown.font.as_deref()));
    window.set_all_subtitles_size(shown.size as f32);
    window.set_all_subtitles_color(shown_color(shown.color));
    window.set_all_subtitles_outline(shown.outline as f32);
    window.set_all_subtitles_outline_color(shown_color(shown.outline_color));
    window.set_all_subtitles_box(shown.background.is_some());
    if let Some(paint) = shown.background {
        window.set_all_subtitles_box_color(shown_color(paint));
        window.set_all_subtitles_box_cover((f32::from(paint[3]) / 2.55).round());
    }
    window.set_all_subtitles_box_size(shown.background_size as f32);
    window.set_all_subtitles_height(shown.height as f32);
    let style = look.map(SubtitleLook::style).unwrap_or_default();
    player_engine::subtitle_layers::set_general_look(style);
}

pub(super) fn asked_subtitles(window: &PlayerWindow) -> Option<SubtitleLook> {
    let [r, g, b, _] = chosen_color(window.get_all_subtitles_box_color());
    let cover = (window.get_all_subtitles_box_cover() * 2.55).round() as u8;
    window.get_all_subtitles().then(|| SubtitleLook {
        font: caption_look::font(window.get_all_subtitles_font()),
        size: f64::from(window.get_all_subtitles_size()),
        color: chosen_color(window.get_all_subtitles_color()),
        outline: f64::from(window.get_all_subtitles_outline()),
        outline_color: chosen_color(window.get_all_subtitles_outline_color()),
        background: (window.get_all_subtitles_box()).then_some([r, g, b, cover]),
        background_size: f64::from(window.get_all_subtitles_box_size()),
        height: f64::from(window.get_all_subtitles_height()),
    })
}

impl Default for Look {
    fn default() -> Self {
        Self {
            language: None,
            controls_hide: true,
            controls_hide_after: 3,
            escape: true,
            reduced_motion: false,
            transparency: true,
            theme: 0,
            picture: 0,
            playlist_loop: false,
            one_bar: true,
            updates: true,
            update_interval: crate::updates::DEFAULT_INTERVAL,
            // Whoever has one of them wants the next one.
            beta: crate::updates::Version::own().is_beta(),
            marks: MarkChoices::default(),
            sound_output: None,
            subtitles: None,
            alphabet: 0,
            tidy: true,
            age: 4,
            place: None,
            playlist: None,
            playlist_apart: false,
            settings: None,
        }
    }
}

pub(super) fn contains_words(text: &str, search: &str) -> bool {
    let text = text.to_lowercase();
    (search.to_lowercase().split_whitespace()).all(|word| text.contains(word))
}

impl Look {
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        let part = file.with_extension("json.part");
        std::fs::write(&part, self.write())?;
        std::fs::rename(part, file)
    }
    pub fn read(text: &str) -> Self {
        let value: Value = serde_json::from_str(text).unwrap_or_default();
        let usual = Self::default();
        let flag = |name: &str, usual| value[name].as_bool().unwrap_or(usual);
        let part = |name: &str| {
            let text = value["sound_output"][name].as_str()?;
            (!text.is_empty() && text.len() <= 1024).then(|| text.to_owned())
        };
        Self {
            language: value["language"].as_str().and_then(crate::words::known),
            controls_hide: flag("controls_hide", usual.controls_hide),
            controls_hide_after: (value["controls_hide_after"].as_i64())
                .map_or(usual.controls_hide_after, |seconds| {
                    seconds.clamp(1, 30) as i32
                }),
            escape: flag("escape_leaves_full_screen", usual.escape),
            reduced_motion: flag("reduced_motion", usual.reduced_motion),
            transparency: flag("transparency", usual.transparency),
            theme: (THEMES.iter())
                .position(|name| value["theme"] == *name)
                .unwrap_or(usual.theme),
            picture: (PICTURES.iter())
                .position(|name| value["picture"] == *name)
                .unwrap_or(usual.picture),
            // Older builds had one choice for the list and the film.
            playlist_loop: flag("playlist_loop", value["repeat"] == "list"),
            one_bar: flag("own_title_bar", usual.one_bar),
            updates: flag("look_for_updates", usual.updates),
            update_interval: crate::updates::INTERVALS
                .iter()
                .position(|minutes| value["update_interval_minutes"] == *minutes)
                .unwrap_or(usual.update_interval),
            beta: flag("beta_updates", usual.beta),
            marks: MarkChoices::read(&value["marks"]),
            sound_output: part("id").zip(part("name")),
            subtitles: SubtitleLook::read(&value["subtitles"]),
            alphabet: (ALPHABETS.iter())
                .position(|name| value["subtitle_alphabet"] == *name)
                .map_or(0, |index| index + 1),
            tidy: flag("tidy", usual.tidy),
            // Older builds had one switch for both.
            age: (AGES.iter())
                .position(|days| value["delete_after_days"] == *days)
                .unwrap_or(if value["tidy"] == false { 0 } else { usual.age }),
            place: Place::read(&value["window"]),
            playlist: Place::read(&value["playlist_window"]),
            playlist_apart: flag("playlist_apart", usual.playlist_apart),
            settings: Place::read(&value["settings_window"]),
        }
    }
    pub(super) fn write(&self) -> String {
        let output = (self.sound_output.as_ref()).map(|(id, name)| json!({"id": id, "name": name}));
        json!({
            "language": self.language.map_or("system", |place| crate::words::LANGUAGES[place].0),
            "controls_hide": self.controls_hide,
            "controls_hide_after": self.controls_hide_after,
            "escape_leaves_full_screen": self.escape,
            "reduced_motion": self.reduced_motion,
            "transparency": self.transparency,
            "theme": THEMES[self.theme],
            "picture": PICTURES[self.picture],
            "playlist_loop": self.playlist_loop,
            // Under "one_bar" older builds saved "off" although nobody had chosen it.
            "own_title_bar": self.one_bar,
            "look_for_updates": self.updates,
            "update_interval_minutes": crate::updates::INTERVALS[self.update_interval],
            "beta_updates": self.beta,
            "marks": self.marks.write(),
            "sound_output": output,
            "subtitles": self.subtitles.as_ref().map(SubtitleLook::write),
            "subtitle_alphabet": self.alphabet.checked_sub(1).and_then(|index| ALPHABETS.get(index)),
            "tidy": self.tidy,
            "delete_after_days": AGES[self.age],
            "window": self.place.as_ref().map(Place::write),
            "playlist_window": self.playlist.as_ref().map(Place::write),
            "playlist_apart": self.playlist_apart,
            "settings_window": self.settings.as_ref().map(Place::write),
        })
        .to_string()
    }
}
