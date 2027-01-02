//! Everything about the open film, in its own window: what the file says about itself, how it
//! plays right now, and what is prepared for it.
use super::interface::Place;
use super::playlist_window::{owned_by, to_front};
use super::*;
use crate::telemetry::VideoRateSnapshot;
use crate::words::{self, key, say};
use crate::{FilmFact, FilmWindow};
use player_engine::contracts::ClockMode;
use player_engine::playlist_inspection::details::{AudioFields, DetailedInspection, VideoFields};
use player_engine::session::TrackId;
use player_thumbnails::client::CurrentMediaUsage;
use slint::winit_030::WinitWindowAccessor;
use std::path::Path;
use std::sync::{atomic::AtomicBool, mpsc};

/// In logical pixels.
const SIZE: (f64, f64) = (560.0, 720.0);

const OPEN_GRACE: Duration = Duration::from_millis(140);

/// Reads the file once, away from the window.
#[derive(Default)]
struct Reading {
    path: PathBuf,
    cancelled: Arc<AtomicBool>,
    coming: Option<mpsc::Receiver<Option<DetailedInspection>>>,
    found: Option<DetailedInspection>,
}
impl Reading {
    fn of(path: &Path) -> Self {
        let (send, coming) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (file, stop) = (path.to_owned(), cancelled.clone());
        std::thread::spawn(move || {
            use player_engine::playlist_inspection::inspect_details;
            let _ = send.send(inspect_details(&file, stop).ok());
        });
        Self {
            path: path.to_owned(),
            cancelled,
            coming: Some(coming),
            found: None,
        }
    }
    fn look(&mut self) {
        if let Some(coming) = &self.coming {
            match coming.try_recv() {
                Ok(found) => (self.found, self.coming) = (found, None),
                Err(mpsc::TryRecvError::Disconnected) => self.coming = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}
impl Drop for Reading {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

pub(in crate::app) struct Film {
    player: slint::Weak<PlayerWindow>,
    window: RefCell<Option<FilmWindow>>,
    shown: Cell<bool>,
    opening: Cell<Option<Instant>>,
    session: Cell<Option<SessionId>>,
    acting: Cell<bool>,
    reading: RefCell<Reading>,
    decoder: Decoder,
    told: Cell<Option<Instant>>,
}
impl Film {
    pub fn install(player: &PlayerWindow) -> Rc<Self> {
        let film = Rc::new(Self {
            player: player.as_weak(),
            window: RefCell::default(),
            shown: Cell::default(),
            opening: Cell::default(),
            session: Cell::default(),
            acting: Cell::default(),
            reading: RefCell::default(),
            decoder: RefCell::default(),
            told: Cell::default(),
        });
        let own = film.clone();
        player.on_film_details_requested(move || {
            // A window made while Slint tells what has changed ends the player.
            let own = own.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Err(error) = own.show() {
                    eprintln!("The window with the details: {error}");
                }
            });
        });
        film
    }
    fn show(self: &Rc<Self>) -> Result<(), slint::PlatformError> {
        let Some(player) = self.player.upgrade() else {
            return Ok(());
        };
        if self.window.borrow().is_none() {
            owned_by(&player);
            let window = self.create()?;
            *self.window.borrow_mut() = Some(window);
        }
        self.told.set(None);
        let window = self.window.borrow();
        let window = window.as_ref().expect("created above");
        if !self.shown.replace(true) {
            let place = player.window().with_winit_window(|n| Place::over(n, SIZE));
            if let Some(place) = place.flatten() {
                place.put(window.window());
            }
            self.opening.set(Some(Instant::now()));
        } else if self.opening.get().is_none() {
            to_front(window.window());
        }
        Ok(())
    }
    fn create(self: &Rc<Self>) -> Result<FilmWindow, slint::PlatformError> {
        let window = FilmWindow::new()?;
        interface::dress(&window);
        let own = Rc::downgrade(self);
        let close = move || {
            // Not from inside an event of the window that goes.
            let own = own.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(own) = own.upgrade() {
                    own.hide();
                }
            });
        };
        window.on_dismiss(close.clone());
        window.window().on_close_requested(move || {
            close();
            slint::CloseRequestResponse::KeepWindowShown
        });
        let weak = window.as_weak();
        window.on_drag(move || {
            if let Some(window) = weak.upgrade() {
                window.window().with_winit_window(|n| n.drag_window());
            }
        });
        let own = Rc::downgrade(self);
        window.on_perform(move |session, forget| {
            if let Some(own) = own.upgrade()
                && own.shown.get()
                && let Some(player) = own.player.upgrade()
            {
                own.acting.set(true);
                own.told.set(None);
                player.invoke_film_action_requested(session, forget);
            }
        });
        let player = self.player.clone();
        window.on_stop(move || {
            if let Some(player) = player.upgrade() {
                player.invoke_derived_cache_cancel_requested();
            }
        });
        Ok(window)
    }
    fn hide(&self) {
        if self.shown.replace(false)
            && let Some(window) = self.window.borrow().as_ref()
        {
            self.opening.set(None);
            if self.reading.borrow().found.is_none() {
                *self.reading.borrow_mut() = Reading::default();
            }
            window.invoke_reset_view();
            let _ = window.hide();
        }
    }
    /// Poll only the outstanding channel between the normal half-second playback updates.
    pub fn follow(self: &Rc<Self>, player: &PlayerWindow, state: &State, rate: &VideoRateSnapshot) {
        if state.shutdown {
            self.hide();
        }
        if !self.shown.get() {
            return;
        }
        let path = state.target.as_ref().map(|t| t.path());
        let session = state.active.as_ref().map(|a| a.session);
        let mut reading = self.reading.borrow_mut();
        let changed = self.session.replace(session) != session
            || path.map_or(!reading.path.as_os_str().is_empty(), |p| p != reading.path);
        if changed {
            *reading = path.map(Reading::of).unwrap_or_default();
            self.told.set(None);
            self.acting.set(false);
        }
        let waiting = reading.coming.is_some();
        reading.look();
        let pending = reading.coming.is_some();
        if pending
            && self
                .opening
                .get()
                .is_some_and(|start| start.elapsed() < OPEN_GRACE)
        {
            return;
        }
        let Some(window) = self
            .window
            .borrow()
            .as_ref()
            .map(ComponentHandle::clone_strong)
        else {
            return;
        };
        let active = state
            .processing_active()
            .filter(|_| !pending && path.is_some());
        let enabled = active.is_some() && player.get_derived_cache_controls_enabled();
        if window.get_actions_enabled() != enabled {
            window.set_actions_enabled(enabled);
        }
        if !changed
            && waiting == pending
            && self
                .told
                .get()
                .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
        {
            return;
        }
        self.told.set(Some(Instant::now()));
        if changed || self.opening.get().is_some() {
            window.invoke_reset_view();
        }
        let mut facts = Facts::default();
        if let Some(path) = path {
            facts.inspection(path, &reading, &state.audio, &state.layers);
            if !pending && state.ready() {
                playback(&mut facts, state, rate, &self.decoder);
                prepared(&mut facts, state);
            }
        }
        window.set_light(player.get_light());
        words::tell(&window);
        let look = window.global::<crate::Look>();
        look.set_glass(player.get_glass() && player.get_transparency());
        look.set_reduced_motion(player.get_reduced_motion());
        let all = facts.text();
        window.set_facts(interface::show_rows(window.get_facts(), facts.rows, |_| {}));
        window.set_all(all.into());
        window.set_file_name(
            path.and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
                .into(),
        );
        window.set_session(
            active
                .map(|(id, _)| id.0.to_string())
                .unwrap_or_default()
                .into(),
        );
        window.set_playing(!state.paused());
        let own_action = self.acting.get()
            && active.is_some()
            && state
                .derived_clear_ui
                .latest
                .is_none_or(|(_, scope)| scope == 3);
        window.set_status(if own_action {
            player.get_derived_cache_status()
        } else {
            Default::default()
        });
        window.set_can_stop(own_action && player.get_derived_cache_cancel_enabled());
        if self.opening.take().is_some() {
            // Window creation and display stay outside the player tick's State borrow.
            let own = Rc::downgrade(self);
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(own) = own.upgrade()
                    && own.shown.get()
                {
                    if let Err(error) = window.show() {
                        own.hide();
                        eprintln!("The window with the details: {error}");
                    } else {
                        to_front(window.window());
                    }
                }
            });
        }
    }
}
/// The film whose decoder was looked up, and the name of the decoder.
type Decoder = RefCell<Option<(SessionId, String)>>;

