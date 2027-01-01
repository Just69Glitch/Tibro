use crate::{
    session::{TrackId, TrackKind},
    subtitle_session::CaptionSource,
};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSrc, AppSrcCallbacks, AppStreamType};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

type C<T = ()> = Result<T, &'static str>;
const LIMIT: u64 = 64 * 1024 * 1024;
const MAX_READ_BYTES: u64 = 32 * 1024 * 1024;
const MAX_READS: u64 = 16384;
const MAX_PACKETS: u32 = 1024;
struct SourceReader {
    file: File,
    offset: u64,
    size: u64,
    reads: u64,
    bytes: u64,
}
impl SourceReader {
    fn seek(&mut self, offset: u64) -> bool {
        if offset > self.size || self.file.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        self.offset = offset;
        true
    }

    fn read(&mut self, wanted: u32, cancelled: &AtomicBool) -> C<Option<(u64, Vec<u8>)>> {
        check(cancelled)?;
        let n = u64::from(wanted).min(self.size - self.offset);
        if n == 0 {
            return Ok(None);
        }
        if wanted == u32::MAX
            || n > MAX_READ_BYTES
            || self.reads >= MAX_READS
            || n > LIMIT.saturating_sub(self.bytes)
        {
            return Err("source read budget");
        }
        self.reads += 1;
        self.bytes += n;
        let mut bytes = vec![0; n as usize];
        self.file
            .read_exact(&mut bytes)
            .map_err(|_| "source read")?;
        let start = self.offset;
        self.offset += n;
        Ok(Some((start, bytes)))
    }
}

#[derive(Default)]
struct Observation {
    packets: u32,
    max: Option<u64>,
    max_ties: u32,
    id: Option<String>,
    video_pads: u32,
    segment: Option<gst::FormattedSegment<gst::ClockTime>>,
    seq: Option<gst::Seqnum>,
    gate: Option<gst::Seqnum>,
    selected_eos: bool,
    fault: Option<&'static str>,
}

