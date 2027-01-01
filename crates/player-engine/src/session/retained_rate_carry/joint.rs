use super::*;
use crate::session::PlaybackState;
use std::{
    ops::ControlFlow,
    sync::{Arc, Mutex},
};

/// An actual mixed source buffer covering the cut and the first complete native wet buffer.
pub struct ReservedPcm {
    pub dry: gst::Sample,
    pub wet: gst::Buffer,
    pub segment: Segment,
    pub source_key: DeliveryKey,
    pub source_sequence: u32,
    pub source_ns: u64,
    pub running_ns: u64,
    pub clock: gst::Clock,
    pub base: gst::ClockTime,
}
pub(super) struct Active {
    pub key: DeliveryKey,
    pub seq: gst::Seqnum,
    pub video_segment: Segment,
    // A held interval advances the segment but does not restamp the image.
    held_from: Option<NativeSampleStamp>,
    origin: NativeSampleStamp,
    pub(super) audio_origin_sequence: u32,
}
#[derive(Default)]
pub(super) struct State {
    pub(super) terminal: Option<gst::Element>,
    pub(super) active: Option<Active>,
    video_epoch_installed: bool,
    pub(super) owner: Arc<()>,
    pending: Option<JointData>,
    observed: Arc<Mutex<AudioObservation>>,
    probe: Option<(gst::Pad, gst::PadProbeId)>,
}
impl Drop for State {
    fn drop(&mut self) {
        if let Some((p, id)) = self.probe.take() {
            p.remove_probe(id);
        }
    }
}
impl State {
    pub(super) fn pending_id(&self) -> Option<JointId> {
        self.pending.as_ref().map(JointData::id)
    }
    pub(super) fn reset_origin(&mut self) {
        self.active = None;
    }
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn raw_is_current(&self, origin: NativeSampleStamp, current: DeliveryKey) -> bool {
        match &self.active {
            Some(s) => s.key == current && s.origin == origin,
            None => origin.key == current,
        }
    }
}
#[derive(Default)]
struct AudioObservation {
    wanted: Option<(DeliveryKey, u32, u64)>,
    seen: Option<gst::Buffer>,
}
fn time(segment: &Segment, pts: gst::ClockTime) -> Result<(u64, u64)> {
    Ok((
        segment
            .to_stream_time(pts)
            .ok_or("no source time")?
            .nseconds(),
        segment
            .to_running_time(pts)
            .ok_or("no running time")?
            .nseconds(),
    ))
}
pub(super) fn pcm(caps: &gst::CapsRef) -> bool {
    caps.size() == 1
        && caps.structure(0).is_some_and(|s| {
            s.name() == "audio/x-raw"
                && s.get::<&str>("format").ok() == Some("F32LE")
                && s.get::<&str>("layout").ok() == Some("interleaved")
                && s.get::<i32>("channels").ok() == Some(2)
                && s.get::<i32>("rate").ok() == Some(48000)
        })
}
pub(super) fn size(buffer: &gst::BufferRef) -> Result<u64> {
    let n = buffer.size();
    if n == 0 || !n.is_multiple_of(8) {
        return Err("invalid stereo buffer extent".into());
    }
    let expected = (n as u128 / 8) * 1_000_000_000 / 48_000;
    let duration = buffer.duration().ok_or("missing PCM duration")?.nseconds();
    if expected.abs_diff(u128::from(duration)) > 1 {
        return Err("PCM duration and frames differ".into());
    }
    Ok(duration)
}
fn belongs_to(element: &gst::Element, graph: &gst::Pipeline) -> bool {
    std::iter::successors(element.parent(), |v| v.parent())
        .take(32)
        .any(|v| v == *graph.upcast_ref::<gst::Object>())
}
pub(super) fn same_meta(
    a: &gst::meta::MetaRef<'_, gst::Meta>,
    b: &gst::meta::MetaRef<'_, gst::Meta>,
) -> bool {
    // POOL/LOCKED describe the original header's lifetime. Its pooled owner is
    // preserved by GstParentBufferMeta while the transformed header is independent.
    let ownership = gst::MetaFlags::POOLED | gst::MetaFlags::LOCKED;
    if a.api() != b.api()
        || a.type_() != b.type_()
        || a.flags() - ownership != b.flags() - ownership
    {
        return false;
    }
    if let (Some(a), Some(b)) = (
        a.downcast_ref::<gst::ParentBufferMeta>(),
        b.downcast_ref::<gst::ParentBufferMeta>(),
    ) {
        return std::ptr::eq(a.parent(), b.parent());
    }
    if let (Some(a), Some(b)) = (
        a.downcast_ref::<gst::ReferenceTimestampMeta>(),
        b.downcast_ref::<gst::ReferenceTimestampMeta>(),
    ) {
        return a.reference() == b.reference()
            && a.timestamp() == b.timestamp()
            && a.duration() == b.duration();
    }
    // Includes the serialized video layout. Unknown or oversized non-copyable
    // metadata refuses the optional successor before changing the owner's key.
    let (mut prior, mut copied) = ([0u8; 2048], [0u8; 2048]);
    matches!((a.serialize(&mut prior), b.serialize(&mut copied)),
        (Ok(n), Ok(m)) if n > 0 && n == m && prior[..n] == copied[..m])
}
fn retained_metadata(original: &gst::BufferRef, result: &gst::BufferRef) -> bool {
    let mut incoming = original.iter_meta::<gst::Meta>().peekable();
    let mut kept_parent = false;
    for meta in result.iter_meta::<gst::Meta>() {
        if incoming.peek().is_some_and(|prior| same_meta(prior, &meta)) {
            incoming.next();
        } else if !kept_parent
            && meta
                .downcast_ref::<gst::ParentBufferMeta>()
                .is_some_and(|p| std::ptr::eq(p.parent(), original))
        {
            kept_parent = true;
        } else {
            return false;
        }
    }
    incoming.next().is_none()
        && (kept_parent
            || !original
                .iter_meta::<gst::Meta>()
                .any(|m| m.flags().contains(gst::MetaFlags::POOLED)))
}
fn unstamped(original: &gst::BufferRef) -> Result<gst::Buffer> {
    let mut result = original
        .copy_region(gst::BUFFER_COPY_ALL, ..)
        .map_err(error)?;
    if original.n_memory() != result.n_memory()
        || (0..original.n_memory())
            .any(|i| !std::ptr::eq(original.peek_memory(i), result.peek_memory(i)))
        || original.pts() != result.pts()
        || original.dts() != result.dts()
        || original.duration() != result.duration()
        || original.offset() != result.offset()
        || original.offset_end() != result.offset_end()
        || original.flags() - gst::BufferFlags::TAG_MEMORY
            != result.flags() - gst::BufferFlags::TAG_MEMORY
        || !retained_metadata(original, &result)
    {
        return Err("cannot retain the native payload and complete transformable metadata".into());
    }
    let mut removed = 0;
    let writable = result
        .get_mut()
        .ok_or("copied header is not exclusively owned")?;
    writable.foreach_meta_mut(|mut meta| {
        let delivery = meta
            .downcast_ref::<gst::ReferenceTimestampMeta>()
            .and_then(|r| r.reference().structure(0))
            .is_some_and(|s| s.name() == "timestamp/x-tibro-delivery");
        ControlFlow::Continue(if delivery {
            removed += 1;
            gst::buffer::BufferMetaForeachAction::Remove
        } else {
            gst::buffer::BufferMetaForeachAction::Keep
        })
    });
    if removed != 1 {
        return Err("expected one original native delivery stamp".into());
    }
    Ok(result)
}
fn check_reservation(p: &ProposedCut, a: &ReservedPcm) -> Result<()> {
    if (a.source_key, a.source_sequence, a.source_ns, a.running_ns)
        != (p.key, p.audio_source_sequence, p.source, p.running)
    {
        return Err("different dry origin or cut".into());
    }
    let b = a.dry.buffer().ok_or("no original dry mixed buffer")?;
    let s = a
        .dry
        .segment()
        .and_then(|v| v.downcast_ref::<gst::ClockTime>())
        .ok_or("dry source segment absent")?;
    if !a.dry.caps().is_some_and(pcm) || s.rate() != p.input_rate || s.applied_rate() != 1. {
        return Err("unexpected original mixed caps or source rate differs from picture".into());
    }
    if sample_stamp(&a.dry)
        != Some(NativeSampleStamp {
            key: p.key,
            segment_seqnum: p.audio_source_sequence,
        })
    {
        return Err("missing or contradictory native dry provenance".into());
    }
    let pts = b.pts().ok_or("no dry source pts")?;
    let first = s.to_stream_time(pts).ok_or("dry source time")?.nseconds();
    let end = first
        .checked_add(size(b)?)
        .ok_or("dry source interval overflow")?;
    if !(first..end).contains(&p.source) {
        return Err("reserved real dry source does not cover cut".into());
    }
    size(&a.wet)?;
    let pts = a.wet.pts().ok_or("reserved wet PTS absent")?;
    let (source, run) = time(&a.segment, pts)?;
    // The cut may lie up to one output sample off the grid. At a higher speed that same
    // time holds more of the source.
    if a.segment.rate() != 1.
        || a.segment.applied_rate() != p.ratio
        || source.abs_diff(p.source) > (20_834. * p.ratio.max(1.)).ceil() as u64
        || run.abs_diff(p.running) > 20_834
    {
        return Err(format!(
            "reserved wet native segment does not implement proposed source/running cut: \
             {} ns of source and {} ns of time off at {}x",
            source.abs_diff(p.source),
            run.abs_diff(p.running),
            p.ratio
        ));
    }
    if sample_stamp(&gst::Sample::builder().buffer(&a.wet).build()).is_some() {
        return Err("reserved wet buffer already has delivery authority".into());
    }
    Ok(())
}
impl RetainedOutput {
    /// Call before pausing. The inlet would send its next picture out of turn, past those still
    /// held here, and the output could then never confirm the one it was given last.
    pub(crate) fn begin_display_pause(&self) -> Option<super::user::PrerollPermit> {
        self.user.as_ref()?.claim_pause()
    }
    pub(crate) fn preroll_paused_display(
        &mut self,
        native: &FeasibilitySession,
        permit: Option<super::user::PrerollPermit>,
    ) -> Result<()> {
        if self.user.is_none()
            || self.joint.busy()
            || self.failed
            || native.state() != PlaybackState::Paused
        {
            return Ok(());
        }
        native.check_owner().map_err(error)?;
        let Some(permit) = permit else {
            return Ok(());
        };
        let (_, current, pending) = self.displayed.state(gst::ClockTime::ZERO);
        if current != gst::State::Playing || pending != gst::State::Paused {
            if current == gst::State::Paused {
                permit.paused();
            }
            return Ok(());
        }
        // A submitted sample still travelling to the sink will preroll it.
        // Otherwise acknowledge the final frame using the full ordinary proof.
        if self.submitted.is_some() && self.try_readback()?.is_none() {
            permit.paused();
            return Ok(());
        }
        let Some(sample) = self
            .displayed
            .property::<Option<gst::Sample>>("last-sample")
        else {
            return Ok(());
        };
        let Some(stamp) = sample_stamp(&sample) else {
            return Ok(());
        };
        let Some(last) = sample.buffer() else {
            return Ok(());
        };
        let Some(event) = self
            .displayed
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Segment>(0))
        else {
            return Ok(());
        };
        let current_key = native.timing_key();
        if let Some(active) = &self.joint.active
            && (active.key != current_key
                || event.seqnum() != active.seq
                || event.segment().downcast_ref::<gst::ClockTime>() != Some(&active.video_segment)
                || !self.terminal_still_holds_last())
        {
            return Ok(());
        }
        let held = if stamp.key == current_key {
            if stamp.segment_seqnum != event.seqnum().into_glib()
                || event
                    .segment()
                    .downcast_ref::<gst::ClockTime>()
                    .is_none_or(|segment| {
                        !presented_segment(
                            segment,
                            sample
                                .segment()
                                .and_then(|x| x.downcast_ref::<gst::ClockTime>()),
                            last,
                            true,
                        )
                    })
            {
                return Ok(());
            }
            None
        } else {
            // A sparse or slow frame still covers the frozen playhead. Prove
            // the same interval again, including the adjacent original, and
            // let the sink preroll without delivering another video sample.
            let Some(active) = &self.joint.active else {
                return Ok(());
            };
            if active.held_from != Some(stamp) {
                return Ok(());
            }
            let at = native.retained_pause_position().map_err(error)?;
            let at = u64::try_from(at.as_nanos()).map_err(error)?;
            let Ok((previous, raw)) = self.held_source(native, at) else {
                return Ok(());
            };
            let end = self.front()?.raw.min(
                previous
                    .raw
                    .checked_add(previous.duration)
                    .ok_or("paused image duration overflow")?,
            );
            if end <= raw || active.video_segment.to_stream_time(ct(raw)) != Some(ct(at)) {
                return Ok(());
            }
            Some((raw, end - raw))
        };
        let (result, current, pending) = self.displayed.state(gst::ClockTime::ZERO);
        if result.is_err()
            || current != gst::State::Playing
            || pending != gst::State::Paused
            || self
                .displayed
                .static_pad("sink")
                .and_then(|p| p.sticky_event::<gst::event::Segment>(0))
                .is_none_or(|latest| {
                    latest.seqnum() != event.seqnum() || latest.segment() != event.segment()
                })
            || self
                .displayed
                .property::<Option<gst::Sample>>("last-sample")
                .and_then(|s| s.buffer_owned())
                .is_none_or(|b| !std::ptr::eq(b.as_ref(), last))
        {
            if current == gst::State::Paused {
                permit.paused();
            }
            return Ok(());
        }
        native.check_owner().map_err(error)?;
        // The inlet can have finished its push just before we claimed the
        // gate. In PAUSED the sink may hold one picture and leave the next
        // one queued until Play or flush. Do not block that command's owner
        // trying to submit an additional copy or advance the timeline.
        if !permit.active() {
            return Ok(());
        }
        if !self._completion.pause_slot_available() {
            permit.paused();
            return Ok(());
        }
        if let Some((raw, remaining)) = held {
            if !self
                .injection
                .push_event(gst::event::Gap::new(ct(raw), ct(remaining)))
            {
                return Err("held-picture pause was refused".into());
            }
        } else {
            self.injection
                .push(sample.buffer_owned().ok_or("missing paused picture")?)
                .map_err(error)?;
        }
        permit.paused();
        native.check_owner().map_err(error)?;
        Ok(())
    }
    pub fn submit_current(
        &mut self,
        native: &FeasibilitySession,
        anchor: &CapturedAnchor,
    ) -> Result<()> {
        if self.joint.active.is_none() {
            return self.submit_original(native, anchor);
        }
        self.current(native, anchor)?;
        if self.failed || self.joint.busy() || self.submitted.is_some() {
            return Err("prior output still pending".into());
        }
        let f = self.front()?;
        let running = self.match_origin(f, anchor)?;
        let active = self.joint.active.as_ref().unwrap();
        if native.timing_key() != active.key || f.stamp != active.origin {
            return Err("old source no longer retained by this successor".into());
        }
        let stamp = NativeSampleStamp {
            key: active.key,
            segment_seqnum: active.seq.into_glib(),
        };
        let original = f.sample.buffer_owned().unwrap();
        let header = unstamped(&original)?;
        let serial = self
            .serial
            .checked_add(1)
            .ok_or("dispatch serial exhausted")?;
        let source = f.source;
        self.injection.push(header).map_err(error)?;
        self.submitted_origin = Some(self.retire_head()?);
        self.submitted = Some((original, stamp, source, running));
        self.serial = serial;
        Ok(())
    }
    pub fn attach_joint_terminals(
        &mut self,
        native: &FeasibilitySession,
        audio: &gst::Element,
    ) -> Result<()> {
        self.attach_actual_terminals(native, audio, false)
    }
    pub(super) fn attach_actual_terminals(
        &mut self,
        native: &FeasibilitySession,
        audio: &gst::Element,
        rebuilt: bool,
    ) -> Result<()> {
        let graph = self.graph()?;
        let resumed = rebuilt
            && native.state() == PlaybackState::Playing
            && native.native_output().map_err(error)? == *audio;
        if (!resumed && native.state() != PlaybackState::Paused)
            || native.graph().map_err(error)?.pipeline != graph
            || !belongs_to(audio, &graph)
            || self.joint.terminal.is_some()
        {
            return Err("attach paused terminals on one new graph".into());
        }
        // A partial attachment must retire this opt-in route: the original native
        // epoch probe lives on the graph and must never be installed twice.
        self.failed = true;
        if native.native_output().map_err(error)? != *audio {
            crate::audio::rate_transition::attach_retained_epoch(
                native.graph().map_err(error)?,
                audio,
            )
            .map_err(error)?;
        }
        let pad = audio
            .static_pad("sink")
            .ok_or("joint audio sink pad missing")?;
        let shared = self.joint.observed.clone();
        let probe = pad
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let mut state = shared.lock().unwrap();
                if let Some((key, seq, pts)) = state.wanted
                    && state.seen.is_none()
                    && let Some(b) = info.buffer()
                    && b.pts().is_some_and(|t| t.nseconds() == pts)
                    && sample_stamp(&gst::Sample::builder().buffer(b).build())
                        == Some(NativeSampleStamp {
                            key,
                            segment_seqnum: seq,
                        })
                {
                    state.seen = Some(b.clone());
                }
                gst::PadProbeReturn::Ok
            })
            .ok_or("actual terminal PCM observer unavailable")?;
        self.joint.probe = Some((pad, probe));
        self.joint.terminal = Some(audio.clone());
        self.read_frame_grid(native);
        self.failed = false;
        Ok(())
    }
    pub fn begin_joint(
        &mut self,
        native: &mut FeasibilitySession,
        offer: ProposedCut,
        reserved: ReservedPcm,
        submit_audio: impl FnOnce(DeliveryKey, gst::Seqnum, &ReservedPcm) -> Result<()>,
    ) -> Result<JointId> {
        if self.failed
            || self.submitted.is_some()
            || self.joint.terminal.is_none()
            || self.joint.pending.is_some()
            || native.state() != PlaybackState::Playing
            || self.active.as_ref().map(|r| r.id) != Some(offer.request)
            || self.serial != offer.serial
            || native.timing_key() != offer.current_key
        {
            return Err("joint request/terminal is no longer available".into());
        }
        native.check_owner().map_err(error)?;
        let graph = self.graph()?;
        if graph != native.graph().map_err(error)?.pipeline
            || graph.clock().as_ref() != Some(&reserved.clock)
            || graph.base_time() != Some(reserved.base)
        {
            return Err("joint native graph clock/base changed".into());
        }
        check_reservation(&offer, &reserved)?;
        let f = if offer.held_interval {
            let (f, raw) = self.held_source(native, offer.source)?;
            if raw != offer.raw {
                return Err("held picture cut moved".into());
            }
            f
        } else {
            self.front()?
        };
        if !std::ptr::eq(f.sample.buffer().unwrap(), offer.input.as_ref())
            || (f.stamp.key, f.stamp.segment_seqnum) != (offer.key, offer.source_sequence)
            || (!offer.held_interval && (f.raw, f.source) != (offer.raw, offer.source))
        {
            return Err("retained origin changed".into());
        }
        let previous = self
            .joint
            .active
            .as_ref()
            .map(|v| &v.video_segment)
            .or_else(|| f.sample.segment()?.downcast_ref::<gst::ClockTime>())
            .ok_or("previous video segment absent")?;
        if time(previous, ct(offer.raw))? != (offer.source, offer.running) {
            return Err("effective old video cut moved".into());
        }
        let mut next = previous.clone();
        next.set_rate(offer.ratio);
        next.set_applied_rate(1.);
        next.set_start(ct(offer.raw));
        next.set_position(ct(offer.raw));
        next.set_time(ct(offer.source));
        next.set_base(ct(offer.running));
        if time(&next, ct(offer.raw))? != (offer.source, offer.running) {
            return Err("new video segment moved shared cut".into());
        }
        let header = (!offer.held_interval)
            .then(|| unstamped(&offer.input))
            .transpose()?;
        let serial = self
            .serial
            .checked_add(1)
            .ok_or("dispatch serial exhausted")?;
        if self.sent.is_none() {
            return Err("initial original stream must be observed before rate cut".into());
        }
        let before = graph
            .current_running_time()
            .ok_or("native clock stopped")?
            .nseconds();
        if before >= offer.running
            || offer.running - before > 250_000_000
            || before < offer.sampled_at
            || before - offer.sampled_at >= 250_000_000
        {
            return Err("joint cut became late before mutation".into());
        }
        let origin = f.stamp;
        let picture = f.clone();
        let seq = gst::Seqnum::next();
        crate::session::flowing(|| native.next_transition()).map_err(error)?;
        let key = native.timing_key();
        // From this point both branches belong to one attempted epoch. Partial native
        // failure must use the session's existing explicit recovery, never the old epoch.
        let pending = JointData {
            reserved,
            offer,
            seq,
            key,
            next,
            origin,
            picture,
            video: None,
            audio: None,
        };
        let mut admission = PartialGuard {
            native,
            output: self,
            key,
            transferred: false,
        };
        {
            let output = &mut *admission.output;
            let native = &mut *admission.native;
            // Original output went directly to the sink with its authentic source stamp.
            // Only successors require this terminal epoch, and any failure from here
            // has explicit partial-transition recovery through the guard.
            if !output.joint.video_epoch_installed {
                crate::audio::rate_transition::attach_retained_epoch(
                    native.graph().map_err(error)?,
                    output.displayed.upcast_ref(),
                )
                .map_err(error)?;
                output.joint.video_epoch_installed = true;
            }
            crate::audio::rate_transition::begin_epoch(native.graph().map_err(error)?, key, seq)
                .map_err(error)?;
            {
                let mut obs = output.joint.observed.lock().unwrap();
                obs.seen = None;
                obs.wanted = Some((
                    key,
                    seq.into_glib(),
                    pending.reserved.wet.pts().unwrap().nseconds(),
                ));
            }
            submit_audio(key, seq, &pending.reserved)?;
            if !output.injection.push_event(
                gst::event::Segment::builder(&pending.next)
                    .seqnum(seq)
                    .build(),
            ) {
                return Err("successor video segment was rejected".into());
            }
            if let Some(header) = header {
                output.injection.push(header).map_err(error)?;
                output.retire_head()?;
            }
            output.serial = serial;
            output.sent = Some((pending.next.clone(), seq));
        }
        admission.output.joint.pending = Some(pending);
        admission.transferred = true;
        Ok(JointId { key, sequence: seq })
    }
}