fn playback(facts: &mut Facts, state: &State, rate: &VideoRateSnapshot, decoder: &Decoder) {
    let Some(active) = state.active.as_ref().filter(|a| !a.closing) else {
        return;
    };
    let timeline = state.snapshot.as_ref().and_then(|s| s.timeline.as_ref());
    facts.head(key::FILM_PLAYBACK, None);
    if let Some(at) = timeline {
        facts.add(key::PLAYER_POSITION, clock(at.position));
        facts.add(key::COMMON_SPEED, format!("{}×", at.rate));
        let clock = match at.clock_mode {
            ClockMode::AudioOutput => key::SETTINGS_SOUND_SOUND_OUTPUT,
            ClockMode::SystemFallback => key::FILM_CLOCK_OF_WINDOWS,
            ClockMode::ControlledCapture => "",
        };
        facts.word(key::FILM_IN_TIME_WITH, clock);
    }
    let mut decoder = decoder.borrow_mut();
    if decoder.as_ref().is_none_or(|(of, _)| *of != active.session) {
        *decoder = decoder_name(active.sink.upcast_ref()).map(|name| (active.session, name));
    }
    if let Some((_, name)) = &*decoder {
        facts.add(key::FILM_VIDEO_DECODER, name.as_str());
    }
    let card = state.renderer_label.contains("GPU");
    facts.word(
        key::FILM_DRAWN_BY,
        if card {
            key::FILM_GRAPHICS_CARD
        } else {
            key::FILM_PROCESSOR
        },
    );
    if let Some(clip) = state.video_hud_stats(Some(active.session)) {
        if !rate.paused && !rate.warming_up {
            facts.add(key::FILM_FRAME_RATE_NOW, format!("{:.0} fps", rate.fps));
        }
        let sink = native_sink_stats(&active.sink);
        let dropped = sink.queue_drops.unwrap_or(0) + sink.base_sink_drops.unwrap_or(0);
        let left_out = dropped + clip.ui_skipped_frames;
        facts.add(key::FILM_DROPPED_FRAMES, left_out.to_string());
    }
}

