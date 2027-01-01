use super::*;
use admission::{Action, Admission, End, Frontier};
use producer::{Block, Facts, Produced};
fn frontier(p: &[Produced; 2]) -> Frontier {
    Frontier {
        audio_key: p[0].key,
        video_key: p[1].key,
        audio_running_end: p[0].running,
        video_running: p[1].running,
    }
}
fn timed(p: &gst::Pad) -> Result<Segment, SessionError> {
    p.sticky_event::<gst::event::Segment>(0)
        .and_then(|e| e.segment().downcast_ref::<gst::ClockTime>().cloned())
        .ok_or_else(|| native("native rate TIME segment unavailable"))
}
// Use the same running-time inverse as the continuously installed fence.
// Stream-time flooring followed by another inverse can select its predecessor.
// Both old-domain residuals remain explicitly bounded to one nanosecond.
pub(super) fn common_anchor(
    audio: &Segment,
    video: &Segment,
    raw: u64,
    running: u64,
) -> Result<(gst::ClockTime, gst::ClockTime), SessionError> {
    let media = audio
        .to_stream_time(ct(raw))
        .ok_or_else(|| native("native rate media anchor unavailable"))?;
    let cut = video
        .position_from_running_time(ct(running))
        .ok_or_else(|| native("native rate video anchor unavailable"))?;
    if audio.to_running_time(ct(raw)) != Some(ct(running))
        || video
            .to_running_time(cut)
            .is_none_or(|r| r.nseconds().abs_diff(running) > 1)
    {
        return Err(native("native rate old anchors disagree"));
    }
    // Keep the audio source coordinate exact. The video representative may
    // differ only by the native integer quantum; do not clamp larger offsets.
    if video
        .to_stream_time(cut)
        .is_none_or(|source| source.nseconds().abs_diff(media.nseconds()) > 1)
    {
        return Err(native("native rate old source anchors disagree"));
    }
    Ok((media, cut))
}

struct Gates {
    attempt: u8,
    audio: Block,
    video: Block,
    a: Segment,
    v: Segment,
    input: gst::Pad,
    output: gst::Pad,
    video_sink: gst::Pad,
    pitch: gst::Element,
    output_peer: gst::Pad,
}
struct Anchor {
    raw: u64,
    running: u64,
    media: gst::ClockTime,
    video: gst::ClockTime,
    input_pts: u64,
    video_pts: u64,
}
impl Gates {
    fn prepare(
        graph: &AudioGraph,
        pitch: &gst::Element,
        p: &[Produced; 2],
        facts: Arc<Facts>,
        key: DeliveryKey,
        attempt: u8,
    ) -> Result<Self, SessionError> {
        let output = graph
            .output
            .static_pad("sink")
            .ok_or_else(|| native("native rate audio output missing"))?;
        let video_sink = graph
            .video_output
            .as_ref()
            .and_then(|e| e.static_pad("sink"))
            .ok_or_else(|| native("native rate video output missing"))?;
        let input = pitch
            .static_pad("sink")
            .ok_or_else(|| native("native rate pitch input missing"))?;
        let a = timed(&output)?;
        let v = timed(&video_sink)?;
        if a.rate() != 1.
            || a.applied_rate() != v.rate()
            || v.applied_rate() != 1.
            || p[0].running.abs_diff(p[1].running) > GATE_NS
        {
            return Err(native("native rate domains disagree"));
        }
        let threshold = p[0].running.max(p[1].running);
        let preliminary = v
            .position_from_running_time(ct(threshold))
            .ok_or_else(|| native("native rate preliminary cut unavailable"))?
            .nseconds();
        let video = Block::video(&video_sink, facts.clone(), preliminary)?;
        let audio = Block::input(&input, facts, key, threshold)?;
        let output_peer = output
            .peer()
            .ok_or_else(|| native("native rate output peer missing"))?;
        Ok(Self {
            attempt,
            audio,
            video,
            a,
            v,
            input,
            output,
            video_sink,
            pitch: pitch.clone(),
            output_peer,
        })
    }

