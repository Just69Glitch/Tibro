use super::*;
use gst::glib::translate::IntoGlib;
use gst::prelude::*;
use player_subtitles::font_admission::{admit_font, prepare_woff2, woff2_untransformed_extent};
use std::{
    cell::Cell,
    sync::{
        atomic::AtomicUsize,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};
const MAX_QUEUE_BYTES: usize = 2 * 1024 * 1024;
// The initial segment owns the common stream-time origin. Keep only checked,
// plain values in the callback queue; packet normalization is collector work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamTime {
    start_ms: i64,
    time_ms: i64,
}
impl StreamTime {
    fn from_segment(segment: &gst::Segment) -> Result<Self, CaptionFailure> {
        let segment = segment
            .downcast_ref::<gst::ClockTime>()
            .ok_or(CaptionFailure::InvalidData("non-time caption segment"))?;
        if segment.rate() != 1.0
            || segment.applied_rate() != 1.0
            || !segment.flags().is_empty()
            || segment.base() != Some(gst::ClockTime::ZERO)
            || segment.offset() != Some(gst::ClockTime::ZERO)
            || segment.position() != Some(gst::ClockTime::ZERO)
        {
            return Err(CaptionFailure::InvalidData(
                "noninitial/nonunit caption segment",
            ));
        }
        fn origin_ms(value: Option<gst::ClockTime>) -> Result<i64, CaptionFailure> {
            let ns = value
                .ok_or(CaptionFailure::InvalidData(
                    "missing caption segment origin",
                ))?
                .nseconds();
            i64::try_from(nearest_ms(ns.into()))
                .map_err(|_| CaptionFailure::InvalidData("caption segment origin overflow"))
        }
        Ok(Self {
            start_ms: origin_ms(segment.start())?,
            time_ms: origin_ms(segment.time())?,
        })
    }