fn report_flow(result: Result<gst::FlowSuccess, gst::FlowError>, observed: &Mutex<Observation>) {
    // A FLUSH seek can discard an older in-flight read; EOS also ends further input normally.
    if let Err(error) = result
        && !matches!(error, gst::FlowError::Flushing | gst::FlowError::Eos)
    {
        observed
            .lock()
            .unwrap()
            .fault
            .get_or_insert("source flow failed");
    }
}
pub(super) fn locate(
    source: &CaptionSource,
    selected: &TrackId,
    cancelled: Arc<AtomicBool>,
) -> C<Duration> {
    check(&cancelled)?;
    let mut tracks = source
        .media_info()
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Video);
    let only = tracks.next().ok_or("no video")?;
    if &only.id != selected || tracks.next().is_some() {
        return Err("ambiguous native video");
    }
    let caps: gst::Caps = source
        .caps_for(selected)
        .ok_or("unknown selected caps")?
        .parse()
        .map_err(|_| "invalid caps")?;
    if !caps.is_fixed()
        || !caps.structure(0).is_some_and(|c| {
            c.name() == "video/x-h264" && c.get::<String>("stream-format").as_deref() == Ok("avc")
        })
    {
        return Err("unsupported selected codec");
    }
    player_video::init().map_err(|_| "gst init")?;
    let pipe = gst::Pipeline::default();
    let weak = pipe.downgrade();
    let observed = Arc::new(Mutex::new(Observation::default()));
    let mut file = File::open(source.path()).map_err(|_| "protected source")?;
    let size = file.metadata().map_err(|_| "source metadata")?.len();
    let mut brand = [0u8; 16];
    file.read_exact(&mut brand).map_err(|_| "source header")?;
    let ft = u32::from_be_bytes(brand[..4].try_into().unwrap());
    if &brand[4..8] != b"ftyp"
        || !(16..=4096).contains(&ft)
        || ft % 4 != 0
        || size > i64::MAX as u64
    {
        return Err("unsupported source header");
    }
    let mut header_bytes = 16u64;
    let mut header_reads = 1;
    if &brand[8..12] == b"mp42" {
        let mut compatible = vec![0; ft as usize - 16];
        file.read_exact(&mut compatible)
            .map_err(|_| "truncated compatible brands")?;
        header_bytes += compatible.len() as u64;
        header_reads += 1;
        if !compatible.as_chunks::<4>().0.contains(b"isom") {
            return Err("unsupported source header");
        }
    } else if &brand[8..12] != b"isom" {
        return Err("unsupported source header");
    }
    file.rewind().map_err(|_| "rewind source")?;
    let reader = Arc::new(Mutex::new(SourceReader {
        file,
        offset: 0,
        size,
        reads: header_reads,
        bytes: header_bytes,
    }));
    let seek_reader = reader.clone();
    let data_reader = reader.clone();
    let seek_cancel = cancelled.clone();
    let read_cancel = cancelled.clone();
    let observed_read = observed.clone();
    let src = AppSrc::builder()
        .format(gst::Format::Bytes)
        .stream_type(AppStreamType::RandomAccess)
        .size(size as i64)
        .max_bytes(65536)
        .build();
    src.set_callbacks(
        AppSrcCallbacks::builder()
            .seek_data(move |_, offset| {
                !seek_cancel.load(Ordering::Acquire) && seek_reader.lock().unwrap().seek(offset)
            })
            .need_data(move |app, wanted| {
                // Release the file lock before entering GStreamer or recording an error.
                let read = data_reader.lock().unwrap().read(wanted, &read_cancel);
                let flow = match read {
                    Ok(Some((start, bytes))) if !read_cancel.load(Ordering::Acquire) => {
                        let end = start + bytes.len() as u64;
                        let mut buffer = gst::Buffer::from_mut_slice(bytes);
                        let writable = buffer.get_mut().unwrap();
                        writable.set_offset(start);
                        writable.set_offset_end(end);
                        app.push_buffer(buffer)
                    }
                    Ok(_) => app.end_of_stream(),
                    Err(reason) => {
                        observed_read.lock().unwrap().fault.get_or_insert(reason);
                        app.end_of_stream()
                    }
                };
                report_flow(flow, &observed_read);
            })
            .build(),
    );
    let src = src.upcast::<gst::Element>();
    let demux = gst::ElementFactory::make("qtdemux")
        .build()
        .map_err(|_| "MP4 demuxer")?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("enable-last-sample", false)
        .build()
        .map_err(|_| "passive sink")?;
    pipe.add_many([&src, &demux, &sink])
        .map_err(|_| "children")?;
    src.link(&demux).map_err(|_| "demux link")?;
    let sinkpad = sink.static_pad("sink").ok_or("sink pad")?;
    let seen = observed.clone();
    demux.connect_pad_added(move |_, p| {
        let Some(caps) = p.current_caps() else {
            seen.lock().unwrap().fault = Some("missing stream caps");
            return;
        };
        let Some(media) = caps.structure(0) else {
            seen.lock().unwrap().fault = Some("empty media caps");
            return;
        };
        if !media.name().as_str().starts_with("video/") {
            return;
        }
        let mut o = seen.lock().unwrap();
        o.video_pads += 1;
        if o.video_pads != 1
            || media.name() != "video/x-h264"
            || media.get::<String>("stream-format").ok().as_deref() != Some("avc")
        {
            o.fault = Some("unknown or ambiguous video");
            return;
        }
        drop(o);
        if p.link(&sinkpad).is_err() {
            seen.lock().unwrap().fault = Some("selected video pad link")
        }
    });
    let sample = observed.clone();
    sink.static_pad("sink")
        .unwrap()
        .add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER,
            move |_, i| {
                let mut o = sample.lock().unwrap();
                if let Some(e) = i.event() {
                    match e.view() {
                        gst::EventView::StreamStart(s) => {
                            let k = s.stream_id().to_owned();
                            if k.is_empty() || o.id.as_ref().is_some_and(|old| old != &k) {
                                o.fault = Some("stream identity changed")
                            }
                            o.id = Some(k);
                        }
                        gst::EventView::Segment(s) => {
                            if o.seq.is_some() && o.gate != Some(e.seqnum()) {
                                o.fault = Some("unexpected segment change");
                            }
                            if o.gate == Some(e.seqnum()) {
                                if o.seq.is_some() {
                                    o.fault = Some("repeated selected seek segment")
                                }
                                o.seq = Some(e.seqnum());
                                o.segment = s.segment().downcast_ref::<gst::ClockTime>().cloned();
                                if !o.segment.as_ref().is_some_and(|seg| {
                                    seg.rate() == 1.0 && seg.applied_rate() == 1.0
                                }) {
                                    o.fault = Some("unsupported time segment");
                                }
                            }
                        }
                        gst::EventView::Eos(_) if o.seq.is_some() && o.seq == o.gate => {
                            o.selected_eos = true
                        }
                        _ => {}
                    }
                }
                if let Some(b) = i.buffer()
                    && o.seq.is_some()
                    && o.seq == o.gate
                {
                    o.packets += 1;
                    if o.packets > MAX_PACKETS {
                        o.fault = Some("encoded packet cap");
                    } else if !b.flags().contains(gst::BufferFlags::DECODE_ONLY) {
                        if let (Some(t), Some(s)) = (b.pts(), o.segment.as_ref()) {
                            let inside =
                                s.start().is_some_and(|v| t >= v) && s.stop().is_none_or(|v| t < v);
                            if inside && let Some(mapped) = s.to_stream_time(t) {
                                let n = mapped.nseconds();
                                if o.max.is_none_or(|max| n > max) {
                                    o.max = Some(n);
                                    o.max_ties = 1
                                } else if o.max == Some(n) {
                                    o.max_ties += 1
                                }
                            }
                        } else {
                            o.fault = Some("missing selected presentation timestamp");
                        }
                    }
                    if o.fault.is_some() {
                        let _ = i.take_buffer();
                        i.flow_res = Err(gst::FlowError::Error);
                        return gst::PadProbeReturn::Handled;
                    }
                }
                gst::PadProbeReturn::Ok
            },
        )
        .ok_or("video observer refused")?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let result = (|| {
        check(&cancelled)?;
        pipe.set_state(gst::State::Paused).map_err(|_| "preroll")?;
        loop {
            check(&cancelled)?;
            if let Some(reason) = observed.lock().unwrap().fault {
                return Err(reason);
            }
            if Instant::now() >= deadline {
                return Err("preroll timeout");
            }
            let (status, state, _) = pipe.state(gst::ClockTime::from_mseconds(15));
            if status.is_err() {
                return Err("open failed");
            }
            if state == gst::State::Paused {
                break;
            }
        }
        let d = sink
            .query_duration::<gst::ClockTime>()
            .ok_or("video duration unknown")?
            .nseconds();
        if source
            .media_info()
            .duration
            .is_none_or(|n| n.as_nanos() != u128::from(d))
        {
            return Err("duration mismatch");
        }
        let target = d.checked_sub(2_000_000_000).ok_or("short source")?;
        check(&cancelled)?;
        let seq = gst::Seqnum::next();
        {
            let mut o = observed.lock().unwrap();
            if let Some(e) = o.fault {
                return Err(e);
            }
            if o.id.is_none() || o.video_pads != 1 {
                return Err("video identity unknown");
            }
            o.gate = Some(seq);
        }
        let event = gst::event::Seek::builder(
            1.0,
            gst::SeekFlags::ACCURATE | gst::SeekFlags::FLUSH,
            gst::SeekType::Set,
            gst::ClockTime::from_nseconds(target),
            gst::SeekType::None,
            gst::ClockTime::NONE,
        )
        .seqnum(seq)
        .build();
        if !sink.send_event(event) {
            return Err("seek refused");
        }
        pipe.set_state(gst::State::Playing).map_err(|_| "playing")?;
        let bus = pipe.bus().ok_or("bus")?;
        loop {
            check(&cancelled)?;
            if let Some(reason) = observed.lock().unwrap().fault {
                return Err(reason);
            }
            if Instant::now() >= deadline {
                return Err("EOS timeout");
            }
            if let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(15),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            ) {
                if !matches!(msg.view(), gst::MessageView::Eos(_)) {
                    return Err("native tail error");
                }
                break;
            }
        }
        {
            let data = reader.lock().unwrap();
            if data.reads <= header_reads || data.bytes <= header_bytes {
                return Err("no native source data");
            }
        }
        let o = observed.lock().unwrap();
        if let Some(e) = o.fault {
            return Err(e);
        }
        if !o.selected_eos || o.packets == 0 || o.max_ties != 1 {
            return Err("incomplete selected tail");
        }
        if o.max.is_none_or(|m| m < target || m >= d) {
            return Err("final presentation outside requested interval");
        }
        o.max.map(Duration::from_nanos).ok_or("missing maximum PTS")
    })();
    let null_ok = pipe.set_state(gst::State::Null).is_ok()
        && pipe.state(gst::ClockTime::from_seconds(3)).1 == gst::State::Null;
    drop(sink);
    drop(demux);
    drop(src);
    drop(pipe);
    let released = weak.upgrade().is_none();
    if !released || !null_ok {
        return Err("resource release");
    }
    check(&cancelled)?;
    result
}

fn check(c: &AtomicBool) -> C {
    if c.load(Ordering::Acquire) {
        Err("cancelled")
    } else {
        Ok(())
    }
}