    fn anchor(
        &mut self,
        p: &[Produced; 2],
        facts: Arc<Facts>,
    ) -> Result<Option<Anchor>, SessionError> {
        let Some(i) = self.audio.held.get() else {
            return Ok(None);
        };
        let input_pts = (*i).map_err(native)?;
        let (media, cut) = common_anchor(&self.a, &self.v, p[0].raw, p[0].running)?;
        // Keep the early fence installed, but refine its target immediately
        // after the actual audio hold instead of awaiting an obsolete video
        // threshold. Both the old and raised thresholds exclude the final cut.
        let raised = self.video.raise_video_cut(cut.nseconds());

        raised?;
        let Some(v) = self.video.held.get() else {
            return Ok(None);
        };
        let video_pts = (*v).map_err(native)?;
        if video_pts < cut.nseconds() {
            let later = Block::video(&self.video_sink, facts, cut.nseconds())?;
            drop(std::mem::replace(&mut self.video, later));

            return Ok(None);
        }
        if video_pts - cut.nseconds() > 50_000_000
            || self.input.peer() != Some(self.audio.pad.clone())
            || self.video_sink.peer() != Some(self.video.pad.clone())
        {
            return Err(native("native rate peer or overshoot refused"));
        }
        Ok(Some(Anchor {
            raw: p[0].raw,
            running: p[0].running,
            media,
            video: cut,
            input_pts,
            video_pts,
        }))
    }
}
struct Released {
    serial: u64,
    marks: [Produced; 2],
}
impl Released {
    fn fresh(&self, p: &[Produced; 2], key: DeliveryKey) -> bool {
        (0..2).all(|i| {
            p[i].serial > self.serial
                && p[i].key == key
                && p[i].seq == self.marks[i].seq
                && p[i].running > self.marks[i].running
        })
    }
}
pub(super) struct Operation {
    began: Instant,
    key: DeliveryKey,
    ratio: f64,
    policy: Admission,
    gates: Option<Gates>,
    released: Option<Released>,
    initial_seq: Option<[u32; 2]>,
    facts: Arc<Facts>,
}
pub(super) enum Decision {
    Pending,
    Ready(Box<Permit>),
    Done(RateStepStatus),
}
impl Operation {
    pub fn new(key: DeliveryKey, ratio: f64, facts: Arc<Facts>) -> Self {
        facts.activate();
        Self {
            began: Instant::now(),
            key,
            ratio,
            policy: Admission::new(key),
            gates: None,
            released: None,
            initial_seq: None,
            facts,
        }
    }
    fn release(&mut self, attempt: u8) -> Result<(), SessionError> {
        if self.gates.as_ref().is_none_or(|g| g.attempt != attempt) {
            return Err(native("native rate wrong release"));
        }

        drop(self.gates.take()); // Both exact SRC handles removed before ACK.
        let serial = self.facts.reserve()?;
        let marks = self.facts.snapshot()?;
        if !self.policy.released(attempt, marks.as_ref().map(frontier)) {
            return Err(native("native rate release ACK refused"));
        }
        self.released = marks.map(|marks| Released { serial, marks });
        Ok(())
    }
    pub fn poll(
        &mut self,
        graph: &AudioGraph,
        pitch: &gst::Element,
        current: DeliveryKey,
        cancelled: bool,
    ) -> Decision {
        let result = self.poll_checked(graph, pitch, current, cancelled);

        result.unwrap_or(Decision::Done(RateStepStatus::NotAdmitted))
    }