    fn normalize(self, mut packet: SubtitlePacket) -> Result<SubtitlePacket, CaptionFailure> {
        // A pre-origin cue has no admitted full interval in this from-start
        // scan. Fail the transaction, including straddling cues, rather than
        // dropping/clipping them or inventing a negative common-time origin.
        if packet.pts_ms < self.start_ms {
            return Err(CaptionFailure::InvalidData(
                "caption packet before segment origin",
            ));
        }
        if packet.duration_ms <= 0 || packet.pts_ms.checked_add(packet.duration_ms).is_none() {
            return Err(CaptionFailure::InvalidData("caption raw packet interval"));
        }
        let pts_ms = packet
            .pts_ms
            .checked_sub(self.start_ms)
            .and_then(|relative| relative.checked_add(self.time_ms))
            .ok_or(CaptionFailure::InvalidData(
                "caption stream timestamp overflow",
            ))?;
        pts_ms
            .checked_add(packet.duration_ms)
            .ok_or(CaptionFailure::InvalidData(
                "caption stream interval overflow",
            ))?;
        // Unit rates preserve duration and native payload bytes. As before,
        // finite segment stop is not a cue clipping or duration limit.
        packet.pts_ms = pts_ms;
        Ok(packet)
    }
}
/// Films count time in units of their own, often one picture, so a line seldom starts on a
/// whole millisecond. The renderer knows nothing finer.
fn nearest_ms(ns: u128) -> u128 {
    (ns + 500_000) / 1_000_000
}
/// Start and length of a line. Both ends are rounded, so lines that touch still touch.
pub(super) fn cue_ms(start_ns: u128, end_ns: u128) -> Option<(i64, i64)> {
    let start = i64::try_from(nearest_ms(start_ns)).ok()?;
    let length = i64::try_from(nearest_ms(end_ns)).ok()? - start;
    Some((start, length.max(i64::from(end_ns > start_ns))))
}
enum Input {
    Start(String),
    Codec(Vec<u8>),
    Segment(Result<StreamTime, CaptionFailure>),
    Flush,
    Packet(SubtitlePacket, bool),
    Eos(u32),
}
struct Envelope {
    input: Input,
    packet_bytes: usize,
    codec_bytes: usize,
}
#[derive(Default)]
struct Transfer {
    packet_bytes: AtomicUsize,
    codec_bytes: AtomicUsize,
    slots: AtomicUsize,
    high_bytes: AtomicUsize,
    high_slots: AtomicUsize,
    failure: AtomicUsize,
    closed: AtomicBool,
}
impl Transfer {
    fn fail(&self, n: usize) {
        let _ = self
            .failure
            .compare_exchange(0, n, Ordering::AcqRel, Ordering::Relaxed);
    }
    fn error(&self) -> Result<(), CaptionFailure> {
        match self.failure.load(Ordering::Acquire) {
            0 => Ok(()),
            1 => Err(CaptionFailure::ResourceLimit("callback slots/packet bytes")),
            2 => Err(CaptionFailure::InvalidData(
                "native buffer/caps/map/timestamp",
            )),
            3 => Err(CaptionFailure::IdentityMismatch),
            4 => Err(CaptionFailure::ResourceLimit("native bus/branches")),
            7 => Err(CaptionFailure::ResourceLimit("native codec bytes")),
            _ => Err(CaptionFailure::Native(
                "graph setup/decoder rejection".into(),
            )),
        }
    }
    fn reserve(counter: &AtomicUsize, amount: usize, cap: usize) -> bool {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(amount).filter(|n| *n <= cap)
            })
            .is_ok()
    }
    /// Makes room BEFORE packet or header bytes are copied. A film can bring hundreds of lines
    /// while the reader is held up, so the film waits for it. False: too large, or the scan ended.
    fn admit(&self, pb: usize, cb: usize) -> bool {
        if pb > MAX_QUEUE_BYTES || cb > MAX_CODEC {
            return false;
        }
        while !self.closed.load(Ordering::Acquire) {
            if Self::reserve(&self.packet_bytes, pb, MAX_QUEUE_BYTES) {
                if Self::reserve(&self.codec_bytes, cb, MAX_CODEC) {
                    if Self::reserve(&self.slots, 1, 64) {
                        return true;
                    }
                    self.codec_bytes.fetch_sub(cb, Ordering::AcqRel);
                }
                self.packet_bytes.fetch_sub(pb, Ordering::AcqRel);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }
    /// Lets a waiting film go. Needed before the pipeline can stop.
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
    fn send(
        &self,
        tx: &SyncSender<Envelope>,
        pb: usize,
        cb: usize,
        build: impl FnOnce() -> Option<Input>,
    ) {
        if !self.admit(pb, cb) {
            self.fail(1);
            return;
        }
        self.high_bytes
            .fetch_max(self.packet_bytes.load(Ordering::Acquire), Ordering::Relaxed);
        self.high_slots
            .fetch_max(self.slots.load(Ordering::Acquire), Ordering::Relaxed);
        if let Some(input) = build() {
            if let Err(e) = tx.try_send(Envelope {
                input,
                packet_bytes: pb,
                codec_bytes: cb,
            }) {
                let e = match e {
                    std::sync::mpsc::TrySendError::Full(e)
                    | std::sync::mpsc::TrySendError::Disconnected(e) => e,
                };
                self.release(&e);
                self.fail(1);
            }
        } else {
            self.packet_bytes.fetch_sub(pb, Ordering::AcqRel);
            self.codec_bytes.fetch_sub(cb, Ordering::AcqRel);
            self.slots.fetch_sub(1, Ordering::AcqRel);
            self.fail(2);
        }
    }
    fn event(&self, tx: &SyncSender<Envelope>, input: Input) {
        self.send(tx, 0, 0, || Some(input));
    }
    fn release(&self, e: &Envelope) {
        self.packet_bytes
            .fetch_sub(e.packet_bytes, Ordering::AcqRel);
        self.codec_bytes.fetch_sub(e.codec_bytes, Ordering::AcqRel);
        self.slots.fetch_sub(1, Ordering::AcqRel);
    }
}
#[derive(Default)]
struct Completion {
    started: bool,
    segment: Option<StreamTime>,
    packets: u64,
    selected_eos: Option<u32>,
    pipeline_eos: Option<u32>,
    collection: bool,
    /// Why a line was left out. Matters only when no line is left.
    refused: Option<CaptionFailure>,
}
impl Completion {
    fn verify(&self, t: &Transfer, clock: bool) -> Result<(u32, u32), CaptionFailure> {
        t.error()?;
        if self.packets == 0
            && let Some(error) = &self.refused
        {
            return Err(error.clone());
        }
        let selected = self
            .selected_eos
            .ok_or(CaptionFailure::InvalidData("missing selected EOS"))?;
        let pipeline = self
            .pipeline_eos
            .ok_or(CaptionFailure::InvalidData("missing pipeline EOS"))?;
        if !self.collection
            || !self.started
            || self.segment.is_none()
            || selected != pipeline
            || t.slots.load(Ordering::Acquire) != 0
            || clock
        {
            return Err(CaptionFailure::InvalidData(
                "incomplete/mismatched drain proof",
            ));
        }
        Ok((selected, pipeline))
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mp4AvKind {
    Avc,
    Aac,
}

impl Mp4AvKind {
    fn from_caps(caps: &gst::CapsRef) -> Option<Self> {
        if !caps.is_fixed() || caps.features(0)?.is_any() {
            return None;
        }
        let s = caps.structure(0)?;
        match s.name().as_str() {
            "video/x-h264" if s.get::<&str>("stream-format") == Ok("avc") => Some(Self::Avc),
            "audio/mpeg"
                if s.get::<i32>("mpegversion") == Ok(4)
                    && s.get::<&str>("stream-format") == Ok("raw") =>
            {
                Some(Self::Aac)
            }
            _ => None,
        }
    }
}

// Samples::open has already authenticated the selected native tx3g track.
// Other subtitle, attachment, metadata and unknown streams keep the full scan.
fn mp4_av_tracks(
    collection: &[(String, String)],
    selected: &str,
) -> Option<Vec<(String, Mp4AvKind)>> {
    let mut seen = std::collections::HashSet::new();
    let mut tracks = Vec::new();
    let mut found = false;
    for (id, caps) in collection {
        if id.is_empty() || !seen.insert(id) {
            return None;
        }
        let caps = caps.parse::<gst::Caps>().ok()?;
        if id == selected {
            found = matches!(
                caption_input(&caps),
                Ok(CaptionInput::Raw(crate::timed_text::RawTextFormat::Utf8))
            );
        } else {
            tracks.push((id.clone(), Mp4AvKind::from_caps(&caps)?));
        }
    }
    (found
        && tracks.iter().any(|(_, k)| *k == Mp4AvKind::Avc)
        && tracks.iter().any(|(_, k)| *k == Mp4AvKind::Aac))
    .then_some(tracks)
}

// urisourcebin exposes the pad before its sticky events. The first serialized
// stream-start identifies it before the sink enters PAUSED and snapshots
// num-buffers. A real EOS flow from that sink lets qtdemux skip its A/V bytes.
// All selected text and metadata events still follow their normal path.
fn arm_mp4_sink(
    pad: &gst::Pad,
    sink: &gst::Element,
    tracks: Arc<Vec<(String, Mp4AvKind)>>,
    transfer: Arc<Transfer>,
) {
    sink.set_locked_state(true);
    let sink = sink.downgrade();
    let binding = std::sync::OnceLock::new();
    let confirmed = AtomicBool::new(false);
    let observed = gst::PadProbeType::EVENT_DOWNSTREAM
        | gst::PadProbeType::BUFFER
        | gst::PadProbeType::BUFFER_LIST;
    pad.add_probe(observed, move |_, info| {
        let Some(event) = info.event() else {
            if !confirmed.load(Ordering::Acquire) && !matches!(binding.get(), Some(None)) {
                transfer.fail(3);
            }
            return gst::PadProbeReturn::Ok;
        };
        match event.view() {
            gst::EventView::StreamStart(start) => {
                let kind = tracks
                    .iter()
                    .find(|(id, _)| id == start.stream_id())
                    .map(|(_, kind)| *kind);
                if binding.set(kind).is_err() {
                    transfer.fail(3);
                    return gst::PadProbeReturn::Ok;
                }
                let Some(sink) = sink.upgrade() else {
                    return gst::PadProbeReturn::Remove;
                };
                if kind.is_some() {
                    sink.set_property("num-buffers", 1i32);
                }
                sink.set_locked_state(false);
                if sink.sync_state_with_parent().is_err() {
                    transfer.fail(5);
                }
            }
            gst::EventView::Caps(caps) => match binding.get() {
                Some(Some(kind)) if Mp4AvKind::from_caps(caps.caps()) == Some(*kind) => {
                    confirmed.store(true, Ordering::Release);
                }
                Some(None) => {}
                _ => transfer.fail(3),
            },
            _ => {}
        }
        gst::PadProbeReturn::Ok
    });
}

struct Graph {
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    rx: Receiver<Envelope>,
    transfer: Arc<Transfer>,
    bus_pending: Arc<AtomicUsize>,
    pads: Arc<AtomicUsize>,
    decoders: Arc<AtomicUsize>,
    bytes: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
    typefind_hold: player_video::TypefindHold,
}
impl Drop for Graph {
    fn drop(&mut self) {
        self.transfer.close();
        self.typefind_hold.close(&self.pipeline);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
impl Graph {
    fn new(
        source: &CaptionSource,
        selected: &CaptionStream,
        codec_limit: usize,
        mp4_tracks: Option<Arc<Vec<(String, Mp4AvKind)>>>,
        iso_major_brand: bool,
    ) -> Result<Self, CaptionFailure> {
        if selected.container.is_some() {
            return Err(CaptionFailure::Unsupported(
                "container captions do not have a native scan binding",
            ));
        }
        let pipeline = gst::Pipeline::new();
        pipeline.use_clock(None::<&gst::Clock>);
        let transfer = Arc::new(Transfer::default());
        let bytes = Arc::new(AtomicU64::new(0));
        let reads = Arc::new(AtomicU64::new(0));
        let decoders = Arc::new(AtomicUsize::new(0));
        let (bb, rr, dd, fail) = (
            bytes.clone(),
            reads.clone(),
            decoders.clone(),
            transfer.clone(),
        );
        let typefind_hold = player_video::TypefindHold::new();
        let hold = typefind_hold.clone();
        pipeline.connect_deep_element_added(move |_, sub_bin, e| {
            hold.observe(sub_bin, e);
            let Some(f) = e.factory() else { return };
            if f.klass().contains("Decoder") {
                dd.fetch_add(1, Ordering::Relaxed);
                fail.fail(5);
            }
            if matches!(f.name().as_str(), "queue" | "queue2" | "multiqueue") {
                e.set_property("max-size-buffers", 32u32);
                e.set_property("max-size-bytes", 1024 * 1024u32);
                e.set_property("max-size-time", 250_000_000u64);
                if f.name() == "multiqueue" {
                    e.set_property("extra-size-buffers", 0u32);
                    e.set_property("extra-size-bytes", 0u32);
                    e.set_property("extra-size-time", 0u64);
                }
            }
            if f.name() == "filesrc" {
                let (b, r) = (bb.clone(), rr.clone());
                if let Some(pad) = e.static_pad("src") {
                    pad.add_probe(gst::PadProbeType::BUFFER, move |_, i| {
                        if let Some(buf) = i.buffer() {
                            b.fetch_add(buf.size() as u64, Ordering::Relaxed);
                            r.fetch_add(1, Ordering::Relaxed);
                        }
                        gst::PadProbeReturn::Ok
                    });
                }
            }
        });
        let uri = crate::session::local_file_uri(&source.path).map_err(native)?;
        let src = gst::ElementFactory::make("urisourcebin")
            .property("uri", uri.as_str())
            .property("parse-streams", true)
            .property("buffer-size", 2 * 1024 * 1024i32)
            .property("buffer-duration", 250_000_000i64)
            .build()
            .map_err(native)?;
        if mp4_tracks.is_some() && iso_major_brand {
            // Both immediate children read the file container. Elementary stream
            // parsers nested below the demuxer still determine their own caps.
            let source_bin = src
                .downcast_ref::<gst::Bin>()
                .ok_or_else(|| native("URI source is not a bin"))?;
            source_bin.connect_element_added(|_, child| {
                let Some(factory) = child.factory() else {
                    return;
                };
                let caps_property = match factory.name().as_str() {
                    "typefind" => "force-caps",
                    "parsebin" => "sink-caps",
                    _ => return,
                };
                let caps = gst::Caps::builder("video/quicktime")
                    .field("variant", "iso")
                    .build();
                child.set_property(caps_property, &caps);
            });
        }
        let (tx, rx) = sync_channel(64);
        let pads = Arc::new(AtomicUsize::new(0));
        let found = Arc::new(AtomicBool::new(false));
        let expected_caps = selected.caps.parse::<gst::Caps>().map_err(native)?;
        let weak = pipeline.downgrade();
        let (count, t, expected) = (pads.clone(), transfer.clone(), selected.clone());
        src.connect_pad_added(move |_, pad| {
            if count.fetch_add(1, Ordering::Relaxed) >= 128 {
                t.fail(4);
                return;
            }
            let Some(p) = weak.upgrade() else {
                t.fail(5);
                return;
            };
            attach_probe_bounded(
                pad,
                tx.clone(),
                t.clone(),
                expected.clone(),
                found.clone(),
                expected_caps.clone(),
                codec_limit,
            );
            let built = (|| {
                let q = gst::ElementFactory::make("queue")
                    .property("max-size-buffers", 8u32)
                    .property("max-size-bytes", 1024 * 1024u32)
                    .property("max-size-time", 250_000_000u64)
                    .build()?;
                let sink = gst::ElementFactory::make("fakesink")
                    .property("sync", false)
                    .property("async", false)
                    .property("enable-last-sample", false)
                    .build()?;
                if let Some(tracks) = &mp4_tracks {
                    arm_mp4_sink(pad, &sink, tracks.clone(), t.clone());
                }
                p.add_many([&q, &sink])?;
                q.link(&sink)?;
                pad.link(
                    &q.static_pad("sink")
                        .ok_or_else(|| gst::glib::bool_error!("queue pad"))?,
                )
                .map_err(|_| gst::glib::bool_error!("parse pad link"))?;
                if mp4_tracks.is_none() {
                    sink.sync_state_with_parent()?;
                }
                q.sync_state_with_parent()?;
                Ok::<(), gst::glib::BoolError>(())
            })();
            if built.is_err() {
                t.fail(5);
            }
        });
        pipeline.add(&src).map_err(native)?;
        let bus = pipeline.bus().ok_or_else(|| native("scan bus absent"))?;
        let bus_pending = Arc::new(AtomicUsize::new(0));
        let (pending, t) = (bus_pending.clone(), transfer.clone());
        bus.set_sync_handler(move |_, m| {
            if m.type_() == gst::MessageType::Error {
                t.fail(6);
            }
            if Transfer::reserve(&pending, 1, 256) {
                gst::BusSyncReply::Pass
            } else {
                t.fail(4);
                gst::BusSyncReply::Drop
            }
        });
        Ok(Self {
            pipeline,
            bus,
            rx,
            transfer,
            bus_pending,
            pads,
            decoders,
            bytes,
            reads,
            typefind_hold,
        })
    }
    fn stop(&self) -> Result<(), CaptionFailure> {
        self.transfer.close();
        self.pipeline.set_state(gst::State::Null).map_err(native)?;
        let (result, current, _) = self.pipeline.state(gst::ClockTime::from_seconds(1));
        result.map_err(native)?;
        if current != gst::State::Null {
            return Err(CaptionFailure::Timeout);
        }
        Ok(())
    }
}

fn attach_probe_bounded(
    pad: &gst::Pad,
    tx: SyncSender<Envelope>,
    t: Arc<Transfer>,
    expected: CaptionStream,
    found: Arc<AtomicBool>,
    expected_caps: gst::Caps,
    codec_limit: usize,
) {
    let selected = AtomicBool::new(false);
    let seen_start = AtomicBool::new(false);
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::BUFFER_LIST
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH,
        move |_, i| {
            if !seen_start.load(Ordering::Acquire)
                && (i.buffer().is_some() || i.buffer_list().is_some())
            {
                t.fail(2);
            }
            if selected.load(Ordering::Acquire) && i.buffer_list().is_some() {
                t.fail(2);
            }
            if let Some(b) = i.buffer().filter(|_| selected.load(Ordering::Acquire)) {
                if b.size() == 0 {
                    return gst::PadProbeReturn::Ok;
                }
                if b.size() > MAX_PACKET
                    || b.flags()
                        .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY)
                {
                    t.fail(2);
                    return gst::PadProbeReturn::Ok;
                }
                t.send(&tx, b.size(), 0, || {
                    // MKV leaves the length out where it is zero.
                    let duration = b.duration().unwrap_or_default().nseconds();
                    let pts = b.pts()?.nseconds();
                    let (pts_ms, duration_ms) =
                        cue_ms(pts.into(), u128::from(pts) + u128::from(duration))?;
                    let data = b.map_readable().ok()?.as_slice().to_vec();
                    Some(Input::Packet(
                        SubtitlePacket {
                            data,
                            pts_ms,
                            duration_ms,
                        },
                        b.flags().contains(gst::BufferFlags::DISCONT),
                    ))
                });
            }
            if let Some(e) = i.event() {
                match e.view() {
                    gst::EventView::StreamStart(s) => {
                        if seen_start.swap(true, Ordering::AcqRel) {
                            t.fail(3);
                        }
                        if s.stream_id() == expected.native_id {
                            if selected.swap(true, Ordering::AcqRel)
                                || found.swap(true, Ordering::AcqRel)
                            {
                                t.fail(3);
                            }
                            t.event(&tx, Input::Start(s.stream_id().to_string()));
                        } else if selected.load(Ordering::Acquire) {
                            t.fail(3);
                        }
                    }
                    _ if !selected.load(Ordering::Acquire) => {}
                    gst::EventView::Caps(c) => {
                        if c.caps() != expected_caps.as_ref() {
                            t.fail(3);
                            return gst::PadProbeReturn::Ok;
                        }
                        match expected.input(c.caps()) {
                            Ok(CaptionInput::Ass | CaptionInput::Ssa) => {
                                // ASS/SSA always require their actual codec_data.
                                // The raw-text header is never a fallback here.
                                let codec = c
                                    .caps()
                                    .structure(0)
                                    .and_then(|s| s.get::<gst::Buffer>("codec_data").ok())
                                    .filter(|b| {
                                        b.size() > 0 && b.size() <= codec_limit.min(MAX_CODEC)
                                    });
                                if let Some(b) = codec {
                                    t.send(&tx, 0, b.size(), || {
                                        b.map_readable()
                                            .ok()
                                            .map(|m| Input::Codec(m.as_slice().to_vec()))
                                    });
                                } else {
                                    t.fail(2);
                                }
                            }
                            Ok(CaptionInput::Raw(_)) => {
                                let header = crate::timed_text::DEFAULT_ASS_HEADER;
                                if header.len() > codec_limit.min(MAX_CODEC) {
                                    t.fail(7);
                                } else {
                                    // Reserve the actual fixed header bytes
                                    // before the bounded owned callback copy.
                                    t.send(&tx, 0, header.len(), || {
                                        Some(Input::Codec(header.to_vec()))
                                    });
                                }
                            }
                            Err(_) => t.fail(2),
                        }
                    }
                    gst::EventView::Segment(s) => {
                        t.event(&tx, Input::Segment(StreamTime::from_segment(s.segment())));
                    }
                    gst::EventView::FlushStart(_) | gst::EventView::FlushStop(_) => {
                        t.event(&tx, Input::Flush)
                    }
                    gst::EventView::Eos(_) => t.event(&tx, Input::Eos(e.seqnum().into_glib())),
                    _ => {}
                }
            }
            gst::PadProbeReturn::Ok
        },
    );
}
// Preserve the existing SFNT rules. WOFF1 structure, decoded extent and bounded
// compressed-stream validation belong to the shared safe admission helper.
fn woff2_digest(data: &[u8]) -> Result<[u8; 32], CaptionFailure> {
    let mut checksum = gst::glib::Checksum::new(gst::glib::ChecksumType::Sha256)
        .ok_or_else(|| native("font SHA-256 initialization"))?;
    checksum.update(data);
    checksum
        .digest()
        .try_into()
        .map_err(|_| native("font SHA-256 digest size"))
}

struct PendingWoff2 {
    index: usize,
    binding: font_cache::EncodedFont,
    encoded: gst::Buffer,
    peak: usize,
}

#[derive(Default)]
struct AttachmentIngress {
    // Native global TAGs can repeat. Compare encoded identity before preparing.
    references: Vec<(usize, [u8; 32])>,
    pending: Vec<PendingWoff2>,
    pending_bytes: usize,
    reserved_bytes: usize,
    retained_bytes: usize,
    inline: Vec<(usize, font_cache::EncodedFont)>,
    /// Why the first font that could not be used was left out.
    skipped: Option<CaptionFailure>,
}

pub(super) fn validate_font(data: &[u8]) -> Result<(), CaptionFailure> {
    if data.len() < 12 || !matches!(&data[..4], b"\0\x01\0\0" | b"OTTO") {
        return Err(CaptionFailure::Unsupported(
            "font requires validated TTF/OTF SFNT container",
        ));
    }
    let count = u16::from_be_bytes([data[4], data[5]]) as usize;
    let end = 12usize
        .checked_add(
            count
                .checked_mul(16)
                .ok_or(CaptionFailure::InvalidData("font table directory"))?,
        )
        .filter(|end| *end <= data.len())
        .ok_or(CaptionFailure::InvalidData("font table directory"))?;
    if count == 0 || count > 4096 {
        return Err(CaptionFailure::InvalidData("font table count"));
    }
    let mut tags = std::collections::HashSet::new();
    for entry in data[12..end].as_chunks::<16>().0 {
        let tag: [u8; 4] = entry[..4]
            .try_into()
            .map_err(|_| CaptionFailure::InvalidData("font table tag"))?;
        let offset = u32::from_be_bytes(
            entry[8..12]
                .try_into()
                .map_err(|_| CaptionFailure::InvalidData("font table offset"))?,
        ) as usize;
        let len = u32::from_be_bytes(
            entry[12..16]
                .try_into()
                .map_err(|_| CaptionFailure::InvalidData("font table length"))?,
        ) as usize;
        if !tags.insert(tag)
            || offset.checked_add(len).is_none_or(|n| n > data.len())
            || (len > 0 && offset < end)
        {
            return Err(CaptionFailure::InvalidData("font table bounds/duplicate"));
        }
    }
    if [*b"head", *b"cmap", *b"name", *b"maxp"]
        .iter()
        .any(|tag| !tags.contains(tag))
    {
        return Err(CaptionFailure::InvalidData("font required SFNT tables"));
    }
    Ok(())
}
/// A large film on a slow disk takes minutes to read. Only a standstill is a fault.
pub(super) const STANDSTILL: Duration = Duration::from_secs(15);

fn check_scan(cancel: &CaptionCancellation, deadline: Instant) -> Result<(), CaptionFailure> {
    if cancel.is_cancelled() {
        Err(CaptionFailure::Cancelled)
    } else if Instant::now() >= deadline {
        Err(CaptionFailure::Timeout)
    } else {
        Ok(())
    }
}
impl CaptionScan {
    fn drain(
        &mut self,
        g: &Graph,
        c: &mut Completion,
        cancel: &CaptionCancellation,
        deadline: Instant,
        tx3g: &mut Option<tx3g_samples::Samples>,
    ) -> Result<(), CaptionFailure> {
        // One bounded chunk, then the outer loop checks cancellation/deadline.
        for _ in 0..64 {
            let Ok(e) = g.rx.try_recv() else { break };
            g.transfer.release(&e);
            match e.input {
                Input::Start(id) => {
                    if c.started || id != self.identity.selected.native_id {
                        return Err(CaptionFailure::IdentityMismatch);
                    }
                    c.started = true;
                }
                Input::Codec(codec) => {
                    if codec.len() > self.codec_limit {
                        return Err(CaptionFailure::ResourceLimit("aggregate codec budget"));
                    }
                    if !c.started || (!self.codec.is_empty() && self.codec != codec) {
                        return Err(CaptionFailure::InvalidData("changed/misordered codec"));
                    }
                    if matches!(self.input, CaptionInput::Raw(_))
                        && codec.as_slice() != crate::timed_text::DEFAULT_ASS_HEADER
                    {
                        return Err(CaptionFailure::InvalidData("raw-text synthetic header"));
                    }
                    if self.codec.is_empty() {
                        self.log
                            .as_mut()
                            .ok_or(CaptionFailure::CorruptLog)?
                            .metadata(&codec)?;
                        self.codec = codec;
                    }
                }
                Input::Segment(mapping) => {
                    if c.segment.is_some() || !c.started || self.codec.is_empty() {
                        return Err(CaptionFailure::InvalidData(
                            "noninitial/discontinuous segment",
                        ));
                    }
                    c.segment = Some(mapping?);
                }
                Input::Flush => {
                    return Err(CaptionFailure::InvalidData("flush during from-start scan"));
                }
                Input::Packet(packet, discont) => {
                    if c.segment.is_none()
                        || c.selected_eos.is_some()
                        || (discont && c.packets != 0)
                    {
                        return Err(CaptionFailure::InvalidData(
                            "misordered/discontinuous packet",
                        ));
                    }
                    if packet.duration_ms == 0 {
                        // Such a line is never on the screen. It must not cost all the others.
                        if let Some(samples) = tx3g {
                            samples.styles(&packet.data, &|| check_scan(cancel, deadline))?;
                        }
                        continue;
                    }
                    let packet = c
                        .segment
                        .ok_or(CaptionFailure::InvalidData("missing caption segment"))?
                        .normalize(packet)?;
                    // Conversion is owner work, never a native callback task.
                    // Every mode then uses the unchanged ASS log/packet path.
                    let packet = match self.input {
                        CaptionInput::Ass => Ok(packet),
                        CaptionInput::Ssa => ssa_packet::normalize_packet(packet, cancel),
                        CaptionInput::Raw(format) => if let Some(samples) = tx3g {
                            let spans =
                                samples.styles(&packet.data, &|| check_scan(cancel, deadline))?;
                            crate::timed_text::encode_tx3g(&packet, c.packets, &spans, cancel)
                        } else {
                            crate::timed_text::encode_packet(&packet, c.packets, format, cancel)
                        }
                        .or_else(|error| match error {
                            CaptionFailure::Cancelled => Err(error),
                            _ => {
                                crate::timed_text::encode_plain(&packet, c.packets, format, cancel)
                            }
                        }),
                    };
                    // One odd line must not cost all the others.
                    let packet = match packet.and_then(|p| validate_packet(&p).map(|()| p)) {
                        Ok(packet) => packet,
                        Err(error @ CaptionFailure::InvalidData(_)) => {
                            c.refused = Some(error);
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    self.log
                        .as_mut()
                        .ok_or(CaptionFailure::CorruptLog)?
                        .packet(c.packets, &packet)?;
                    c.packets = c
                        .packets
                        .checked_add(1)
                        .ok_or(CaptionFailure::ResourceLimit("packet ordinal"))?;
                }
                Input::Eos(seq) => {
                    if c.segment.is_none() || c.selected_eos.replace(seq).is_some() {
                        return Err(CaptionFailure::InvalidData("misordered selected EOS"));
                    }
                }
            }
        }
        g.transfer.error()
    }

    fn tags_checked(
        &mut self,
        tags: &gst::TagListRef,
        ingress: &mut AttachmentIngress,
        mut cache: Option<&mut font_cache::FontCacheScan<'_>>,
        check: impl Fn() -> Result<(), CaptionFailure>,
    ) -> Result<(), CaptionFailure> {
        for (index, value) in tags.iter_tag::<gst::tags::Attachment>().enumerate() {
            check()?;
            let result = if index < 64 {
                self.attachment(&value.get(), ingress, cache.as_deref_mut(), &check)
            } else {
                Err(CaptionFailure::ResourceLimit("attachment values per TAG"))
            };
            check()?;
            match result {
                // Without this font the text still shows, in another one.
                Err(
                    odd @ (CaptionFailure::Unsupported(_)
                    | CaptionFailure::InvalidData(_)
                    | CaptionFailure::ResourceLimit(_)),
                ) => ingress.skipped = ingress.skipped.take().or(Some(odd)),
                result => result?,
            }
        }
        check()
    }
    fn attachment(
        &mut self,
        sample: &gst::Sample,
        ingress: &mut AttachmentIngress,
        mut cache: Option<&mut font_cache::FontCacheScan<'_>>,
        check: &impl Fn() -> Result<(), CaptionFailure>,
    ) -> Result<(), CaptionFailure> {
        let info = sample
            .info()
            .ok_or(CaptionFailure::InvalidData("attachment info missing"))?;
        let name = info.get::<String>("filename").ok();
        let mime = info
            .get::<String>("mimetype")
            .map_err(|_| CaptionFailure::InvalidData("attachment MIME missing"))?;
        if name.as_ref().is_some_and(|name| name.len() > 4096) || mime.len() > 4096 {
            return Err(CaptionFailure::ResourceLimit("attachment metadata"));
        }
        let mime_type = mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        // A legacy raw-font suffix is a hint only for neutral MIME.
        // Existing signature, directory and resource checks still apply.
        let neutral_sfnt = mime_type == "application/octet-stream"
            && name.as_ref().is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower.ends_with(".ttf") || lower.ends_with(".otf")
            });
        let sfnt_mime = neutral_sfnt
            || matches!(
                mime_type.as_str(),
                "application/x-truetype-font"
                    | "application/x-font-ttf"
                    | "application/vnd.ms-opentype"
                    | "application/x-font-opentype"
                    | "font/ttf"
                    | "font/otf"
                    | "application/font-sfnt"
            );
        let woff_mime = matches!(
            mime_type.as_str(),
            "font/woff"
                | "application/font-woff"
                | "application/x-font-woff"
                | "application/woff"
                | "application/x-woff"
        );
        let woff2_mime = matches!(
            mime_type.as_str(),
            "font/woff2"
                | "application/font-woff2"
                | "application/x-font-woff2"
                | "application/woff2"
                | "application/x-woff2"
        );
        let is_font = sfnt_mime || woff_mime || woff2_mime;
        let font_mime = mime_type.starts_with("font/")
            || mime_type.starts_with("application/font-")
            || mime_type.starts_with("application/x-font-")
            || mime_type.starts_with("application/x-truetype")
            || mime_type.starts_with("application/x-opentype")
            || mime_type.starts_with("application/woff")
            || mime_type.starts_with("application/x-woff")
            || mime_type == "application/vnd.ms-fontobject";
        // Typed font MIME is authoritative even without a recognizable
        // suffix; a neutral raw-font hint never overrides that MIME.
        if !is_font && font_mime {
            return Err(CaptionFailure::Unsupported("font MIME/format"));
        }
        let name = name.ok_or(CaptionFailure::InvalidData("attachment filename missing"))?;
        if !is_font {
            let lower = name.to_ascii_lowercase();
            if [".ttf", ".otf", ".woff", ".woff2"]
                .iter()
                .any(|s| lower.ends_with(s))
            {
                return Err(CaptionFailure::Unsupported("font MIME/format"));
            }
            return Ok(());
        }
        let b = sample
            .buffer_owned()
            .ok_or(CaptionFailure::InvalidData("attachment buffer missing"))?;
        if b.size() == 0 || b.size() > MAX_FONT {
            return Err(CaptionFailure::ResourceLimit("attachment bytes"));
        }
        let map = b.map_readable().map_err(native)?;
        let data = map.as_slice();
        if woff_mime != data.starts_with(b"wOFF") || woff2_mime != data.starts_with(b"wOF2") {
            return Err(CaptionFailure::Unsupported("font MIME/format"));
        }
        if sfnt_mime {
            validate_font(data)?;
        }
        let digest = if woff2_mime {
            let digest = woff2_digest(data)?;
            check()?;
            if ingress.references.iter().any(|&(_, prior)| prior == digest) {
                return Ok(());
            }
            Some(digest)
        } else {
            if self.fonts.iter().enumerate().any(|(index, font)| {
                font.data == data && !ingress.references.iter().any(|&(prior, _)| prior == index)
            }) {
                return Ok(());
            }
            None
        };
        if self.fonts.len() >= MAX_FONTS {
            return Err(CaptionFailure::ResourceLimit("attachment aggregate"));
        }
        let encoded = digest.and_then(|digest| font_cache::EncodedFont::from_wrapper(data, digest));
        let can_defer = cache.as_ref().is_some_and(|cache| cache.can_defer()) && encoded.is_some();
        let checkpoint =
            || check().map_err(|_| FontAdmissionError::InvalidData("WOFF2 interrupted"));
        let known_peak = if can_defer {
            let estimated = woff2_untransformed_extent(data, checkpoint);
            check()?;
            estimated
                .ok()
                .flatten()
                .and_then(|size| size.checked_add(data.len()))
        } else {
            None
        };
        let mut remaining = self
            .font_limit
            .checked_sub(ingress.retained_bytes)
            .ok_or(CaptionFailure::ResourceLimit("attachment aggregate"))?;
        if !ingress.pending.is_empty() {
            let needed = if digest.is_some() {
                known_peak.unwrap_or(remaining.min(MAX_FONT))
            } else {
                font_cost(data).map_err(font_failure)?
            };
            if needed > remaining.saturating_sub(ingress.reserved_bytes) {
                let scope = cache.as_deref_mut().ok_or(CaptionFailure::CorruptLog)?;
                // Finish earlier WOFF2 fonts under their existing reservations
                // before evaluating the new attachment's ordinary allowance.
                self.prepare_pending_woff2(ingress, scope, None, check)?;
                remaining = self
                    .font_limit
                    .checked_sub(ingress.retained_bytes)
                    .ok_or(CaptionFailure::ResourceLimit("attachment aggregate"))?;
            }
        }
        let peak = known_peak.unwrap_or(remaining.min(MAX_FONT));
        let deferred = can_defer
            && peak > data.len()
            && peak <= remaining.saturating_sub(ingress.reserved_bytes);
        let prepared = if deferred {
            Ok((Some(Vec::new()), 0))
        } else if digest.is_some() {
            match cache.as_deref() {
                Some(cache) => cache.normalize_direct(data, remaining, checkpoint),
                None => prepare_woff2(data, remaining, checkpoint).map(|font| font.sfnt),
            }
            .map(|sfnt| {
                let retained = sfnt.len();
                (Some(sfnt), retained)
            })
        } else {
            admit_font(data, remaining).map(|cost| (None, cost))
        }
        .map_err(font_failure);
        // Preserve the caller's typed cancellation or deadline error.
        check()?;
        let (prepared, retained) = prepared?;
        let sample_caps = sample.caps().map(|c| c.to_string()).unwrap_or_default();
        if sample_caps.len() > 4096 {
            return Err(CaptionFailure::ResourceLimit("attachment caps"));
        }
        let log = self.log.as_mut().ok_or(CaptionFailure::CorruptLog)?;
        log.font_reference(data)?;
        for field in [name.as_bytes(), mime.as_bytes(), sample_caps.as_bytes()] {
            log.metadata(field)?;
        }
        let index = self.fonts.len();
        self.fonts.push(CaptionFont {
            name,
            mime,
            sample_caps,
            data: prepared.unwrap_or_else(|| data.to_vec()),
        });
        ingress.retained_bytes += retained;
        if let Some(digest) = digest {
            ingress.references.push((index, digest));
            if let Some(binding) = encoded {
                if deferred {
                    ingress.pending_bytes += data.len();
                    ingress.reserved_bytes += peak;
                    ingress.pending.push(PendingWoff2 {
                        index,
                        binding,
                        encoded: b.clone(),
                        peak,
                    });
                } else if cache.is_some() {
                    ingress.inline.push((index, binding));
                }
            }
        }
        Ok(())
    }

    fn prepare_pending_woff2(
        &mut self,
        ingress: &mut AttachmentIngress,
        cache: &mut font_cache::FontCacheScan<'_>,
        cache_deadline: Option<Instant>,
        check: &impl Fn() -> Result<(), CaptionFailure>,
    ) -> Result<(), CaptionFailure> {
        for font in std::mem::take(&mut ingress.pending) {
            check()?;
            ingress.pending_bytes -= font.encoded.size();
            let available = self
                .font_limit
                .checked_sub(ingress.retained_bytes)
                .and_then(|available| available.checked_sub(ingress.pending_bytes))
                .ok_or(CaptionFailure::ResourceLimit("attachment aggregate"))?
                .min(font.peak);
            let map = font.encoded.map_readable().map_err(native)?;
            let checkpoint =
                || check().map_err(|_| FontAdmissionError::InvalidData("WOFF2 interrupted"));
            let sfnt = match cache_deadline {
                Some(deadline) => cache.prepare(
                    map.as_slice(),
                    font.binding,
                    available,
                    deadline,
                    checkpoint,
                ),
                None => cache
                    .normalize_direct(map.as_slice(), available, checkpoint)
                    .map(|bytes| (bytes, true)),
            };
            check()?;
            let (sfnt, publish) = match sfnt {
                Ok(font) => font,
                Err(odd) => {
                    // Its entry stays empty until all fonts are in, so that the others keep
                    // their numbers.
                    ingress.skipped = ingress.skipped.take().or(Some(font_failure(odd)));
                    continue;
                }
            };
            ingress.retained_bytes += sfnt.len();
            self.fonts[font.index].data = sfnt;
            if publish {
                ingress.inline.push((font.index, font.binding));
            }
        }
        ingress.reserved_bytes = 0;
        Ok(())
    }

    pub(super) fn scan_native(
        &mut self,
        cancel: &CaptionCancellation,
        mut cache: Option<font_cache::FontCacheScan<'_>>,
    ) -> Result<CaptionEvidence, CaptionFailure> {
        if cancel.is_cancelled() {
            return Err(CaptionFailure::Cancelled);
        }
        let deadline = Cell::new(Instant::now() + STANDSTILL);
        let check = || check_scan(cancel, deadline.get());
        let mut tx3g = if self.input == CaptionInput::Raw(crate::timed_text::RawTextFormat::Utf8) {
            tx3g_samples::Samples::open(
                &self.source.path,
                &self.identity.selected.native_id,
                &check,
            )?
        } else {
            None
        };
        let mp4_tracks = tx3g
            .as_ref()
            .and_then(|_| mp4_av_tracks(&self.source.collection, &self.identity.selected.native_id))
            .map(Arc::new);
        let g = Graph::new(
            &self.source,
            &self.identity.selected,
            self.codec_limit,
            mp4_tracks,
            tx3g.as_ref()
                .is_some_and(tx3g_samples::Samples::has_iso_major_brand),
        )?;
        let mut c = Completion::default();
        let mut collection = None;
        let mut attachments = AttachmentIngress::default();
        let playing = g
            .typefind_hold
            .state_change(|| g.pipeline.set_state(gst::State::Playing));
        playing.map_err(native)?;
        let mut seen = (0, 0);
        loop {
            let now = (g.bytes.load(Ordering::Relaxed), c.packets);
            if now != seen {
                seen = now;
                deadline.set(Instant::now() + STANDSTILL);
            }
            check()?;
            self.drain(&g, &mut c, cancel, deadline.get(), &mut tx3g)?;
            for _ in 0..256 {
                let Some(m) = g.bus.pop() else { break };
                g.bus_pending.fetch_sub(1, Ordering::AcqRel);
                match m.view() {
                    gst::MessageView::Error(e) => return Err(native(e.error())),
                    gst::MessageView::Tag(t) => {
                        self.tags_checked(&t.tags(), &mut attachments, cache.as_mut(), check)?
                    }
                    gst::MessageView::StreamCollection(coll) => {
                        if coll.stream_collection().len() > 128 {
                            return Err(CaptionFailure::ResourceLimit("stream collection"));
                        }
                        let actual = coll
                            .stream_collection()
                            .iter()
                            .map(|s| {
                                Ok(s.stream_id()
                                    .ok_or(CaptionFailure::IdentityMismatch)?
                                    .to_string())
                            })
                            .collect::<Result<Vec<_>, CaptionFailure>>()?;
                        if !actual
                            .iter()
                            .eq(self.source.collection.iter().map(|(id, _)| id))
                        {
                            return Err(CaptionFailure::IdentityMismatch);
                        }
                        collection = Some(coll.stream_collection());
                        c.collection = true;
                    }
                    gst::MessageView::Eos(e) => {
                        if m.src() != Some(g.pipeline.upcast_ref::<gst::Object>()) {
                            return Err(CaptionFailure::InvalidData("EOS source"));
                        }
                        c.pipeline_eos = Some(e.seqnum().into_glib());
                    }
                    _ => {}
                }
            }
            if c.pipeline_eos.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        deadline.set(Instant::now() + STANDSTILL);
        let clock = g.pipeline.clock().is_some();
        g.stop()?;
        self.drain(&g, &mut c, cancel, deadline.get(), &mut tx3g)?;
        if cancel.is_cancelled() {
            return Err(CaptionFailure::Cancelled);
        }
        let (selected_eos_seq, pipeline_eos_seq) = c.verify(&g.transfer, clock)?;
        let (raw_bytes, raw_reads) = tx3g
            .as_mut()
            .map(|samples| samples.finish(&check))
            .transpose()?
            .unwrap_or_default();
        // GstStream caps in the first collection can still be demux caps. Keep
        // the native streams alive until parser negotiation and the full drain
        // finish, as discovery does, before comparing the complete caps.
        let actual = collection
            .ok_or(CaptionFailure::IdentityMismatch)?
            .iter()
            .map(|s| {
                (
                    s.stream_id().map(|id| id.to_string()).unwrap_or_default(),
                    s.caps().map(|caps| caps.to_string()).unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>();
        if actual != self.source.collection {
            return Err(CaptionFailure::IdentityMismatch);
        }
        // Optional cache waits run only after the native callback queues have
        // drained and stopped. Retain no copied wrapper bytes during scanning.
        if let Some(cache) = cache.as_mut() {
            self.prepare_pending_woff2(&mut attachments, cache, Some(deadline.get()), &check)?;
        }
        for (index, _) in &mut attachments.inline {
            let empty = |font: &&CaptionFont| font.data.is_empty();
            *index -= self.fonts[..*index].iter().filter(empty).count();
        }
        self.fonts.retain(|font| !font.data.is_empty());
        check()?;
        let cost = self.font_resource_cost();
        check()?;
        cost?;
        let validation = self.with_font_assets(|codec, assets| {
            SubtitleRenderer::from_codec_private(codec, assets)
                .map(drop)
                .map_err(native)
        });
        check()?;
        validation?;
        let log = self.log.as_mut().ok_or(CaptionFailure::CorruptLog)?;
        log.finish(c.packets)?;
        let disk_bytes = log.bytes();
        if let Some(cache) = cache.as_mut() {
            let free = self.font_limit.saturating_sub(attachments.retained_bytes);
            for (index, binding) in attachments.inline {
                cache.publish_retained(binding, &self.fonts[index].data, free, deadline.get());
            }
        }
        Ok(CaptionEvidence {
            packets: c.packets,
            selected_eos: true,
            pipeline_eos: true,
            callbacks_drained: true,
            scan_id: self.identity.scan_id,
            selected_eos_seq,
            pipeline_eos_seq,
            last_packet_ordinal_before_eos: c.packets.checked_sub(1),
            source_bytes: g.bytes.load(Ordering::Relaxed).saturating_add(raw_bytes),
            source_reads: g.reads.load(Ordering::Relaxed).saturating_add(raw_reads),
            pads_drained: g.pads.load(Ordering::Relaxed),
            av_decoders: g.decoders.load(Ordering::Relaxed),
            playback_clock_present: clock,
            packet_queue_high_bytes: g.transfer.high_bytes.load(Ordering::Relaxed),
            packet_queue_high_slots: g.transfer.high_slots.load(Ordering::Relaxed),
            disk_bytes,
            tx3g_style_source: tx3g.is_some(),
        })
    }
}
