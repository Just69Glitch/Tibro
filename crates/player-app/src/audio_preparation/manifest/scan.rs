use super::*;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
type Registered = Arc<Mutex<Vec<(String, AppSink)>>>;

pub(super) struct Scan {
    typefind_hold: player_video::TypefindHold,
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    path: PathBuf,
    original: bool,
    sinks: Registered,
    ids: Option<Vec<String>>,
    initial: collection::Readiness,
    readers: BTreeMap<String, packets::Reader>,
    fault: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
    eos: bool,
    packet_limit: usize,
    wait_reader: usize,
}
impl Drop for Scan {
    fn drop(&mut self) {
        self.typefind_hold.close(&self.pipeline);
        let _result = self.pipeline.set_state(gst::State::Null);
    }
}
impl Scan {
    pub(super) fn start(
        spec: &PreparationSpec,
        path: &Path,
        original: bool,
        ctx: &JobContext<'_>,
    ) -> Result<Self, JobFailure> {
        Self::start_with_discard(spec, path, original, original, ctx)
    }

    pub(super) fn replay_ordinary(
        mut self,
        spec: &PreparationSpec,
        ctx: &JobContext<'_>,
    ) -> Result<Self, JobFailure> {
        ctx.checkpoint()?;
        self.typefind_hold.close(&self.pipeline);
        self.pipeline.set_state(gst::State::Null).map_err(|_| {
            problem(
                FailureClass::Cleanup,
                "could not stop changed packet reader",
            )
        })?;
        let original = self.original;
        let path = std::mem::take(&mut self.path);

        drop(self);
        if !original {
            return Err(failure("unexpected change in prepared packet reader"));
        }
        Self::start_with_discard(spec, &path, true, false, ctx)
    }

    fn start_with_discard(
        spec: &PreparationSpec,
        path: &Path,
        original: bool,
        selective: bool,
        ctx: &JobContext<'_>,
    ) -> Result<Self, JobFailure> {
        ctx.checkpoint()?;
        player_video::init()
            .map_err(|_| failure("could not initialize native encoded packet reader"))?;
        let uri = player_engine::session::local_file_uri(path)
            .map_err(|_| failure("invalid encoded packet URI"))?;
        let source = gst::ElementFactory::make("urisourcebin")
            .property("uri", uri.as_str())
            .property("parse-streams", true)
            .property("buffer-size", 2 * 1024 * 1024i32)
            .build()
            .map_err(|_| failure("encoded packet source unavailable"))?;
        let pipeline = gst::Pipeline::new();
        let typefind_hold = player_video::TypefindHold::watch(&pipeline);
        pipeline
            .add(&source)
            .map_err(|_| failure("could not assemble encoded packet reader"))?;
        let max = spec.tracks.len();
        let wanted: Vec<_> = spec
            .tracks
            .iter()
            .map(|t| raw_id(t).unwrap().to_owned())
            .collect();
        let sinks: Registered = Default::default();
        let registered = sinks.clone();
        let fault = Arc::new(AtomicBool::new(false));
        let packet_limit = (8 * MIB / max as u64) as usize;
        let changed = Arc::new(AtomicBool::new(false));
        let discard = selective
            .then(|| avc_discard::VideoDiscard::watch(&pipeline, spec, &changed))
            .flatten();
        route::attach(&source, &pipeline, fault.clone(), move |p, out, id| {
            if original && !wanted.iter().any(|w| w == id) {
                return discard
                    .as_ref()
                    .map_or_else(|| route::discard(p, out), |guard| guard.discard(p, out, id));
            }
            let sink = AppSink::builder()
                .sync(false)
                .max_buffers(2)
                .max_bytes(packet_limit as u64)
                .wait_on_eos(false)
                .build();
            sink.set_property("async", false);
            sink.set_property("enable-last-sample", false);
            let Ok(mut rows) = registered.lock() else {
                return false;
            };
            if rows.len() >= max || rows.iter().any(|(seen, _)| seen == id) {
                return false;
            }
            rows.push((id.to_owned(), sink.clone()));
            drop(rows);
            p.add(&sink).is_ok()
                && sink
                    .static_pad("sink")
                    .is_some_and(|pad| out.link(&pad).is_ok())
                && sink.sync_state_with_parent().is_ok()
        });
        let bus = pipeline
            .bus()
            .ok_or_else(|| failure("encoded packet reader bus unavailable"))?;
        let scan = Self {
            typefind_hold,
            pipeline,
            bus,
            path: path.to_owned(),
            original,
            sinks,
            ids: None,
            initial: Default::default(),
            readers: BTreeMap::new(),
            fault,
            changed,
            eos: false,
            packet_limit,
            wait_reader: 0,
        };
        ctx.checkpoint()?;
        scan.typefind_hold
            .state_change(|| scan.pipeline.set_state(gst::State::Playing))
            .map_err(|_| failure("could not start encoded packet reader"))?;
        Ok(scan)
    }
    // A parsed collection may be posted before the video caps contributing
    // to every track ID are final. Only the first original collection can
    // settle. Artifact rows and all later notifications stay strictly checked.
    fn observe_collection(
        &mut self,
        c: gst::StreamCollection,
        spec: &PreparationSpec,
        now: std::time::Instant,
    ) -> Result<(), JobFailure> {
        if self.original && self.ids.is_none() {
            if self.initial.observe(c.clone(), spec, now).is_err() {
                return Err(self.rejected_collection(&c, spec));
            }
            if !self.initial.accepted() {
                return Ok(());
            }
        }
        self.collection(&c, spec)
    }

