#![forbid(unsafe_code)]
//! A single bounded polling exporter, always joined outside playback callbacks.
use player_engine::profiling::{ProfileSnapshot, Profiler};
use std::{
    io::{self, Write},
    sync::mpsc,
    thread,
    time::Duration,
};
pub fn parse_enable(value: Option<&std::ffi::OsStr>) -> Result<bool, &'static str> {
    match value {
        None => Ok(false),
        Some(v) if v == "0" => Ok(false),
        Some(v) if v == "1" => Ok(true),
        _ => Err("TIBRO_PROFILE must be 0 or 1"),
    }
}
pub fn parse_native_trace(
    value: Option<&std::ffi::OsStr>,
    profile_enabled: bool,
) -> Result<bool, String> {
    let enabled = match value {
        None => false,
        Some(v) if v == "0" => false,
        Some(v) if v == "1" => true,
        _ => return Err("TIBRO_NATIVE_TRACE must be 0 or 1".into()),
    };
    if enabled && !profile_enabled {
        return Err("TIBRO_NATIVE_TRACE=1 requires TIBRO_PROFILE=1".into());
    }
    Ok(enabled)
}
// One acquisition supplies the writer for a complete record, including flush.
trait RecordOutput: Send + 'static {
    type Writer<'a>: Write
    where
        Self: 'a;
    fn lock(&mut self) -> Self::Writer<'_>;
}
impl RecordOutput for io::Stdout {
    type Writer<'a> = io::StdoutLock<'a>;
    fn lock(&mut self) -> Self::Writer<'_> {
        io::Stdout::lock(self)
    }
}

fn emit_record<O: RecordOutput>(snapshot: &ProfileSnapshot, output: &mut O) -> io::Result<()> {
    let mut writer = output.lock();
    snapshot.write_line(&mut writer)?;
    writer.flush()
}

pub struct ProfileReporter {
    worker: Option<(mpsc::Sender<()>, thread::JoinHandle<io::Result<()>>)>,
}
impl ProfileReporter {
    pub fn start_stdout_with_request_timing(
        profiler: Profiler,
        path: Option<std::path::PathBuf>,
    ) -> io::Result<Self> {
        let Some(path) = path else {
            return Self::start_stdout(profiler);
        };
        if !profiler.is_enabled() || profiler.request_timing().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "request timing requires enabled profiling",
            ));
        }
        Self::with_lanes(profiler, io::stdout(), Duration::from_secs(1), Some(path))
    }
    pub fn start_stdout(profiler: Profiler) -> io::Result<Self> {
        // Avoid even initializing the process stdout buffer when profiling is off.
        if !profiler.is_enabled() {
            return Ok(Self { worker: None });
        }
        Self::with_output(profiler, io::stdout(), Duration::from_secs(1))
    }
    fn with_output<O: RecordOutput>(
        profiler: Profiler,
        output: O,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::with_lanes(profiler, output, interval, None)
    }
    fn with_lanes<O: RecordOutput>(
        profiler: Profiler,
        mut output: O,
        interval: Duration,
        path: Option<std::path::PathBuf>,
    ) -> io::Result<Self> {
        if !profiler.is_enabled() {
            return Ok(Self { worker: None });
        }
        // Reserve the exclusive destination before declaring the run observable.
        // Transfer this same handle to the sole writer without a second open.
        let mut timing_file = path.map(std::fs::File::create_new).transpose()?;
        let (stop, receive) = mpsc::channel();
        let join = thread::Builder::new()
            .name("tibro-profile".into())
            .spawn(move || {
                let mut last = None;
                let mut emit_timing = || -> io::Result<()> {
                    if let Some(file) = timing_file.as_mut()
                        && let Some(timing) = profiler.request_timing()
                    {
                        let frame = timing.snapshot_with_route();
                        if last.as_ref() != Some(&frame) {
                            let (report, route) = &frame;
                            report.write_line_with_route(&mut *file, route.state.map(|_| route))?;
                            file.flush()?;
                            timing.exported(report);
                            last = Some(frame);
                        }
                    }
                    Ok(())
                };
                loop {
                    match receive.recv_timeout(interval) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return emit_timing(),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(snapshot) = profiler.snapshot() {
                                emit_record(&snapshot, &mut output)?;
                            }
                            emit_timing()?;
                        }
                    }
                }
            })?;
        Ok(Self {
            worker: Some((stop, join)),
        })
    }
    pub fn stop(mut self) -> io::Result<()> {
        self.finish()
    }
    fn finish(&mut self) -> io::Result<()> {
        if let Some((stop, join)) = self.worker.take() {
            let _ = stop.send(());
            join.join()
                .map_err(|_| io::Error::other("profile reporter panicked"))?
        } else {
            Ok(())
        }
    }
}
impl Drop for ProfileReporter {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
