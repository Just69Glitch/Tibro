//! The loop of the window: opening, one turn after another, closing.
use super::*;
use crate::words::key;
use std::{io::Write as _, path::Path};

pub(in crate::app) fn close_after_loop(state: &mut State) -> Result<(), &'static str> {
    if !state.shutdown {
        state.replace(true);
    }
    if let Some(bridge) = &mut state.thumbnails {
        bridge.close();
    }
    if let Some(playlist) = state.playlist.as_mut() {
        playlist.close();
    }
    // A Slint/surface error may end the event loop after playback began. The
    // native owner still owns its serialized Close; retain it through real Closed.
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.active.is_some()
        || !state.storage_settled()
        || !state.thumbnails_exited()
        || !state.playlist_exited()
        || !state.endpoint_shutdown_finished()
    {
        state.read_snapshot();
        state.poll_storage();
        state.playlist_poll();
        state.step_auto_cleanup(Instant::now());
        if state.active.is_none()
            && state.storage_settled()
            && state.thumbnails_exited()
            && state.playlist_exited()
            && state.endpoint_shutdown_finished()
        {
            break;
        }
        if Instant::now() >= deadline {
            if !state.endpoint_shutdown_finished() {
                return Err("final-picture lookup did not exit during bounded cleanup");
            }
            if !state.playlist_exited() {
                return Err(
                    "playlist metadata owner did not reach actual exit during bounded cleanup",
                );
            }
            if !state.thumbnails_exited() {
                return Err("thumbnail owner did not reach actual Exited during bounded cleanup");
            }
            return Err("native Close or saved-state flush timed out during bounded cleanup");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if state.save_failed {
        return Err("applied state could not be submitted for durable saving");
    }
    // Exited may follow the last coordinator poll. Consume the exact owned
    // outcome after that boundary before reporting a successful shutdown.
    state.step_auto_cleanup(Instant::now());
    if !state.auto_cleanup_close_ok() {
        return Err("automatic cache cleanup or its settings did not finish cleanly");
    }
    if let Some(worker) = &state.storage {
        let captured = worker.status_with_subtitle_selection();
        let status = captured.playback;
        if !status.closed
            || state
                .storage_close
                .is_none_or(|ticket| status.flushed_ticket != ticket)
            || status.error.is_some()
        {
            return Err("saved-state storage did not acknowledge a successful drain and flush");
        }
        // Closed can become visible after the last poll; drain its final exact
        // producer result before reporting successful coordinator cleanup.
        if let Some(loaded) = &captured.loaded_subtitle {
            state.accept_loaded_with_subtitle_selection(loaded);
        }
    }

    Ok(())
}

/// How often the window looks after the player. Input does not wait for it.
pub(super) const CONTROL_POLL: Duration = Duration::from_millis(60);

/// `again` stays set while a failed renderer is a reason to start again: until the window
/// runs, and after that only if the failure closed it. Then it holds the open file.
pub(in crate::app) fn run(
    drawing: Drawing,
    again: &mut Option<Option<player_state::OpenTarget>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Selection errors must precede GStreamer initialization or any media open.
    let frame_pool = crate::native_frame::NativeFramePool::new(drawing.frames);
    let mode = drawing.renderer;
    let upload_mode = drawing.upload;
    let upload = crate::gpu_upload::GpuUpload::new_with_pool(upload_mode, frame_pool.clone());
    let (profiler, timing_file) = profiling(upload_mode)?;
    let (state_directory, item) = crate::state_mapping::configuration(
        std::env::var_os("TIBRO_STATE_DIR"),
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("TIBRO_PLAYLIST_ITEM_ID"),
    )?;
    let interface_directory = state_directory.clone();
    let (films, args) = several_films(std::env::args_os().skip(1).collect());
    let Startup { target, seconds } = startup(args, item)?;
    let observer = RendererObserver::with_upload(mode, upload.clone());
    // The film opens at the same time as the graphics card and the window.
    let selection = mode.start();
    gstreamer::init()?;
    let session = reserve_session_id();
    let delivery = LatestFrame::new_keyed_profiled_with_pool(
        PresentationKey {
            session: session.0,
            transition: 0,
        },
        profiler.clone(),
        frame_pool.clone(),
    );
    // Reject unusable timing destinations before acquiring scratch or starting workers.
    let reporter =
        ProfileReporter::start_stdout_with_request_timing(profiler.clone(), timing_file)?;
    let _ = std::thread::Builder::new()
        .name("tibro-old-scratch".into())
        .spawn(|| remove_abandoned(&std::env::temp_dir()));
    let (scratch, in_use) = private_scratch(&std::env::temp_dir())?;
    let presented = delivery.clone();
    let state = Rc::new(RefCell::new(State::new_profiled(
        target,
        scratch.clone(),
        delivery,
        profiler.clone(),
    )));
    start_workers(
        &mut state.borrow_mut(),
        upload_mode,
        state_directory,
        scratch.clone(),
    );
    state.borrow_mut().enable_playlist_persistence();
    open_early(&state);
    let window = match renderer_window(selection, &observer) {
        Ok(made) => made,
        Err(error) => {
            // Nothing of the film was visible yet; it closes like at any other end.
            close_after_loop(&mut state.borrow_mut())?;
            let _ = remove_scratch(&scratch, in_use);
            return Err(error.into());
        }
    };
    window.set_source_controls_visible(true);
    let presenter = Presenter::attach_keyed_with_upload(&window, presented, upload.clone())?;
    let shortcut_input = shortcut_frontend::Input::default();
    let input_context = shortcut_input.clone();
    window.on_shortcut_context_changed(move || input_context.borrow_mut().context_transition());
    let dropped = interface::Dropped::default();
    dropped.give(films, false);
    let pending = shortcut_frontend::Pending::default();
    let keys = window_keys(&window, &state, &shortcut_input, &pending);
    let taken_mouse = Rc::new(Cell::new(false));
    let minimize_monitor =
        watch_native_window(&window, keys.clone(), dropped.clone(), taken_mouse.clone());

    let renderer_failed = Rc::new(Cell::new(false));
    let output_error = Rc::new(Cell::new(None));
    let normal_closed = Rc::new(Cell::new(false));
    let applying = Rc::new(Cell::new(false));
    let wires = Wires {
        window: &window,
        state: &state,
        input: &shortcut_input,
        applying: &applying,
        pending: &pending,
    };
    let (interface, apart, settings, film) =
        wires.connect(&dropped, keys, taken_mouse, &interface_directory);
    let weak = window.as_weak();
    let started = Instant::now();
    let timer = Rc::new(slint::Timer::default());
    pending.hurry_with(&timer);
    let mut poll = ControlPoll {
        dropped,
        apart,
        settings,
        film,
        pending: pending.clone(),
        shortcut_input: shortcut_input.clone(),
        minimize_monitor,
        observer: observer.clone(),
        started,
        renderer_failed: renderer_failed.clone(),
        output_error: output_error.clone(),
        seconds,
        presenter,
        awake: crate::awake::Awake::default(),
        applying,
        mode,
        transport_shown: Cell::new(None),
        cache_told: Cell::new(None),
        timer: Rc::downgrade(&timer),
        interface,
        quit_asked: None,
        upload: upload.clone(),
        slow_close_told: false,
        normal_closed: normal_closed.clone(),
    };
    let poll_state = state.clone();
    let poll_profiler = profiler.clone();
    timer.start(slint::TimerMode::Repeated, CONTROL_POLL, move || {
        let _poll = poll_profiler.guard(Span::UiControlPoll);
        poll_profiler.add(Counter::UiControlPolls, 1);
        let Some(window) = weak.upgrade() else {
            return;
        };
        poll.turn(&window, &poll_state);
    });
    let event_result = window
        .show()
        .and_then(|()| slint::run_event_loop_until_quit());
    timer.stop();
    upload.close();
    *again = (again.is_some() && (renderer_failed.get() || event_result.is_err()))
        .then(|| state.borrow().target.clone());
    if event_result.is_err() {
        observer.fail("Slint window/event loop failed");
    }
    let cleanup_result = close_after_loop(&mut state.borrow_mut());
    frame_pool.close();
    normal_closed.set(state.borrow().final_profile_ready());
    let proof_result = observer.finish();
    let report_result = reporter.stop();
    // The native owner has already released scan logs on a normal close.
    // Even a broken diagnostics pipe must not bypass non-recursive cleanup.
    if let Err(error) = remove_scratch(&scratch, in_use) {
        let _ = writeln!(std::io::stderr().lock(), "Private scratch cleanup: {error}");
    }
    Ending {
        observer: &observer,
        upload: &upload,
        profiler: &profiler,
        frame_pool: &frame_pool,
        output_error: &output_error,
        normally: normal_closed.get(),
        cleanup: cleanup_result,
        report: report_result,
        proof: proof_result,
        event: event_result,
    }
    .finish()
}

/// The profiler that the environment asks for, and the file for the times of requests.
fn profiling(
    upload_mode: crate::gpu_upload::GpuUploadMode,
) -> Result<(Profiler, Option<PathBuf>), Box<dyn std::error::Error>> {
    let enabled = parse_enable(std::env::var_os("TIBRO_PROFILE").as_deref())?;
    let native_trace =
        parse_native_trace(std::env::var_os("TIBRO_NATIVE_TRACE").as_deref(), enabled)?;
    let profiler = if native_trace {
        Profiler::enabled_with_native_video_trace()
    } else if enabled {
        Profiler::enabled()
    } else {
        Profiler::default()
    };
    let timing_file = std::env::var_os("TIBRO_REQUEST_TIMING_FILE").map(PathBuf::from);
    if timing_file
        .as_ref()
        .is_some_and(|p| p.as_os_str().is_empty())
        || (timing_file.is_some() && !enabled)
    {
        return Err(
            "TIBRO_REQUEST_TIMING_FILE requires TIBRO_PROFILE=1 and a fresh file path".into(),
        );
    }
    let profiler = if timing_file.is_some() {
        profiler.with_request_timing()
    } else {
        profiler
    };
    if upload_mode == crate::gpu_upload::GpuUploadMode::Texture
        && let Some(timing) = profiler.request_timing()
    {
        timing.texture();
    }
    Ok((profiler, timing_file))
}

/// Held open by the player that owns the folder; nobody else can open it meanwhile.
const IN_USE: &str = "in-use";
const SCRATCH: &str = "tibro-player-";
fn alone() -> std::fs::OpenOptions {
    let mut open = std::fs::OpenOptions::new();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut open, 0);
    open.write(true);
    open
}
fn remove_scratch(scratch: &Path, in_use: std::fs::File) -> std::io::Result<()> {
    drop(in_use);
    std::fs::remove_file(scratch.join(IN_USE))?;
    std::fs::remove_dir(scratch)
}
/// What players left that ended by a crash.
fn remove_abandoned(folder: &Path) {
    // Only Windows refuses the file of a player that still runs.
    if !cfg!(windows) {
        return;
    }
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with(SCRATCH)
            && entry.file_type().is_ok_and(|kind| kind.is_dir());
        if ours && alone().open(entry.path().join(IN_USE)).is_ok() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
fn private_scratch(folder: &Path) -> Result<(PathBuf, std::fs::File), Box<dyn std::error::Error>> {
    // Establish one private scratch owner before entering UI callbacks. Native
    // scan logs use create_new, remove only their own file, and sessions never overlap.
    let scratch = folder.join(format!(
        "{SCRATCH}{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir(&scratch)?;
    let in_use = alone().create_new(true).open(scratch.join(IN_USE))?;
    Ok((scratch, in_use))
}

/// Prepares the state and starts the owners of the playlist and of the saved state.
fn start_workers(
    state: &mut State,
    upload_mode: crate::gpu_upload::GpuUploadMode,
    state_directory: PathBuf,
    scratch: PathBuf,
) {
    state.enable_endpoint_presentation();
    state.graphics_card_pictures = upload_mode == crate::gpu_upload::GpuUploadMode::Texture;
    state.configure_player();
    match PlaylistRuntime::new() {
        Ok(playlist) => state.playlist = Some(playlist),
        Err(_) => state.playlist_error = Some(key::MESSAGES_PLAYLIST_WORKER_NOT_STARTED.into()),
    }
    let cache_startup = crate::thumbnail_configuration::startup_plan(
        std::env::var_os("TIBRO_CACHE_DIR"),
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("TIBRO_THUMBNAILS"),
        scratch,
        state.target.as_ref().map(|target| target.path().to_owned()),
    );
    match crate::state_worker::PersistenceWorker::spawn(state_directory) {
        Ok(worker) => {
            state.storage = Some(worker);
            // Register exactly once, before callbacks or ordinary initial
            // Open/manifest polling can enqueue work on this owner.
            match cache_startup {
                Ok(Some(plan)) => {
                    let _ = state.request_product_cache_startup(plan);
                }
                Ok(None) => {}
                Err(error) => state.note_cache_location_no_owner(error),
            }
        }
        Err(_) => state.note_storage_owner_start_failure(),
    }
}

/// Opens the film before there is a window, if the saved settings come in time.
fn open_early(state: &RefCell<State>) {
    // Saved settings arrive within milliseconds; if not, the control poll opens the film.
    for _ in 0..20 {
        let mut state = state.borrow_mut();
        state.poll_storage();
        state.start_pending();
        if state.active.is_some() || state.pending.is_none() {
            break;
        }
        drop(state);
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What the shortcuts make of the keys.
fn window_keys(
    window: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    input: &shortcut_frontend::Input,
    pending: &shortcut_frontend::Pending,
) -> playlist_window::Keys {
    let input_events = input.clone();
    let input_pending = pending.clone();
    let (keys_window, keys_state) = (window.as_weak(), Rc::downgrade(state));
    // For every window of the player, so the keys are the same in all of them.
    Rc::new(move |event, context| {
        use crate::shortcut_input::Admission;
        use slint::winit_030::EventResult;
        if let Some(state) = keys_state.upgrade() {
            state.borrow_mut().observe_processing_native_event(event);
        }
        let admission = input_events.borrow_mut().native_event(event, context);
        if let (Some(window), Some(state)) = (keys_window.upgrade(), keys_state.upgrade()) {
            shortcut_frontend::after_key_admission(&window, &mut state.borrow_mut(), &input_events);
        }
        match admission {
            Admission::Consumed => {
                input_pending.hurry();
                EventResult::PreventDefault
            }
            Admission::Propagate => EventResult::Propagate,
        }
    })
}

/// Sees the events of the native window before Slint does: keys, dropped files, minimizing.
fn watch_native_window(
    window: &PlayerWindow,
    input_keys: playlist_window::Keys,
    input_dropped: interface::Dropped,
    mouse_taken: Rc<Cell<bool>>,
) -> crate::window_minimize::MinimizeMonitor {
    let input_window = window.as_weak();
    crate::window_minimize::install(window.window(), move |own, event| {
        use player_core::shortcuts::ShortcutContext;
        use slint::winit_030::winit::event::WindowEvent;
        match event {
            WindowEvent::MouseInput { .. } => mouse_taken.set(false),
            // Slint still waits for the button that went to the window of the playlist.
            WindowEvent::CursorLeft { .. } if mouse_taken.get() => {
                let left = slint::platform::WindowEvent::PointerExited;
                let _ = own.dispatch_event_with_result(left);
            }
            _ => {}
        }
        let context = input_window
            .upgrade()
            .map_or(ShortcutContext::Inactive, |window| {
                if window.get_shortcut_panel_open() {
                    ShortcutContext::Capture
                } else if window.get_player_shortcuts_focus() {
                    ShortcutContext::Player
                } else {
                    ShortcutContext::Widget
                }
            });
        if let Some(window) = input_window.upgrade() {
            input_dropped.observe(&window, event);
        }
        input_keys(event, context)
    })
}

/// The window sends this intent, unless the player itself is changing the window right now.
macro_rules! bind {
    ($wires:expr, $callback:ident, |$($arg:ident),+| $intent:expr) => {{ let pending = $wires.pending.clone(); let applying = $wires.applying.clone();
        let event_state=$wires.state.clone(); let event_ui=$wires.window.as_weak(); let input=$wires.input.clone();
        $wires.window.$callback(move |$($arg),+| { if !applying.get() {
            shortcut_frontend::enqueue(&event_state, &input, &pending, &event_ui, $intent);
        } }); }};
    ($wires:expr, $callback:ident, $intent:expr) => {{ let pending = $wires.pending.clone(); let applying = $wires.applying.clone();
        let event_state=$wires.state.clone(); let event_ui=$wires.window.as_weak(); let input=$wires.input.clone();
        $wires.window.$callback(move || { if !applying.get() {
            shortcut_frontend::enqueue(&event_state, &input, &pending, &event_ui, $intent);
        } }); }};
}

/// What the callbacks of the window need.
struct Wires<'a> {
    window: &'a PlayerWindow,
    state: &'a Rc<RefCell<State>>,
    input: &'a shortcut_frontend::Input,
    /// Set while the player itself changes the window.
    applying: &'a Rc<Cell<bool>>,
    pending: &'a shortcut_frontend::Pending,
}

impl Wires<'_> {
    /// Sets every callback, and makes the windows for the playlist and the settings.
    fn connect(
        &self,
        dropped: &interface::Dropped,
        keys: playlist_window::Keys,
        taken_mouse: Rc<Cell<bool>>,
        interface_directory: &std::path::Path,
    ) -> (
        Rc<interface::Interface>,
        Rc<playlist_window::Apart>,
        Rc<settings_window::Settings>,
        Rc<film_window::Film>,
    ) {
        let settings_keys = keys.clone();
        self.install_editors();
        self.bind_window_preferences();
        self.bind_opening(dropped);
        self.state.borrow_mut().play_chosen = true;
        let interface = interface::install(self.window, self.state, interface_directory);
        online_search::install(
            self.window,
            self.state,
            interface_directory.join("subtitles"),
        );
        update_notice::install(self.window, self.state, updates());
        let apart = playlist_window::Apart::install(
            self.window,
            self.state,
            interface.clone(),
            keys,
            taken_mouse,
        );
        let settings = self.install_settings(interface.clone(), settings_keys);
        let film = film_window::Film::install(self.window);
        self.bind_playback();
        self.bind_subtitles();
        self.bind_close_button();
        (interface, apart, settings, film)
    }

    fn install_editors(&self) {
        let (window, state, input) = (self.window, self.state, self.input);
        let (applying, pending) = (self.applying, self.pending);
        shortcut_frontend::install_editor(window, state, input, applying, pending);
        increment_frontend::install_editor(window, state, input, applying, pending);
        audio_settings_frontend::install_editor(window, state, input, applying, pending);
        thumbnail_preferences_frontend::install_editor(window, state, input, applying, pending);
        subtitle_processing_frontend::install_editor(window, state, input, applying, pending);
        playlist_frontend::install_editor(window, state, input, applying, pending);
        processing_frontend::install_editor(window, state, input, applying, pending);
        current_media_usage::install_editor(window, state, input, applying, pending);
        derived_clear_frontend::install_editor(window, state, input, applying, pending);
        cache_migration_frontend::install_editor(window, state, input, applying, pending);
    }

    fn bind_window_preferences(&self) {
        {
            let applying = self.applying.clone();
            let input = self.input.clone();
            let state = self.state.clone();
            let pending = self.pending.clone();
            let ui = self.window.as_weak();
            self.window
                .on_pause_when_minimized_requested(move |enabled| {
                    if !applying.get() {
                        let mut state = state.borrow_mut();
                        let results = pending.admit(
                            &mut state,
                            &input,
                            shortcut_frontend::Event::Window(shortcut_frontend::WindowEdit::Set(
                                enabled,
                            )),
                        );
                        if let Some(ui) = ui.upgrade() {
                            for result in results {
                                shortcut_frontend::effect(&ui, result, &mut state);
                            }
                        }
                    }
                });
        }
        {
            let applying = self.applying.clone();
            let input = self.input.clone();
            let state = self.state.clone();
            let pending = self.pending.clone();
            let ui = self.window.as_weak();
            self.window.on_window_preferences_reset_requested(move || {
                if !applying.get() {
                    let mut state = state.borrow_mut();
                    let results = pending.admit(
                        &mut state,
                        &input,
                        shortcut_frontend::Event::Window(shortcut_frontend::WindowEdit::Reset),
                    );
                    if let Some(ui) = ui.upgrade() {
                        for result in results {
                            shortcut_frontend::effect(&ui, result, &mut state);
                        }
                    }
                }
            });
        }
    }

    /// Opening, dropped files, steps in the playlist and the lengths of the jumps.
    fn bind_opening(&self, dropped: &interface::Dropped) {
        bind!(self, on_open_requested, Intent::Open);
        bind!(self, on_source_open_requested, |path| source_intent(
            path.to_string()
        ));
        {
            let (state, input) = (self.state.clone(), self.input.clone());
            let (pending, ui) = (self.pending.clone(), self.window.as_weak());
            let given = dropped.clone();
            self.window.on_files_dropped(move |files, to_playlist| {
                given.give(
                    slint::Model::iter(&files).map(Into::into).collect(),
                    to_playlist,
                );
            });
            let given = dropped.clone();
            self.window
                .on_files_given(move |files, to_playlist, folder| {
                    let files = slint::Model::iter(&files).map(Into::into).collect();
                    for intent in interface::intents(files, to_playlist || folder) {
                        if !to_playlist {
                            given.start_with(&intent);
                        }
                        shortcut_frontend::enqueue(&state, &input, &pending, &ui, intent);
                    }
                });
        }
        bind!(self, on_playlist_step_requested, |step| Intent::Playlist(
            if step < 0 {
                PlaylistCommand::Previous
            } else {
                PlaylistCommand::Next
            }
        ));
        {
            let (state, input) = (self.state.clone(), self.input.clone());
            let (pending, ui) = (self.pending.clone(), self.window.as_weak());
            self.window
                .on_transport_set_requested(move |small, large, next| {
                    let intent = interface::transport(&small, &large, next);
                    shortcut_frontend::enqueue(&state, &input, &pending, &ui, intent);
                });
        }
        bind!(self, on_transport_reset_requested, Intent::TransportReset);
    }

    fn install_settings(
        &self,
        interface: Rc<interface::Interface>,
        settings_keys: playlist_window::Keys,
    ) -> Rc<settings_window::Settings> {
        let (settings_state, settings_input) = (Rc::downgrade(self.state), self.input.clone());
        settings_window::Settings::install(
            self.window,
            self.state,
            interface,
            settings_keys,
            move |window, event| {
                settings_state.upgrade().is_some_and(|state| {
                    shortcut_frontend::capture(window, &state, &settings_input, event)
                })
            },
        )
    }

    /// Transport, preview pictures and sound.
    fn bind_playback(&self) {
        bind!(self, on_close_requested, Intent::Close);
        bind!(self, on_stop_requested, Intent::Stop);
        bind!(self, on_toggle_play_requested, Intent::TogglePlay);
        bind!(self, on_recover_requested, Intent::Recover);
        bind!(self, on_seek_requested, |v| Intent::Seek(v));
        {
            let (state, input) = (self.state.clone(), self.input.clone());
            let (pending, ui) = (self.pending.clone(), self.window.as_weak());
            self.window.on_thumbnail_hover_requested(move |place| {
                let intent = Intent::ThumbnailHover(place);
                shortcut_frontend::enqueue(&state, &input, &pending, &ui, intent);
                let mut state = state.borrow_mut();
                let State {
                    thumbnails,
                    thumbnail_ui,
                    ..
                } = &mut *state;
                if let (Some(ui), Some(bridge)) = (ui.upgrade(), thumbnails) {
                    bridge.point(place.into());
                    thumbnail_ui.show_swift(&ui, bridge);
                }
            });
        }
        bind!(self, on_thumbnail_hover_cleared, Intent::ThumbnailLeave);
        bind!(
            self,
            on_thumbnail_cache_clear_requested,
            Intent::ThumbnailClear
        );
        bind!(self, on_master_volume_requested, |v| Intent::MasterGain(v));
        bind!(self, on_master_mute_requested, Intent::MasterMute);
        bind!(self, on_audio_volume_requested, |i, v| Intent::TrackGain(
            i, v
        ));
        bind!(self, on_audio_mute_requested, |i| Intent::TrackMute(i));
        bind!(
            self,
            on_audio_enable_requested,
            |index| Intent::TrackEnable(index)
        );
        bind!(self, on_audio_solo_requested, |index| Intent::AudioSolo(
            index
        ));
        bind!(self, on_audio_all_requested, Intent::AudioAll);
        bind!(self, on_audio_none_requested, Intent::AudioNone);
        bind!(
            self,
            on_audio_policy_reapply_requested,
            Intent::AudioPolicyReapply
        );
        bind!(
            self,
            on_audio_policy_reset_override_requested,
            Intent::AudioPolicyResetOverride
        );
    }

    /// Subtitles, and the speed.
    fn bind_subtitles(&self) {
        bind!(self, on_subtitle_layer_enable_requested, |index| {
            Intent::LayerEnable(index)
        });
        bind!(self, on_subtitle_layer_solo_requested, |index| {
            Intent::LayerSolo(index)
        });
        bind!(self, on_subtitle_layer_retry_requested, |index| {
            Intent::LayerRetry(index)
        });
        bind!(self, on_subtitle_layer_remove_requested, |index| {
            Intent::LayerRemove(index)
        });
        bind!(self, on_subtitle_all_requested, Intent::LayerAll);
        bind!(self, on_subtitle_none_requested, Intent::LayerNone);
        bind!(self, on_subtitle_timing_reset, Intent::CaptionResetTiming);
        bind!(self, on_subtitle_import_requested, |path| Intent::Import(
            path.to_string()
        ));
        bind!(self, on_rate_requested, |i| Intent::Rate(i));
        bind!(self, on_subtitle_enabled_requested, Intent::CaptionEnabled);
        bind!(self, on_subtitle_track_requested, |i| Intent::CaptionTrack(
            i
        ));
        bind!(self, on_subtitle_offset_requested, |v| {
            Intent::CaptionOffset(v)
        });
        bind!(
            self,
            on_subtitle_offset_step,
            |v| Intent::CaptionOffsetStep(v)
        );
        bind!(self, on_subtitle_size_requested, |v| Intent::CaptionSize(v));
        bind!(self, on_subtitle_outline_requested, |v| {
            Intent::CaptionOutline(v)
        });
        bind!(self, on_subtitle_color_requested, |v| Intent::CaptionColor(
            v
        ));
        bind!(self, on_subtitle_font_requested, |v| Intent::CaptionPart(
            CaptionPart::Font,
            v as f32
        ));
        bind!(self, on_subtitle_outline_color_requested, |v| {
            Intent::CaptionPart(CaptionPart::OutlineColor, v as f32)
        });
        bind!(self, on_subtitle_box_requested, |v| Intent::CaptionPart(
            CaptionPart::Box,
            v as f32
        ));
        bind!(self, on_subtitle_place_requested, |v| Intent::CaptionPart(
            CaptionPart::Place,
            v as f32
        ));
        bind!(self, on_subtitle_height_requested, |v| Intent::CaptionPart(
            CaptionPart::Height,
            v
        ));
        bind!(self, on_subtitle_sides_requested, |v| Intent::CaptionPart(
            CaptionPart::Sides,
            v
        ));
        bind!(self, on_subtitle_style_reset, Intent::CaptionReset);
    }

    fn bind_close_button(&self) {
        let close_window = self.window.as_weak();
        self.window.window().on_close_requested(move || {
            // Share Close's eager admission fence and image invalidation before
            // the next native observation and mailbox timer turn.
            if let Some(window) = close_window.upgrade() {
                window.invoke_close_requested();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }
}

/// What one turn of the control poll needs besides the state, kept from turn to turn.
struct ControlPoll {
    dropped: interface::Dropped,
    apart: Rc<playlist_window::Apart>,
    settings: Rc<settings_window::Settings>,
    film: Rc<film_window::Film>,
    pending: shortcut_frontend::Pending,
    shortcut_input: shortcut_frontend::Input,
    minimize_monitor: crate::window_minimize::MinimizeMonitor,
    observer: RendererObserver,
    started: Instant,
    renderer_failed: Rc<Cell<bool>>,
    output_error: Rc<Cell<Option<std::io::Error>>>,
    /// After this time the player closes by itself.
    seconds: Option<u64>,
    presenter: Presenter,
    awake: crate::awake::Awake,
    applying: Rc<Cell<bool>>,
    mode: RendererMode,
    transport_shown: Cell<Option<TransportPreferences>>,
    cache_told: Cell<Option<(bool, u64, u64)>>,
    timer: std::rc::Weak<slint::Timer>,
    interface: Rc<interface::Interface>,
    quit_asked: Option<Instant>,
    upload: crate::gpu_upload::GpuUpload,
    slow_close_told: bool,
    normal_closed: Rc<Cell<bool>>,
}

impl ControlPoll {
    fn turn(&mut self, window: &PlayerWindow, state: &RefCell<State>) {
        self.dropped.deliver(window);
        let closing = state.borrow().shutdown;
        self.apart.follow(window, closing);
        self.settings.follow(closing);
        let mut state = state.borrow_mut();
        self.look_around(window, &mut state);
        let renderer_ready = self.check_renderer(&mut state);
        if self
            .seconds
            .is_some_and(|s| self.started.elapsed() >= Duration::from_secs(s))
            && !state.shutdown
        {
            state.replace(true);
        }
        self.obey(window, &mut state);
        self.play_on(window, &mut state, renderer_ready);
        self.show(window, &mut state);
        self.set_interval(&state);
        self.interface.follow_theme(window);
        self.interface.follow_snap(window);
        interface::show_storage(window, &state);
        self.film
            .follow(window, &state, &self.presenter.video_rate());
        self.interface.show_subtitle_start(window, &state);
        let closing = self.interface.follow(window.window(), state.shutdown);
        if state.shutdown {
            self.close(window, &state, closing);
        }
    }

    /// Takes in what happened since the last turn: a keyboard Close, the native window, the
    /// film and the saved state.
    fn look_around(&self, window: &PlayerWindow, state: &mut State) {
        // Preserve earlier admitted settings, then honor keyboard Close
        // against its captured generation before polling can change it.
        for result in self.pending.close_before_poll(state, &self.shortcut_input) {
            shortcut_frontend::effect(window, result, state);
        }
        crate::window_minimize::initialize_if_unknown(window.window(), &self.minimize_monitor);
        let native_window = self.minimize_monitor.take();
        state.read_snapshot();
        state.poll_storage();
        // Record before explicit intents; enforce after them so Close/source
        // admission and a same-turn manual Pause remain authoritative.
        state.observe_window_minimized(native_window.minimized, native_window.minimize_cycle);
    }

    /// Whether the renderer may show a film. A failed one closes the player.
    fn check_renderer(&self, state: &mut State) -> bool {
        let renderer_ready = match self.observer.ready(self.started.elapsed()) {
            Ok(ready) => ready,
            Err(error) => {
                state.error = Some(error.to_string());
                if !state.shutdown {
                    self.renderer_failed.set(true);
                    state.replace(true);
                }
                false
            }
        };
        if let Some(line) = self.observer.take_diagnostic()
            && let Err(error) = writeln!(std::io::stdout().lock(), "{line}")
        {
            self.output_error.set(Some(error));
        }
        state.renderer_label = self.observer.label();
        renderer_ready
    }

    /// Does what was asked for since the last turn.
    fn obey(&self, window: &PlayerWindow, state: &mut State) {
        for result in self.pending.drain(state, &self.shortcut_input, false) {
            shortcut_frontend::effect(window, result, state);
        }
        state.apply_minimize_pause();
        // Explicit queued selection/Close wins before an observed EOS can
        // propose a successor. A successor Play waits for its real Ready.
        state.playlist_loop = window.get_playlist_loop();
        state.playlist_finish_commands();
        self.dropped.start(state);
    }

    /// Opens what waits, and passes changes on to the film.
    fn play_on(&mut self, window: &PlayerWindow, state: &mut State, renderer_ready: bool) {
        if let Some(viewport) = physical_viewport(
            window.get_fitted_width(),
            window.get_fitted_height(),
            window.window().scale_factor(),
        ) {
            state.viewport(viewport);
        }
        // First render is an empty paused window; only actual device proof
        // permits a GPU-mode native owner to open media.
        if renderer_ready {
            state.start_pending();
        }
        state.flush();
        state.playlist_poll();
        self.presenter.set_paused(state.paused());
        self.awake.set(state.shows_moving_film());
    }

    fn show(&self, window: &PlayerWindow, state: &mut State) {
        let hud = self.hud(state);
        let shortcut_snapshot = state.shortcut_snapshot();
        self.applying.set(true);
        apply(window, state);
        interface::display(
            window,
            state,
            self.mode == RendererMode::Gpu,
            &self.transport_shown,
        );
        interface::tidy(window, state, &self.cache_told);
        derived_clear_frontend::step(state);
        state.apply_thumbnails(window);
        state.step_auto_cleanup(Instant::now());
        window.set_diagnostics(hud.into());
        shortcut_frontend::display(window, state, &shortcut_snapshot);
        self.applying.set(false);
        self.pending
            .publish(&self.shortcut_input, shortcut_snapshot);
    }

    fn hud(&self, state: &mut State) -> String {
        let active = state.active.as_ref().filter(|a| !a.closing);
        let clip = state.video_hud_stats(active.map(|a| a.session));
        let native = active
            .zip(clip)
            .map_or_else(NativeSinkStats::default, |(a, _)| {
                native_sink_stats(&a.sink)
            });
        let queue = state.queue_drops.observe(native.queue_drops);
        let base = state.base_drops.observe(native.base_sink_drops);
        shared_hud::diagnostics(clip, self.presenter.video_rate(), native, queue, base)
    }

    fn set_interval(&self, state: &State) {
        if let Some(timer) = self.timer.upgrade() {
            // An opening film shows its first picture as soon as it is ready.
            let opening = state.active.as_ref().is_some_and(|a| !a.closing)
                && state
                    .snapshot
                    .as_ref()
                    .is_none_or(|s| s.phase == LivePhase::Opening);
            timer.set_interval(if opening {
                CONTROL_POLL / 8
            } else {
                CONTROL_POLL
            });
        }
    }

    /// Hides the window and ends the event loop once everything is saved and closed.
    /// `closing` is true in the first of these turns.
    fn close(&mut self, window: &PlayerWindow, state: &State, closing: bool) {
        let quit_asked_before = self.quit_asked.is_some();
        self.upload.close();
        self.presenter.clear_window_video(window);
        let _ = window.hide();
        if closing {
            self.interface.save_place();
        }
        if !self.slow_close_told
            && state
                .shutdown_started
                .is_some_and(|start| start.elapsed() >= Duration::from_secs(3))
        {
            self.slow_close_told = true;
            eprintln!("Closing still waits for: {}", state.still_open());
        }
        if state.engine_hangs() && state.active.is_some() && state.saved_without_engine() {
            std::process::exit(0);
        }
        if state.active.is_none()
            && state.storage_settled()
            && ((state.thumbnails_exited()
                && state.playlist_exited()
                && state.endpoint_shutdown_finished())
                || state
                    .shutdown_started
                    .is_some_and(|start| start.elapsed() >= Duration::from_secs(10)))
        {
            // `taskkill` closes every window, also the hidden one that brings the
            // quit request to the loop. Everything is saved by now.
            if self.quit_asked.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(2) {
                std::process::exit(0);
            }
            if quit_asked_before {
                return;
            }
            self.normal_closed.set(state.final_profile_ready());
            if let Err(error) = writeln!(
                std::io::stdout().lock(),
                "shutdown_stats={:?}",
                self.presenter.stats()
            ) {
                self.output_error.set(Some(error));
            }
            let _ = slint::quit_event_loop();
        }
    }
}

/// How each part of the player ended, for the last lines and for the result of `run`.
struct Ending<'a> {
    observer: &'a RendererObserver,
    upload: &'a crate::gpu_upload::GpuUpload,
    profiler: &'a Profiler,
    frame_pool: &'a crate::native_frame::NativeFramePool,
    output_error: &'a Cell<Option<std::io::Error>>,
    normally: bool,
    cleanup: Result<(), &'static str>,
    report: std::io::Result<()>,
    proof: Result<(), crate::renderer::RendererError>,
    event: Result<(), slint::PlatformError>,
}

impl Ending<'_> {
    /// Writes the last lines. The first failure is the result.
    fn finish(self) -> Result<(), Box<dyn std::error::Error>> {
        let mut output = std::io::stdout().lock();
        let upload_result = writeln!(output, "{}", self.upload.diagnostic());
        if self.proof.is_err() {
            self.observer
                .fail("preview ended without confirmed renderer setup");
        }
        let renderer_result = self
            .observer
            .take_diagnostic()
            .map(|line| writeln!(output, "{line}"))
            .transpose();
        let final_result = if self.normally
            && let Some(snapshot) = self.profiler.snapshot()
        {
            snapshot.write_line(&mut output)
        } else {
            Ok(())
        };
        self.cleanup?;
        self.report?;
        self.proof?;
        self.event?;
        if let Some(error) = self.output_error.take() {
            return Err(error.into());
        }
        upload_result?;
        renderer_result?;
        final_result?;
        if self.normally {
            writeln!(output, "{}", self.frame_pool.diagnostic())?;
        }
        Ok(())
    }
}