    fn settle_collection(
        &mut self,
        spec: &PreparationSpec,
        now: std::time::Instant,
    ) -> Result<(), JobFailure> {
        let collection::Readiness::Settling { native, .. } = &self.initial else {
            return Ok(());
        };
        let c = native.clone();
        if self.initial.poll(spec, now, self.eos).is_err() {
            return Err(self.rejected_collection(&c, spec));
        }
        if self.initial.accepted() {
            self.collection(&c, spec)?;
        }
        Ok(())
    }

    fn rejected_collection(&self, c: &gst::StreamCollection, spec: &PreparationSpec) -> JobFailure {
        // Keep the original mapping diagnostic, even on a settling failure.
        // A later match cannot rescue an expired or replaced collection.
        self.mapping(c, spec)
            .err()
            .unwrap_or_else(|| failure("encoded stream collection expired or changed"))
    }

    fn collection(
        &mut self,
        c: &gst::StreamCollection,
        spec: &PreparationSpec,
    ) -> Result<(), JobFailure> {
        self.ids = Some(self.mapping(c, spec)?);
        Ok(())
    }

    fn mapping(
        &self,
        c: &gst::StreamCollection,
        spec: &PreparationSpec,
    ) -> Result<Vec<String>, JobFailure> {
        let observed = player_engine::session::preparation_collection(&self.path, c)
            .map_err(|_| failure("could not verify encoded packet collection"))?;
        if !self.original && observed.iter().any(|(t, _)| t.kind != TrackKind::Audio) {
            return Err(failure("prepared media contains non-audio streams"));
        }
        let audio: Vec<_> = observed
            .into_iter()
            .filter(|(t, _)| t.kind == TrackKind::Audio)
            .collect();
        if audio.len() != spec.tracks.len() {
            return Err(failure("encoded packet track count differs from original"));
        }
        let mut ids = Vec::with_capacity(audio.len());
        for (i, ((actual, raw), expected)) in audio.into_iter().zip(&spec.tracks).enumerate() {
            if !bounded(&raw)
                || ids.contains(&raw)
                || actual.codec != expected.codec
                || self.original
                    && (actual.id != expected.id
                        || actual.source_index != expected.source_index
                        || Some(raw.as_str()) != raw_id(expected))
                || !self.original && actual.source_index as usize != i
            {
                return Err(failure(
                    "encoded track identity or order differs from its verified mapping",
                ));
            }
            ids.push(raw);
        }
        if self.ids.as_ref().is_some_and(|a| a != &ids) {
            return Err(failure("encoded packet collection changed"));
        }
        Ok(ids)
    }
    pub(super) fn step(
        &mut self,
        spec: &PreparationSpec,
        ctx: &JobContext<'_>,
    ) -> Result<Progress, JobFailure> {
        for _ in 0..64 {
            let Some(message) = self.bus.pop() else { break };
            match message.view() {
                gst::MessageView::StreamCollection(m) => {
                    ctx.checkpoint()?;
                    self.observe_collection(
                        m.stream_collection(),
                        spec,
                        std::time::Instant::now(),
                    )?;
                }
                gst::MessageView::Eos(_) => self.eos = true,
                gst::MessageView::Error(_) => {
                    return Err(failure("native encoded packet reader failed"));
                }
                _ => {}
            }
        }
        if matches!(self.initial, collection::Readiness::Settling { .. }) {
            ctx.checkpoint()?;
            self.settle_collection(spec, std::time::Instant::now())?;
        }
        if self.fault.load(Ordering::Acquire) {
            return Err(failure("encoded packet route unavailable or over bounds"));
        }
        if self.changed.load(Ordering::Acquire) {
            return Ok(Progress::Changed);
        }
        let mut sinks = self
            .sinks
            .lock()
            .map_err(|_| failure("encoded packet registry closed"))?
            .clone();
        // Give one reader a bounded opportunity to deliver a newly demuxed
        // packet, only after checking the rest of this group without waiting.
        // Rotate the last reader so sparse tracks do not own every wait.
        if !sinks.is_empty() {
            sinks.rotate_left(self.wait_reader);
            self.wait_reader = (self.wait_reader + 1) % sinks.len();
        }
        let mut read = false;
        for (i, (id, sink)) in sinks.iter().enumerate() {
            ctx.checkpoint()?;
            let timeout = if !read && !self.eos && i + 1 == sinks.len() {
                gst::ClockTime::from_mseconds(1)
            } else {
                gst::ClockTime::ZERO
            };
            if let Some(sample) = sink.try_pull_sample(timeout) {
                self.readers
                    .entry(id.clone())
                    .or_insert_with(packets::Reader::new)
                    .accept(&sample, self.packet_limit)?;
                read = true;
            }
        }
        if read {
            return Ok(Progress::Read);
        }
        if !self.eos {
            return Ok(Progress::Wait);
        }
        let ids = self
            .ids
            .take()
            .ok_or_else(|| failure("ended without encoded stream collection"))?;
        if sinks.len() != ids.len() || self.readers.len() != ids.len() {
            return Err(failure("incomplete encoded packet inventory"));
        }
        let proof = ids
            .iter()
            .map(|id| {
                self.readers
                    .remove(id)
                    .ok_or_else(|| failure("missing encoded packet stream"))?
                    .finish()
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.pipeline.set_state(gst::State::Null).map_err(|_| {
            problem(
                FailureClass::Cleanup,
                "could not release encoded packet reader",
            )
        })?;
        // Once stopped, no streaming callback can invalidate this completed proof.
        if self.fault.load(Ordering::Acquire) {
            return Err(failure("encoded packet route unavailable or over bounds"));
        }
        if self.changed.load(Ordering::Acquire) {
            return Ok(Progress::Changed);
        }
        Ok(Progress::Done(proof))
    }
}
pub(super) enum Progress {
    Changed,
    Read,
    Wait,
    Done(Vec<packets::TrackProof>),
}