struct PartialGuard<'a> {
    native: &'a mut FeasibilitySession,
    output: &'a mut RetainedOutput,
    key: DeliveryKey,
    transferred: bool,
}
impl Drop for PartialGuard<'_> {
    fn drop(&mut self) {
        if !self.transferred {
            self.output.abandon_partial(self.native, self.key);
        }
    }
}

/// An owner-scoped receipt. Only its actual native session may advance the pending transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JointId {
    pub key: DeliveryKey,
    pub sequence: gst::Seqnum,
}
pub struct JointOutcome {
    pub(crate) accepted_audio_anchor: CapturedAnchor,
    pub key: DeliveryKey,
    pub sequence: gst::Seqnum,
    // Hold the sample until the owner drops the receipt.
    _displayed: Option<gst::Sample>,
    pub held: Option<(u64, u64)>,
}
struct JointData {
    reserved: ReservedPcm,
    offer: ProposedCut,
    seq: gst::Seqnum,
    key: DeliveryKey,
    next: Segment,
    origin: NativeSampleStamp,
    picture: Held,
    video: Option<gst::Sample>,
    audio: Option<gst::Sample>,
}
impl JointData {
    fn id(&self) -> JointId {
        JointId {
            key: self.key,
            sequence: self.seq,
        }
    }
    fn finish(
        &mut self,
        native: &mut FeasibilitySession,
        output: &mut RetainedOutput,
        received: Option<&gst::Sample>,
    ) -> Result<Option<JointOutcome>> {
        native.check_owner().map_err(error)?;
        if native.timing_key() != self.key {
            return Err("joint native owner superseded".into());
        }
        let graph = output.graph()?;
        if graph.clock().as_ref() != Some(&self.reserved.clock)
            || graph.base_time() != Some(self.reserved.base)
        {
            return Err("joint native clock or base changed while outputs were pending".into());
        }
        let now = graph
            .current_running_time()
            .ok_or("native clock stopped")?
            .nseconds();
        let terminal_stamp = NativeSampleStamp {
            key: self.key,
            segment_seqnum: self.seq.into_glib(),
        };
        if self.audio.is_none() {
            let Some(sample) = received else {
                if now.saturating_sub(self.offer.running) >= 250_000_000 {
                    return Err("actual successor audio acknowledgement deadline".into());
                }
                return Ok(None);
            };
            self.audio = Some(sample.clone());
        } else if let Some(sample) = received
            && self
                .audio
                .as_ref()
                .and_then(|s| s.buffer())
                .zip(sample.buffer())
                .is_none_or(|(a, b)| !std::ptr::eq(a, b))
        {
            return Err("successor audio was replaced while pending".into());
        }
        let actual = self.audio.as_ref().unwrap();
        let b = actual.buffer().ok_or("missing actual successor PCM")?;
        let seen = output.joint.observed.lock().unwrap().seen.clone();
        let sticky = output
            .joint
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.static_pad("sink"))
            .and_then(|pad| pad.sticky_event::<gst::event::Segment>(0));
        if sample_stamp(actual) != Some(terminal_stamp)
            || sticky.as_ref().is_none_or(|e| {
                e.seqnum() != self.seq
                    || e.segment().downcast_ref::<gst::ClockTime>() != Some(&self.reserved.segment)
            })
            || seen
                .as_ref()
                .is_none_or(|original| !std::ptr::eq(original.as_ref(), b))
            || !presented_segment(
                &self.reserved.segment,
                actual
                    .segment()
                    .and_then(|s| s.downcast_ref::<gst::ClockTime>()),
                b,
                true,
            )
            || b.pts() != self.reserved.wet.pts()
            || b.duration() != self.reserved.wet.duration()
            || !actual.caps().is_some_and(pcm)
            || b.map_readable().map_err(error)?.as_slice()
                != self.reserved.wet.map_readable().map_err(error)?.as_slice()
        {
            return Err(
                "actual terminal PCM differs from reserved payload, epoch or geometry".into(),
            );
        }
        if !self.offer.held_interval && self.video.is_none() {
            self.video = output.observe_sink(terminal_stamp, self.offer.input.pts());
        }
        let event = output
            .displayed
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Segment>(0));
        if event.as_ref().is_none_or(|ev| ev.seqnum() != self.seq)
            || (!self.offer.held_interval && self.video.is_none())
        {
            if now.saturating_sub(self.offer.running) >= 250_000_000 {
                return Err("actual successor video acknowledgement deadline".into());
            }
            return Ok(None);
        }
        if event
            .as_ref()
            .and_then(|ev| ev.segment().downcast_ref::<gst::ClockTime>())
            != Some(&self.next)
        {
            return Err("unexpected active terminal video segment".into());
        }
        // Sink callbacks may arrive just ahead of the graph clock. Keep
        // both receipts pending until the agreed running time. A later
        // owner poll revalidates the key, clock and terminal segments.
        if now < self.offer.running {
            return Ok(None);
        }
        if self.offer.held_interval {
            if !output.terminal_still_holds_last()
                || (output.user.is_none() && output.displayed.try_pull_sample(ct(0)).is_some())
            {
                return Err("held picture was replaced during the native audio cut".into());
            }
        } else {
            let video = self.video.as_ref().unwrap();
            let image = video.buffer().ok_or("missing actual video")?;
            if sample_stamp(video) != Some(terminal_stamp)
                || !presented_segment(
                    &self.next,
                    video
                        .segment()
                        .and_then(|s| s.downcast_ref::<gst::ClockTime>()),
                    image,
                    output.user.is_some(),
                )
                || image.pts() != self.offer.input.pts()
                || image.duration() != self.offer.input.duration()
                || !same_payload(
                    image,
                    &self.offer.input,
                    self.picture.sample.caps() == video.caps(),
                )?
            {
                return Err(
                    "successor video does not match held original on actual terminal".into(),
                );
            }
            output.last_displayed_buffer = video.buffer_owned();
            output.last_picture = Some(self.picture.clone());
        }
        native.retained_cursor = Some(super::clock::TerminalCursor::new(
            self.key,
            &output.joint.owner,
            output.joint.terminal.as_ref().unwrap(),
            &self.reserved.clock,
            self.reserved.base,
            &self.reserved.segment,
            self.seq,
        ));
        native.rate = self.offer.ratio;
        output.joint.active = Some(Active {
            key: self.key,
            seq: self.seq,
            video_segment: self.next.clone(),
            held_from: if self.offer.held_interval {
                output
                    .displayed
                    .property::<Option<gst::Sample>>("last-sample")
                    .as_ref()
                    .and_then(sample_stamp)
            } else {
                None
            },
            origin: self.origin,
            audio_origin_sequence: self.offer.audio_source_sequence,
        });
        if output
            .active
            .as_ref()
            .is_some_and(|r| r.target == self.offer.ratio)
        {
            output.active = None;
        } else if let Some(request) = output.active.as_mut() {
            request.had_interior = true;
        }
        // Preserve the PCM clock proven in this same successful two-sink receipt.
        // Another ordinary buffer can render before the owner receives this result.
        let (source, run) = time(
            &self.reserved.segment,
            b.pts().ok_or("accepted audio has no PTS")?,
        )?;
        Ok(Some(JointOutcome {
            accepted_audio_anchor: CapturedAnchor {
                clock: self.reserved.clock.clone(),
                base: self.reserved.base,
                key: self.key,
                seq: self.seq.into_glib(),
                rate: self.offer.ratio,
                source,
                run,
            },
            key: self.key,
            sequence: self.seq,
            _displayed: self.video.take(),
            held: self
                .offer
                .held_interval
                .then_some((self.picture.source, self.picture.duration)),
        }))
    }
}