/// Of the program that plays the film, like "Direct3D12 H.264 Decoder".
fn decoder_name(sink: &gstreamer::Element) -> Option<String> {
    let mut top = sink.clone().upcast::<gstreamer::Object>();
    while let Some(parent) = top.parent() {
        top = parent;
    }
    let film = top.downcast::<gstreamer::Bin>().ok()?;
    let mut parts = film.iterate_recurse();
    while let Ok(Some(part)) = parts.next() {
        let Some(factory) = part.factory() else {
            continue;
        };
        let kind = factory.klass();
        if kind.contains("Decoder") && kind.contains("Video") {
            return factory.metadata("long-name").map(Into::into);
        }
    }
    None
}

fn prepared(facts: &mut Facts, state: &State) {
    let Some(((_, source), files)) = state.processing_active().zip(state.thumbnails.as_ref())
    else {
        return;
    };
    let CurrentMediaUsage::Indexed(usage) = files.current_media_usage(source) else {
        return;
    };
    facts.head(key::FILM_PREPARED_FOR_FILM, None);
    facts.add(
        key::FILM_CACHE_TOTAL,
        playlist_frontend::size_text(usage.totals.actual_bytes),
    );
    facts.add(
        key::FILM_CACHE_READY,
        format!("{} / {}", usage.totals.ready, usage.totals.entries),
    );
    if usage.totals.staging > 0 {
        facts.add(key::FILM_CACHE_BUILDING, usage.totals.staging.to_string());
    }
    if usage.incomplete {
        facts.word(key::COMMON_DETAILS, key::FILM_CACHE_PARTIAL);
    }
    for part in &usage.categories {
        let name = match part.category {
            player_cache::Category::Preparation => key::FILM_PREPARED_SOUND_AND_SUBTITLES,
            player_cache::Category::Thumbnail => key::SETTINGS_PREVIEWS_PREVIEW_PICTURES,
            player_cache::Category::Font => key::MESSAGES_STORAGE_FONTS,
        };
        if part.entries == 0 {
            facts.word(name, key::FILM_NONE_YET);
        } else {
            let size = playlist_frontend::size_text(part.actual_bytes);
            facts.add(name, format!("{} · {size}", part.entries));
        }
    }
}

