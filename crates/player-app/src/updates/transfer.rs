//! One update at a time. Keep only the unfinished file alongside already verified files.
//! A range request saves bandwidth. Only the signed length and digest establish completeness.
use super::{Item, Problem, Updates, print};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Downloading,
    Resuming,
    Verifying,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Progress {
    pub phase: Phase,
    pub bytes: u64,
    pub total: u64,
    pub bytes_per_second: u64,
}

impl Progress {
    pub fn fraction(self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            self.bytes as f32 / self.total as f32
        }
    }
    pub fn seconds_left(self) -> Option<u64> {
        (self.bytes_per_second > 0 && self.bytes < self.total)
            .then(|| (self.total - self.bytes).div_ceil(self.bytes_per_second))
    }
}

pub(super) struct Meter<'a> {
    tell: &'a mut dyn FnMut(Progress),
    progress: Progress,
    sample: Instant,
    sampled_bytes: u64,
}

impl<'a> Meter<'a> {
    pub fn new(total: u64, tell: &'a mut dyn FnMut(Progress)) -> Self {
        Self {
            tell,
            progress: Progress {
                phase: Phase::Downloading,
                bytes: 0,
                total,
                bytes_per_second: 0,
            },
            sample: Instant::now(),
            sampled_bytes: 0,
        }
    }

    fn begin(&mut self, bytes: u64, phase: Phase) {
        self.progress.bytes = bytes;
        self.progress.phase = phase;
        // Keep one clock across small files. Only count data from the network.
        let mut shown = self.progress;
        if phase == Phase::Verifying {
            shown.bytes_per_second = 0;
        }
        (self.tell)(shown);
    }

    fn received(&mut self, bytes: u64, now: Instant) {
        self.progress.bytes += bytes;
        self.sampled_bytes += bytes;
        let elapsed = now.duration_since(self.sample).as_secs_f64();
        if elapsed < 0.2 {
            return;
        }
        let speed = self.sampled_bytes as f64 / elapsed;
        let previous = self.progress.bytes_per_second;
        // Forget a previous burst after a stall. Cached bytes never enter the rate.
        self.progress.bytes_per_second = if previous == 0 || elapsed >= 3.0 {
            speed.round() as u64
        } else {
            let weight = 1.0 - (-elapsed / 1.5).exp();
            (previous as f64 * (1.0 - weight) + speed * weight).round() as u64
        };
        self.sample = now;
        self.sampled_bytes = 0;
        (self.tell)(self.progress);
    }
}

fn disk(_: std::io::Error) -> Problem {
    Problem::Disk
}

impl Updates {
    fn request(
        &self,
        link: &str,
        offset: u64,
    ) -> Result<ureq::http::Response<ureq::Body>, Problem> {
        let mut request = self.agent().get(link).header("Accept-Encoding", "identity");
        if offset != 0 {
            request = request.header("Range", format!("bytes={offset}-"));
        }
        request
            .config()
            .timeout_global(Some(Duration::from_secs(1800)))
            .timeout_connect(Some(Duration::from_secs(20)))
            .build()
            .call()
            .map_err(|_| Problem::Offline)
    }

    pub(super) fn fetch(
        &self,
        link: &str,
        limit: u64,
        into: &mut dyn Write,
    ) -> Result<(), Problem> {
        let mut response = self.request(link, 0)?;
        if response.status() != 200 {
            return Err(Problem::Offline);
        }
        copy_body(response.body_mut(), limit, into, |_| {}).map(|_| ())
    }

    pub(super) fn receive(
        &self,
        item: &Item,
        work: &Path,
        meter: &mut Meter<'_>,
    ) -> Result<(), Problem> {
        let path = self.waiting.join(&item.path);
        let same = |path: &Path| {
            fs::metadata(path).is_ok_and(|file| file.len() == item.length)
                && print(path).is_ok_and(|digest| digest == item.print)
        };
        let base = meter.progress.bytes;
        let end = base + item.length;
        if same(&path) {
            meter.begin(end, Phase::Verifying);
            return Ok(());
        }
        let partial = work.join("payload");
        let identity = work.join("sha256");
        if fs::read_to_string(&identity).ok().as_ref() != Some(&item.print) {
            // Clear the old bytes before marking this slot as belonging to the new file.
            File::create(&partial).map_err(disk)?;
            fs::write(&identity, &item.print).map_err(disk)?;
        }
        let mut offset = fs::metadata(&partial).map_or(0, |m| m.len());
        if offset >= item.length {
            if same(&partial) {
                meter.begin(end, Phase::Verifying);
                return fs::rename(&partial, path).map_err(disk);
            }
            offset = 0;
        }
        loop {
            meter.begin(
                base + offset,
                if offset > 0 {
                    Phase::Resuming
                } else {
                    Phase::Downloading
                },
            );
            let mut response = self.request(&item.link, offset)?;
            match response.status().as_u16() {
                200 => {
                    // A server may ignore Range and send the whole file.
                    if offset != 0 {
                        offset = 0;
                        meter.begin(base, Phase::Downloading);
                    }
                }
                206 if offset > 0 => {
                    let expected = format!("bytes {offset}-{}/{}", item.length - 1, item.length);
                    if response
                        .headers()
                        .get("Content-Range")
                        .and_then(|v| v.to_str().ok())
                        != Some(&expected)
                    {
                        return Err(Problem::Untrusted);
                    }
                }
                416 if offset > 0 => {
                    offset = 0;
                    continue;
                }
                _ => return Err(Problem::Offline),
            }
            let mut file = if offset > 0 {
                File::options().append(true).open(&partial)
            } else {
                File::create(&partial)
            }
            .map_err(disk)?;
            let remaining = item.length - offset;
            let count = copy_body(response.body_mut(), remaining, &mut file, |bytes| {
                meter.received(bytes, Instant::now())
            })?;
            if count != remaining {
                return Err(Problem::Offline);
            }
            meter.begin(end, Phase::Verifying);
            file.sync_all().map_err(disk)?;
            drop(file);
            if same(&partial) {
                return fs::rename(&partial, path).map_err(disk);
            }
            // A damaged prefix must not poison every retry. Try once without it.
            if offset == 0 {
                return Err(Problem::Untrusted);
            }
            offset = 0;
        }
    }
}

fn copy_body(
    body: &mut ureq::Body,
    limit: u64,
    into: &mut dyn Write,
    mut progress: impl FnMut(u64),
) -> Result<u64, Problem> {
    let mut reader = body.as_reader().take(limit + 1);
    let mut part = vec![0; 64 * 1024];
    let mut length = 0;
    loop {
        let read = reader.read(&mut part).map_err(|_| Problem::Offline)?;
        length += read as u64;
        if length > limit {
            return Err(Problem::Untrusted);
        }
        if read == 0 {
            return Ok(length);
        }
        into.write_all(&part[..read]).map_err(disk)?;
        progress(read as u64);
    }
}