impl RetainedOutput {
    fn clear_audio_observer(&self) {
        let mut obs = self.joint.observed.lock().unwrap();
        obs.wanted = None;
        obs.seen = None;
    }
    fn abandon_partial(&mut self, native: &mut FeasibilitySession, key: DeliveryKey) {
        self.clear_audio_observer();
        self.active = None;
        self.failed = true;
        // Superseding Seek, selection, replacement and Close retain their own state.
        if native.timing_key() == key
            && !matches!(
                native.state(),
                PlaybackState::Closed | PlaybackState::NeedsOutputRecovery
            )
        {
            native.state = PlaybackState::TransitionFailed;
        }
    }
    fn matches_ticket(&self, id: JointId, native: &FeasibilitySession) -> bool {
        native.timing_key().session == id.key.session
            && self.joint.pending.as_ref().is_some_and(|p| p.id() == id)
    }
    pub fn poll_joint(
        &mut self,
        native: &mut FeasibilitySession,
        id: JointId,
        actual: Option<&gst::Sample>,
    ) -> Result<Option<JointOutcome>> {
        if !self.matches_ticket(id, native) {
            return Err("unknown or superseded retained transaction".into());
        }
        let mut data = self.joint.pending.take().unwrap();
        let result = if native.state() != PlaybackState::Playing
            || self.active.as_ref().map(|r| r.id) != Some(data.offer.request)
        {
            Err("playing request retired before joint completion".into())
        } else {
            data.finish(native, self, actual)
        };
        match result {
            Ok(None) => {
                self.joint.pending = Some(data);
                Ok(None)
            }
            Ok(done) => {
                self.clear_audio_observer();
                Ok(done)
            }
            Err(reason) => {
                self.abandon_partial(native, id.key);
                Err(reason)
            }
        }
    }
    pub fn retire_joint(&mut self, native: &mut FeasibilitySession, id: JointId) -> bool {
        if !self.matches_ticket(id, native) {
            return false;
        }
        self.joint.pending = None;
        self.abandon_partial(native, id.key);
        true
    }
    pub(crate) fn bind_unchanged_audio_clock(
        &self,
        native: &mut FeasibilitySession,
        sample: &gst::Sample,
        packet: &ReservedPcm,
    ) -> Result<()> {
        let terminal = self
            .joint
            .terminal
            .as_ref()
            .ok_or("native audio output missing")?;
        let graph = self.graph()?;
        let event = terminal
            .static_pad("sink")
            .and_then(|p| p.sticky_event::<gst::event::Segment>(0))
            .ok_or("native audio segment missing")?;
        let segment = event
            .segment()
            .downcast_ref::<gst::ClockTime>()
            .ok_or("native audio time segment missing")?;
        let actual = sample
            .buffer()
            .ok_or("original sink returned no processed PCM")?;
        let expected = &packet.wet;
        // This sample is exclusively returned by the port after observing the
        // sink's render counter increase and matching its actual last-sample.
        // A later buffer on the same segment may already be on the device.
        if self.joint.busy()
            || self.joint.active.is_some()
            || !belongs_to(terminal, &graph)
            || graph.clock().as_ref() != Some(&packet.clock)
            || graph.base_time() != Some(packet.base)
            || packet.source_key != native.timing_key()
            || packet.source_sequence != event.seqnum().into_glib()
            || segment != &packet.segment
            || segment.rate() * segment.applied_rate() != native.rate
            || sample_stamp(sample)
                != Some(NativeSampleStamp {
                    key: packet.source_key,
                    segment_seqnum: packet.source_sequence,
                })
            || !sample.caps().is_some_and(pcm)
            || actual.n_memory() != 1
            || expected.n_memory() != 1
            || !std::ptr::eq(actual.peek_memory(0), expected.peek_memory(0))
            || actual.size() != expected.size()
            || actual.pts() != expected.pts()
            || actual.duration() != expected.duration()
            || actual.offset() != expected.offset()
            || actual.offset_end() != expected.offset_end()
            || !presented_segment(
                segment,
                sample
                    .segment()
                    .and_then(|s| s.downcast_ref::<gst::ClockTime>()),
                actual,
                true,
            )
        {
            return Err(
                "rendered initial PCM does not match the current original output reservation"
                    .into(),
            );
        }
        size(actual)?;
        let shown = (native.retained_cursor.as_ref())
            .and_then(|c| c.position(native.timing_key(), &graph, native.duration));
        let cursor = super::clock::TerminalCursor::new(
            packet.source_key,
            &self.joint.owner,
            terminal,
            &packet.clock,
            packet.base,
            segment,
            event.seqnum(),
        );
        // Sound is heard a little after the clock that the pictures followed. Never go back.
        if let Some(position) = shown {
            cursor.pause(position);
            cursor.resume();
        }
        native.retained_cursor = Some(cursor);
        Ok(())
    }
}