#[derive(Default)]
struct Facts {
    rows: Vec<FilmFact>,
}
impl Facts {
    fn head(&mut self, text: &str, number: Option<usize>) {
        let number = number.map_or_else(String::new, |n| format!(" {n}"));
        self.rows.push(FilmFact {
            head: (say(text) + &number).into(),
            ..Default::default()
        });
    }
    /// Only what is known.
    fn add(&mut self, name: &str, value: impl Into<String>) {
        let value = value.into();
        if !value.is_empty() {
            self.rows.push(FilmFact {
                name: say(name).into(),
                value: value.into(),
                ..Default::default()
            });
        }
    }
    /// The value is a word of the player and not of the file.
    fn word(&mut self, name: &str, value: &str) {
        self.add(name, say(value));
    }
    fn text(&self) -> String {
        let line = |row: &FilmFact| match row.head.as_str() {
            "" => format!("{}: {}\r\n", row.name, row.value),
            head => format!("\r\n{head}\r\n"),
        };
        let all: String = self.rows.iter().map(line).collect();
        all.trim().to_owned()
    }
    fn path(&mut self, path: &Path) {
        let name = path.file_name().unwrap_or_default();
        self.add(key::MARKS_NAME, name.to_string_lossy());
        if let Some(folder) = path.parent() {
            self.add(key::FILM_FOLDER, folder.display().to_string());
        }
    }
    fn inspection(
        &mut self,
        path: &Path,
        reading: &Reading,
        audio: &[TrackControl],
        layers: &[SubtitleLayer],
    ) {
        if let Some(found) = &reading.found {
            self.file(path, found, audio, layers);
        } else {
            self.head(key::FILM_FILE, None);
            self.path(path);
            if reading.coming.is_some() {
                self.add(key::FILM_READING_THE_FILE, "…");
            } else {
                self.add(key::COMMON_DETAILS, say(key::FILM_READ_FAILED));
            }
        }
    }
    fn file(
        &mut self,
        path: &Path,
        found: &DetailedInspection,
        audio: &[TrackControl],
        layers: &[SubtitleLayer],
    ) {
        let info = &found.technical.inspection.info;
        let more = found.details.as_ref();
        self.head(key::FILM_FILE, None);
        self.path(path);
        let bytes = found.technical.inspection.source.byte_len;
        self.add(key::COMMON_SIZE, playlist_frontend::size_text(bytes));
        if let Some(kind) = more.and_then(|m| m.container.as_ref()) {
            self.add(key::FILM_CONTAINER, kind.description.as_str());
        }
        if let Some(length) = info.duration {
            self.add(key::FILM_LENGTH, clock(length));
        }
        let rate = more.and_then(|m| m.estimated_file_bitrate_bps);
        self.add(
            key::FILM_OVERALL_BIT_RATE,
            rate.map_or_else(String::new, bit_rate),
        );
        for (kind, head) in [
            (TrackKind::Video, key::FILM_VIDEO),
            (TrackKind::Audio, key::FILM_AUDIO),
        ] {
            let tracks = || info.tracks.iter().filter(|t| t.kind == kind);
            let many = tracks().count() > 1;
            for (index, track) in tracks().enumerate() {
                self.head(head, many.then_some(index + 1));
                self.add(key::FILM_TITLE, track.title.clone().unwrap_or_default());
                self.add(key::COMMON_LANGUAGE, language(track));
                self.add(key::FILM_CODEC, track.codec.as_str());
                let same = |id: &TrackId| *id == track.id;
                let stream = more.and_then(|m| m.streams.iter().find(|s| same(&s.track_id)));
                if let Some(stream) = stream {
                    let profile = [&stream.profile, &stream.level];
                    let profile: Vec<_> = profile.into_iter().flatten().cloned().collect();
                    self.add(key::FILM_PROFILE_AND_LEVEL, profile.join(" · "));
                    let rate = stream
                        .tagged_bitrate_bps
                        .or(stream.tagged_nominal_bitrate_bps);
                    // Without a tag GStreamer guesses the one of a picture from the first seconds,
                    // which can be far off. The overall one is right.
                    let rate = rate
                        .filter(|rate| *rate > 0 && kind == TrackKind::Audio)
                        .map(u64::from);
                    self.add(key::FILM_BIT_RATE, rate.map_or_else(String::new, bit_rate));
                }
                let video = found.technical.video.iter().find(|v| same(&v.track_id));
                if let Some(video) = video {
                    if let Some((w, h)) = video.dimensions {
                        self.add(key::FILM_RESOLUTION, format!("{w} × {h}"));
                        self.add(key::FILM_FRAME_SHAPE, frame_shape(w, h));
                    }
                    if let Some(fps) = video.nominal_fps.and_then(playlist_frontend::fps) {
                        self.add(key::FILM_FRAME_RATE, format!("{fps} fps"));
                        if let Some((num, den)) =
                            video.nominal_fps.filter(|(num, den)| *num > 0 && *den > 0)
                        {
                            self.add(
                                key::FILM_FRAME_TIME,
                                format!("{:.2} ms", 1000.0 * f64::from(den) / f64::from(num)),
                            );
                        }
                    }
                }
                if let Some(video) = stream.and_then(|s| s.video.as_ref()) {
                    self.colours(video);
                }
                if let Some(sound) = stream.and_then(|s| s.audio.as_ref()) {
                    self.sound(sound);
                }
                let heard = |t: &&TrackControl| t.descriptor.source_index == track.source_index;
                if kind == TrackKind::Audio
                    && let Some(control) = audio.iter().find(heard)
                {
                    self.word(
                        key::FILM_TURNED_ON,
                        if control.enabled {
                            key::FILM_YES
                        } else {
                            key::AUDIO_NO
                        },
                    );
                }
            }
        }
        if !layers.is_empty() {
            self.head(key::COMMON_SUBTITLES, None);
        }
        for (index, layer) in layers.iter().enumerate() {
            let (mut name, mut kind) = track_names::subtitle(layer, Some(path));
            if layer.settings.enabled {
                kind = format!("{kind} · {}", say(key::WORDS_ON));
            }
            if name.is_empty() {
                name = (index + 1).to_string();
            }
            self.add(&name, kind);
        }
    }
    fn colours(&mut self, video: &VideoFields) {
        self.add(
            key::FILM_PIXEL_FORMAT,
            video.raw_pixel_format.clone().unwrap_or_default(),
        );
        if let Some(bits) = video.luma_depth_bits {
            self.add(key::FILM_BIT_DEPTH, bits.to_string());
        }
        self.add(
            key::FILM_CHROMA,
            video.chroma_format.clone().unwrap_or_default(),
        );
        // Without a name it is a row of numbers like "0:3:0:0", which mostly means unknown.
        let named = video.colorimetry.clone().filter(|c| !c.contains(':'));
        let colours = named.unwrap_or_default();
        let range = if colours.ends_with("-pq") {
            " · HDR (PQ)"
        } else if colours.ends_with("-hlg") {
            " · HDR (HLG)"
        } else {
            ""
        };
        self.add(key::FILM_COLOUR_SPACE, colours + range);
    }
    fn sound(&mut self, audio: &AudioFields) {
        let channels = match audio.channels {
            None => String::new(),
            Some(1) => say(key::FILM_MONO),
            Some(2) => say(key::FILM_STEREO),
            Some(6) => "5.1".into(),
            Some(8) => "7.1".into(),
            Some(n) => n.to_string(),
        };
        self.add(key::FILM_CHANNELS, channels);
        if let Some(rate) = audio.sample_rate_hz {
            self.add(
                key::FILM_SAMPLE_RATE,
                format!("{} kHz", f64::from(rate) / 1000.0),
            );
        }
        if let Some(bits) = audio.depth_bits {
            self.add(key::FILM_SAMPLE_DEPTH, bits.to_string());
        }
    }
}
/// Ratio of the encoded frame dimensions. Non-square pixels may change the display ratio.
fn frame_shape(w: u32, h: u32) -> String {
    if w == 0 || h == 0 {
        return String::new();
    }
    let (mut a, mut b) = (w, h);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    format!("{}:{}", w / a, h / a)
}
fn language(track: &TrackDescriptor) -> String {
    // "und" says that nobody knows it.
    let code = track.language.as_deref().filter(|code| *code != "und");
    let code = code.unwrap_or_default();
    track_names::language(code).unwrap_or_else(|| code.to_owned())
}
fn clock(at: Duration) -> String {
    let (hours, rest) = (at.as_secs() / 3600, at.as_secs() % 3600);
    let (minutes, seconds) = (rest / 60, rest % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}
fn bit_rate(bits: u64) -> String {
    let kilo = bits as f64 / 1000.0;
    if kilo >= 1000.0 {
        format!("{:.1} Mbit/s", kilo / 1000.0)
    } else {
        format!("{kilo:.0} kbit/s")
    }
}
