//! Starting the player: what was asked for, how to draw, and the window.
use super::*;

/// Several files that Windows opens at once, or a folder, go the way of dropped ones: into the
/// playlist.
pub(in crate::app) fn several_films(
    args: Vec<std::ffi::OsString>,
) -> (Vec<String>, Vec<std::ffi::OsString>) {
    let text = |arg: &std::ffi::OsString| arg.to_str().map(str::to_owned);
    // A number behind the film is the time until the player closes by itself.
    match args.get(1).and_then(text) {
        Some(second) if second.parse::<u64>().is_err() => {
            (args.iter().filter_map(text).collect(), Vec::new())
        }
        None if args
            .first()
            .is_some_and(|arg| std::path::Path::new(arg).is_dir()) =>
        {
            (args.iter().filter_map(text).collect(), Vec::new())
        }
        _ => (Vec::new(), args),
    }
}

pub(in crate::app) struct Startup {
    pub(in crate::app) target: Option<player_state::OpenTarget>,
    pub(in crate::app) seconds: Option<u64>,
}

pub(in crate::app) fn startup(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    item: Option<player_state::ItemId>,
) -> Result<Startup, Box<dyn std::error::Error>> {
    let mut args = args.into_iter();
    let usage = "usage: tibro [local-video [auto-close-seconds]]";
    let path = args.next().map(PathBuf::from);
    if path.is_none() {
        if item.is_some() {
            return Err("TIBRO_PLAYLIST_ITEM_ID requires a startup source".into());
        }
        return Ok(Startup {
            target: None,
            seconds: None,
        });
    }
    let seconds = args
        .next()
        .map(|v| v.to_string_lossy().parse::<u64>())
        .transpose()?;
    if args.next().is_some() {
        return Err(usage.into());
    }
    Ok(Startup {
        target: Some(player_state::OpenTarget::new(path.unwrap(), item)?),
        seconds,
    })
}

/// Draws with the graphics card. If that fails, at the start or later, the player starts
/// again with the file it had open and draws with the processor. Someone who asks for a
/// way of drawing gets that one, or its error.
///
/// An update that waits comes first, and once more at the end if the user asked for it.
pub fn run_native_player() -> Result<(), Box<dyn std::error::Error>> {
    let updates = updates();
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if updates.as_ref().is_some_and(|own| own.apply(&arguments)) {
        return Ok(());
    }
    let result = play();
    if let Some(arguments) = crate::updates::restart_asked()
        && !updates.is_some_and(|own| own.apply(&arguments))
    {
        std::process::Command::new(std::env::current_exe()?)
            .args(arguments)
            .spawn()?;
    }
    result
}
pub(in crate::app) fn updates() -> Option<crate::updates::Updates> {
    let (state, _) = crate::state_mapping::configuration(
        std::env::var_os("TIBRO_STATE_DIR"),
        std::env::var_os("LOCALAPPDATA"),
        None,
    )
    .ok()?;
    crate::updates::Updates::of_this_player(&state)
}
fn play() -> Result<(), Box<dyn std::error::Error>> {
    if !Drawing::automatic(|name| std::env::var_os(name).is_some()) {
        return run(Drawing::requested()?, &mut None);
    }
    let mut again = Some(None);
    let result = run(Drawing::GRAPHICS_CARD, &mut again);
    let Err(error) = &result else {
        return result;
    };
    let Some(target) = again.filter(|_| error.is::<crate::renderer::RendererError>()) else {
        return result;
    };
    eprintln!("{error} Starting again with software drawing.");
    without_graphics_card(target.as_ref(), std::env::args_os().skip(1)).spawn()?;
    Ok(())
}

/// The same player, drawing with the processor. Without a target it gets the same arguments.
pub(in crate::app) fn without_graphics_card(
    target: Option<&player_state::OpenTarget>,
    args: impl Iterator<Item = std::ffi::OsString>,
) -> std::process::Command {
    let program = std::env::current_exe().unwrap_or_else(|_| "tibro".into());
    let mut command = std::process::Command::new(program);
    command.env(DRAWING[0], "software");
    if let Some(target) = target {
        // A file opened later replaces the first argument; a close timer stays.
        command.arg(target.path()).args(args.skip(1));
        match target.item() {
            Some(item) => command.env("TIBRO_PLAYLIST_ITEM_ID", &item.0),
            None => command.env_remove("TIBRO_PLAYLIST_ITEM_ID"),
        };
    } else {
        command.args(args);
    }
    command
}

pub(in crate::app) const DRAWING: [&str; 3] =
    ["TIBRO_RENDERER", "TIBRO_GPU_UPLOAD", "TIBRO_NATIVE_FRAME"];

#[derive(Clone, Copy)]
pub(in crate::app) struct Drawing {
    pub(in crate::app) renderer: RendererMode,
    pub(in crate::app) upload: crate::gpu_upload::GpuUploadMode,
    pub(in crate::app) frames: crate::native_frame::NativeFrameMode,
}

impl Drawing {
    const GRAPHICS_CARD: Self = Self {
        renderer: RendererMode::Gpu,
        upload: crate::gpu_upload::GpuUploadMode::Texture,
        frames: crate::native_frame::NativeFrameMode::Reuse,
    };
    pub(in crate::app) fn automatic(set: impl Fn(&str) -> bool) -> bool {
        cfg!(windows) && !DRAWING.into_iter().any(set)
    }
    pub(in crate::app) fn requested() -> Result<Self, Box<dyn std::error::Error>> {
        let [renderer, upload, frames] = DRAWING.map(std::env::var_os);
        let drawing = Self {
            renderer: RendererMode::parse(renderer.as_deref())?,
            upload: crate::gpu_upload::GpuUploadMode::parse(upload.as_deref())?,
            frames: crate::native_frame::NativeFrameMode::parse(frames.as_deref())?,
        };
        drawing
            .upload
            .validate_renderer(drawing.renderer == RendererMode::Gpu)?;
        Ok(drawing)
    }
}

/// A window of the requested renderer, or the reason why there is none, already reported.
pub(in crate::app) fn renderer_window(
    selection: crate::renderer::Selection,
    observer: &RendererObserver,
) -> Result<PlayerWindow, crate::renderer::RendererError> {
    let reported = |error| {
        if let Some(line) = observer.take_diagnostic() {
            println!("{line}");
        }
        error
    };
    let prepared = selection.select().map_err(|error| {
        observer.fail("Slint could not select the requested renderer");
        reported(error)
    })?;
    let window = PlayerWindow::new().map_err(|_| {
        reported(observer.fail("Slint could not create the requested renderer window"))
    })?;
    window.set_application_title("Tibro".into());
    observer.install(window.window(), prepared);
    observer.ready(Duration::ZERO).map_err(reported)?;
    Ok(window)
}