    fn poll_checked(
        &mut self,
        graph: &AudioGraph,
        pitch: &gst::Element,
        current: DeliveryKey,
        cancelled: bool,
    ) -> Result<Decision, SessionError> {
        if cancelled || current != self.key {
            return Ok(Decision::Done(RateStepStatus::Cancelled));
        }
        if self.began.elapsed() >= Duration::from_nanos(GATE_NS) {
            return Ok(Decision::Done(RateStepStatus::NotAdmitted));
        }
        let Some(p) = self.facts.snapshot()? else {
            return Ok(Decision::Pending);
        };
        let seq = [p[0].seq, p[1].seq];
        if self.initial_seq.is_some_and(|initial| initial != seq) {
            return Ok(Decision::Done(RateStepStatus::Cancelled));
        }
        if self.initial_seq.is_none() && !p.iter().all(|p| p.key == self.key) {
            return Ok(Decision::Pending);
        }
        self.initial_seq.get_or_insert(seq);
        let eligible = self
            .released
            .as_ref()
            .filter(|r| !r.fresh(&p, self.key) && p.iter().all(|v| v.key == self.key))
            .map_or(&p, |r| &r.marks);
        match self
            .policy
            .poll(self.began.elapsed(), current, false, frontier(eligible))
        {
            Action::Arm(attempt) => {
                self.gates = Some(Gates::prepare(
                    graph,
                    pitch,
                    &p,
                    self.facts.clone(),
                    self.key,
                    attempt,
                )?);
                self.released = None;
                return Ok(Decision::Pending);
            }
            Action::Release(attempt) => {
                self.release(attempt)?;
                return Ok(Decision::Pending);
            }
            Action::Done(end) => {
                return Ok(Decision::Done(if end == End::Cancelled {
                    RateStepStatus::Cancelled
                } else {
                    RateStepStatus::NotAdmitted
                }));
            }
            Action::Commit(_) => return Err(native("native rate unexpected poll permission")),
            Action::Wait => (),
        }
        let Some(gates) = self.gates.as_mut() else {
            return Ok(Decision::Pending);
        };
        let Some(anchor) = gates.anchor(&p, self.facts.clone())? else {
            return Ok(Decision::Pending);
        };

        let now = graph
            .pipeline
            .current_running_time()
            .ok_or_else(|| native("native rate clock unavailable"))?
            .nseconds();

        let lead = i128::from(anchor.running) - i128::from(now);
        let offer_elapsed = self.began.elapsed();
        let action = self.policy.offer(
            gates.attempt,
            offer_elapsed,
            current,
            false,
            frontier(&p),
            lead,
        );

        match action {
            Action::Release(attempt) => {
                self.release(attempt)?;
                Ok(Decision::Pending)
            }
            Action::Commit(attempt) => {
                let gates = self
                    .gates
                    .take()
                    .ok_or_else(|| native("native rate permission missing handles"))?;
                if gates.attempt != attempt {
                    return Err(native("native rate stale permission"));
                }
                Ok(Decision::Ready(Box::new(Permit {
                    began: self.began,
                    key: self.key,
                    ratio: self.ratio,
                    seq: gst::Seqnum::next(),
                    gates: Some(gates),
                    anchor,
                    facts: self.facts.clone(),
                    pipeline: graph.pipeline.clone(),
                })))
            }
            Action::Done(end) => Ok(Decision::Done(if end == End::Cancelled {
                RateStepStatus::Cancelled
            } else {
                RateStepStatus::NotAdmitted
            })),
            Action::Wait => Ok(Decision::Pending),
            Action::Arm(_) => Err(native("native rate rearm without release")),
        }
    }
}
pub(crate) struct Permit {
    began: Instant,
    key: DeliveryKey,
    ratio: f64,
    seq: gst::Seqnum,
    gates: Option<Gates>,
    anchor: Anchor,
    facts: Arc<Facts>,
    pipeline: gst::Pipeline,
}
impl Permit {
    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }
    pub fn commit(
        mut self,
        begin: impl FnOnce(gst::Seqnum) -> Result<DeliveryKey, SessionError>,
    ) -> Result<RateStepStatus, SessionError> {
        let g = self
            .gates
            .as_ref()
            .ok_or_else(|| native("native rate consumed permission"))?;
        let a = &self.anchor;
        let Some(p) = self.facts.snapshot()? else {
            return Ok(RateStepStatus::NotAdmitted);
        };
        let original = frontier(&p);
        if original.audio_key != self.key
            || original.video_key != self.key
            || p[0].raw != a.raw
            || p[0].running != a.running
            || timed(&g.output)? != g.a
            || timed(&g.video_sink)? != g.v
            || g.input.peer() != Some(g.audio.pad.clone())
            || g.video_sink.peer() != Some(g.video.pad.clone())
            || g.output.peer() != Some(g.output_peer.clone())
            || g.audio.held.get() != Some(&Ok(a.input_pts))
            || g.video.held.get() != Some(&Ok(a.video_pts))
        {
            return Ok(RateStepStatus::NotAdmitted);
        }
        let mut audio = g.a.clone();
        let mut video = g.v.clone();
        for (seg, start, rate, applied) in [
            (&mut audio, ct(a.raw), 1., self.ratio),
            (&mut video, a.video, self.ratio, 1.),
        ] {
            seg.set_start(start);
            seg.set_position(start);
            seg.set_time(a.media);
            seg.set_base(ct(a.running));
            seg.set_offset(gst::ClockTime::ZERO);
            seg.set_rate(rate);
            seg.set_applied_rate(applied);
            if seg.to_stream_time(start) != Some(a.media)
                || seg.to_running_time(start) != Some(ct(a.running))
            {
                return Ok(RateStepStatus::NotAdmitted);
            }
        }
        let now = self
            .pipeline
            .current_running_time()
            .ok_or_else(|| native("native rate final clock unavailable"))?
            .nseconds();
        let lead = i128::from(a.running) - i128::from(now);
        if self.began.elapsed() >= Duration::from_nanos(GATE_NS)
            || !(0..=i128::from(GATE_NS)).contains(&lead)
        {
            return Ok(RateStepStatus::NotAdmitted);
        }
        // The owner callback validates/advances source authority and native epoch.
        // After it succeeds, any failure is a real partial transition failure.
        let key = begin(self.seq)?;
        g.pitch.set_property("tempo", self.ratio as f32);
        let accepted = g.output.send_event(
            gst::event::Segment::builder(&audio)
                .seqnum(self.seq)
                .build(),
        ) && g.video_sink.send_event(
            gst::event::Segment::builder(&video)
                .seqnum(self.seq)
                .build(),
        );
        drop(self.gates.take());
        if !accepted
            || key.session != self.key.session
            || self.key.transition.0.checked_add(1) != Some(key.transition.0)
            || self.began.elapsed() > Duration::from_nanos(GATE_NS)
        {
            return Err(native("native rate committed segments refused"));
        }
        Ok(RateStepStatus::Applied {
            key,
            actual_rate: self.ratio,
            flowing: true,
        })
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.facts.deactivate();
    }
}
