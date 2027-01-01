use super::{advance, dry::DryAudio, source_window::SourceWindow};
use crate::{
    audio::retained_pcm::{PcmAuthority, PcmHandle},
    contracts::DeliveryKey,
    session::{
        FeasibilitySession, PlaybackState,
        retained_rate_carry::{CapturedAnchor, NativeWake, ReservedPcm, RetainedOutput},
    },
};
use gstreamer::{self as gst, prelude::*};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, String>;
const INITIAL_LEAD: Duration = Duration::from_millis(42);
/// Sleep this long or less, do not park: on Windows a park can last 15 ms longer than asked.
pub(crate) const PRECISE_WAIT: Duration = Duration::from_millis(1);
const HALF_SAMPLE: u64 = 10_416;
/// Without a step for this long, a speed change is made directly. When a computer cannot show the
/// pictures in time, none is early enough to start a step at, and waiting does not help. With
/// few pictures a second a step can rightly take until the end of the half second.
const NO_STEP: Duration = Duration::from_millis(600);
/// Without a step for this long, pictures are skipped until one is early enough. At 2x of a large
/// recording they can take as long to show as they last, and then each is due when its turn comes.
const STEP_OVERDUE: Duration = Duration::from_millis(60);
/// Without a picture for this long, none is coming. A decoder can keep the last ones, and so
/// hide the end of the pictures, until the file ends.
const NO_PICTURE: Duration = Duration::from_millis(500);
fn reason(e: impl std::fmt::Display) -> String {
    e.to_string()
}
/// The decoder has given all its sound to the tap, and all of it has been read.
fn sound_ended(tap: &gst::Pad) -> bool {
    tap.sticky_event::<gst::event::Eos>(0).is_some()
        && tap
            .parent_element()
            .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
            .is_some_and(|s| s.is_eos())
}
fn refill_horizon(now: u64, horizon: u64, endpoint: Option<u64>) -> u64 {
    endpoint
        .and_then(|t| t.checked_sub(now))
        .filter(|v| *v > 0)
        .map_or(horizon, |left| left.min(horizon))
}
fn has_complete_pcm(left: u64, ratio: f64) -> bool {
    const FRAME: u64 = 1_000_000_000u64.div_ceil(48_000);
    left >= FRAME && (left as f64 * ratio).round() >= FRAME as f64
}
fn preserve_subsample_picture(
    target: f64,
    offer: f64,
    interior: bool,
    front: u64,
    cut: u64,
    remaining: Option<u64>,
) -> bool {
    offer != target
        && interior
        && front == cut
        && remaining.is_some_and(|left| left > 0 && !has_complete_pcm(left, offer))
}
fn interior_input_span(span: u64, ratio: f64, left: u64) -> u64 {
    const PCM_FRAME_NS: u64 = 1_000_000_000u64.div_ceil(48_000);
    let source = (left as f64 * ratio).round() as u64;
    if left >= PCM_FRAME_NS && source >= PCM_FRAME_NS && left < 60_000_000 {
        span.min(source)
    } else {
        span
    }
}
fn time(n: u64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(n)
}

/// Choose an upcoming running-time position under the existing output horizon. If
/// the envelope just finished, it is too late to render at its original time.
/// The native sender already refills up to 14 ms during an active request.
/// A genuine earlier new picture always gets its native presentation first.
fn held_endpoint_time(
    deadline: u64,
    now: u64,
    next_picture: u64,
) -> std::result::Result<u64, &'static str> {
    let position = if deadline > now {
        if deadline - now > 60_000_000 {
            return Err("deadline outside future reservation horizon");
        }
        deadline
    } else {
        if now - deadline > 60_000_000 {
            return Err("past endpoint outside recovery horizon");
        }
        now.checked_add(14_000_000)
            .ok_or("future native running time overflow")?
    };
    if position >= next_picture {
        return Err("real picture due first");
    }
    Ok(position)
}

struct Request {
    serial: u64,
    target: f64,
    duration: Duration,
    began: Instant,
    interpolation_started: Option<Instant>,
    /// When the change began or its last step was confirmed.
    moved: Instant,
    /// The sound could not be handed over or no place for a step was found.
    declined: bool,
    held_without_new_picture: bool,
    first_cut: FirstCutWait,
}

#[derive(Default)]
struct FirstCutWait {
    requested_source_ns: u64,
    observed_cut: Option<(u64, u64)>,
    readback_polls: u32,
    empty_video_polls: u32,
    preceding_pictures: u32,
    short_source_polls: u32,
}
impl std::fmt::Debug for FirstCutWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirstCutWait")
            .field("requested_source_ns", &self.requested_source_ns)
            .field("observed_cut", &self.observed_cut)
            .field("readback_polls", &self.readback_polls)
            .field("empty_video_polls", &self.empty_video_polls)
            .field("preceding_pictures", &self.preceding_pictures)
            .field("short_source_polls", &self.short_source_polls)
            .finish()
    }
}

pub struct PlaybackCarry {
    pub output: RetainedOutput,
    wake: NativeWake,
    _notice: std::sync::Arc<dyn Fn() + Send + Sync>,
    audio: Option<(PcmHandle, gst::Pad)>,
    window: SourceWindow<PcmAuthority>,
    dry: Option<DryAudio>,
    anchor: Option<CapturedAnchor>,
    sequence: Option<gst::Seqnum>,
    request: Option<Request>,
    next_serial: u64,
    step: Option<advance::Step>,
    audio_eos_sent: bool,
    /// When a picture was last held or on its way to the output.
    pictured: Instant,
    first_deadline: Option<Instant>,
    warm_declined: bool,
    /// The output clock's present time, and the last look at it before it moved there.
    tick: (gst::ClockTime, Instant),
    looked: Instant,

    paused_mix: Option<(DeliveryKey, Duration)>,
    neutral_receipt: Option<ReservedPcm>,
    changed_speed: bool,
    faulted: bool,
    /// When playback last went on after a failure at a steady speed, and how often in a row.
    pub went_on: Option<(Instant, u32)>,
    key: DeliveryKey,
    held_capture: std::collections::VecDeque<crate::audio::CapturedAudio>,
}

struct DryTurn(gstreamer_app::AppSink);
impl Drop for DryTurn {
    fn drop(&mut self) {
        self.0
            .set_leaky_type(gstreamer_app::AppLeakyType::Downstream);
    }
}
impl DryTurn {
    fn begin(sink: gstreamer_app::AppSink) -> Option<Self> {
        if sink.leaky_type() == gstreamer_app::AppLeakyType::Downstream {
            sink.set_leaky_type(gstreamer_app::AppLeakyType::None);
            Some(DryTurn(sink))
        } else {
            None
        }
    }
}

impl PlaybackCarry {
    pub fn attach(mut output: RetainedOutput, native: &FeasibilitySession) -> Result<Self> {
        let audio = if let Some(handle) = native.pcm_handle() {
            let terminal = native.native_output().map_err(reason)?;
            output.attach_joint_terminals(native, &terminal)?;
            handle
                .set_owner_thread(std::thread::current())
                .map_err(reason)?;
            let dry_pad = handle
                .dry_sink()
                .map_err(reason)?
                .static_pad("sink")
                .ok_or("no original mix pad")?;
            Some((handle, dry_pad))
        } else {
            output.require_video_only(native)?;
            None
        };
        let wake = output.native_wake();
        let owner_thread = std::thread::current();
        let notice: std::sync::Arc<dyn Fn() + Send + Sync> =
            std::sync::Arc::new(move || owner_thread.unpark());
        wake.connect(&notice)?;
        Ok(Self {
            output,
            wake,
            _notice: notice,
            audio,
            window: SourceWindow::default(),
            dry: None,
            anchor: None,
            sequence: None,
            request: None,
            next_serial: 0,
            step: None,
            audio_eos_sent: false,
            pictured: Instant::now(),
            first_deadline: None,
            warm_declined: false,
            tick: (gst::ClockTime::ZERO, Instant::now()),
            looked: Instant::now(),

            paused_mix: None,
            neutral_receipt: None,
            changed_speed: false,
            faulted: false,
            went_on: None,
            key: native.timing_key(),
            held_capture: Default::default(),
        })
    }

    pub fn start(&mut self, target: f64, duration: Duration) -> Result<()> {
        if self.request.is_some() || self.step.is_some() {
            return Err("old rate request is still active".into());
        }
        self.next_serial = self
            .next_serial
            .checked_add(1)
            .ok_or("native request number exhausted")?;
        self.request = Some(Request {
            serial: self.next_serial,
            target,
            duration,
            began: Instant::now(),
            interpolation_started: None,
            moved: Instant::now(),
            declined: false,
            held_without_new_picture: false,
            first_cut: FirstCutWait::default(),
        });
        // A passive reservation with no live offer at command admission must
        // never make the foreground inherit what is left of its timeout. Keep a
        // new one that has not reached its first boundary, or one that still
        // owns a deferred original.
        if self.first_deadline.is_some_and(|end| {
            end.saturating_duration_since(Instant::now()) < Duration::from_millis(135)
        }) && self.dry.is_none()
            && let Some((handle, _)) = &self.audio
            && handle.held_cut().is_none()
            && (self.warm_declined || matches!(handle.deferred_pending(), Ok(false)))
        {
            handle.cancel_cut();
            self.first_deadline = None;
        }
        Ok(())
    }
    pub fn interrupt(&mut self, native: &mut FeasibilitySession) -> bool {
        if self.request.is_none() && self.step.is_none() {
            return false;
        }
        self.first_deadline = None;
        if let Some((handle, _)) = &self.audio {
            handle.cancel_cut();
        }
        let transfer_failed =
            self.request.is_some() && native.state() == PlaybackState::TransitionFailed;
        let partial = self
            .step
            .take()
            .is_some_and(|s| s.cancel(&mut self.output, native));
        if let Some(r) = self.request.take() {
            self.output.cancel(r.serial);
        }
        if self.sequence.is_none() {
            self.dry = None;
        }
        partial || transfer_failed
    }
    fn reset_source(&mut self, native: &mut FeasibilitySession) -> Result<()> {
        self.output.reset_after_transport(native, self.key)?;
        self.held_capture.clear();
        self.window = SourceWindow::default();
        self.dry = None;
        self.anchor = None;
        self.sequence = None;
        self.audio_eos_sent = false;
        self.pictured = Instant::now();
        self.first_deadline = None;
        self.warm_declined = false;
        self.paused_mix = None;
        self.neutral_receipt = None;
        self.changed_speed = false;
        self.step = None;
        self.key = native.timing_key();
        Ok(())
    }
    fn collect(&mut self, native: &FeasibilitySession) -> Result<()> {
        // Limit work per owner tick so controls, caption evaluation and Close
        // continue to be serviced even when decode can run ahead.
        if let Some((handle, pad)) = &self.audio {
            // While the owner is actively draining an armed ordinary
            // window, keep the front of the dry FIFO stable. Never hold
            // the stream across owner turns, a wait or a terminal submit.
            let preserve = self.first_deadline.is_some() && self.dry.is_none();
            let _turn = if preserve {
                let sink = handle
                    .dry_sink()
                    .map_err(reason)?
                    .downcast::<gstreamer_app::AppSink>()
                    .map_err(|_| "missing dry FIFO")?;
                DryTurn::begin(sink)
            } else {
                None
            };
            let mut monitored_span = None;
            // Reach the first opportunity to arm the ordinary cut before
            // draining a full burst of dry PCM. Keep the full repair budget
            // on every armed or requested turn.
            let first_pass = self.anchor.is_none()
                && self.first_deadline.is_none()
                && self.request.is_none()
                && self.dry.is_none();
            let mut remaining = if first_pass { 8usize } else { 16usize };
            while remaining > 0 {
                remaining -= 1;
                if self.dry.as_ref().is_some_and(|d| {
                    d.renderable_through()
                        .zip(d.scheduled_source())
                        .is_some_and(|(end, consumed)| end.saturating_sub(consumed) > 250_000_000)
                }) {
                    break;
                }
                let Some(block) = handle.pull_dry().map_err(reason)? else {
                    if sound_ended(pad) {
                        if let Some(dry) = &mut self.dry {
                            dry.mark_source_eos();
                        }
                    } else if self.request.is_some() || self.dry.is_some() {
                        handle.request_dry_wake().map_err(reason)?;
                    }
                    break;
                };
                if self.anchor.is_none() {
                    self.anchor = Some(self.output.dry_anchor(native, pad, &block.sample)?);
                }
                if let Some(dry) = &mut self.dry {
                    dry.append(block.sample.clone())?;
                }
                let optional_reservation = self.first_deadline.is_some()
                    && self.request.is_none()
                    && self.step.is_none()
                    && self.dry.is_none()
                    && self.sequence.is_none()
                    && self.neutral_receipt.is_none();
                let only_observing = self.dry.is_none() && self.first_deadline.is_none();
                if optional_reservation && handle.may_defer(&block, remaining).map_err(reason)? {
                    break;
                }
                if self.dry.is_some() {
                    self.window.push(block.sample, block.authority, false)?;
                    continue;
                }
                if self.first_deadline.is_some() && monitored_span.is_none() {
                    let rate = native.snapshot().map_err(reason)?.rate;
                    monitored_span = Some((12_000_000. * rate).round() as u64);
                }
                let transfer = handle
                    .transfer(self.key, self.first_deadline, &block)
                    .map_err(reason)?;
                let bounded = transfer.bounded();
                if let Some(originals) = handle
                    .fill_missing(
                        self.window.latest(),
                        &block,
                        optional_reservation,
                        remaining,
                    )
                    .map_err(reason)?
                {
                    remaining -= originals.len();
                    for original in originals {
                        self.window.push_observed(
                            original.sample,
                            original.authority,
                            false,
                            bounded,
                        )?;
                    }
                }
                let new_run = self.window.push_observed(
                    block.sample,
                    block.authority,
                    only_observing || optional_reservation,
                    bounded,
                )?;
                let withdrawn = new_run && optional_reservation;
                transfer
                    .publish(self.window.charge(), || {
                        if withdrawn {
                            None
                        } else {
                            monitored_span.and_then(|span| self.window.protection(span))
                        }
                    })
                    .map_err(reason)?;
                if withdrawn {
                    // Coverage is revoked above, including any held cut.
                    // Allow new originals on this same live passive ticket
                    // only. Do not extend it or issue a second passive ticket.
                    if bounded {
                        self.warm_declined = true;
                    }
                    self.anchor = Some(self.output.dry_anchor(
                        native,
                        pad,
                        self.window.latest().ok_or("missing fresh original PCM")?,
                    )?);
                }
            }
        }
        let queued_pictures = if self.request.is_some() || self.step.is_some() {
            3
        } else {
            1
        };
        for _ in 0..queued_pictures {
            if self.output.deferred()
                || self.output.held() >= queued_pictures
                || !self.output.try_receive(native)?
            {
                break;
            }
        }
        Ok(())
    }
    fn present_before(&mut self, native: &FeasibilitySession, bound: Option<u64>) -> Result<()> {
        if self.output.has_submitted_frame() {
            self.output.try_readback()?;
        }
        if self.output.held() == 0 || self.output.has_submitted_frame() {
            return Ok(());
        }
        let Some(anchor) = &self.anchor else {
            return Ok(());
        };
        self.output.skip_late(native, Some(anchor), None)?;
        if bound.is_none_or(|at| self.output.front().is_ok_and(|p| p.source < at)) {
            self.output.submit_current(native, anchor)?;
        }
        Ok(())
    }
    pub fn reservation_wait(&self, normal: Duration) -> Duration {
        // Only once a picture was shown can the next one start a step, and at 60 pictures a
        // second and 1.75x that one is due 10 ms later. The wake-up for a shown picture was
        // seen to go missing, and the sound sent ahead lasts for one 10 ms clock step only.
        let normal = if self.pending_terminal() || self.request.is_some() {
            normal.min(PRECISE_WAIT)
        } else {
            normal
        };
        // One extra wake at the foreground lead boundary at most.
        if let Some(request) = &self.request
            && request.interpolation_started.is_none()
            && request.duration >= Duration::from_millis(160)
            && self.first_deadline.is_some()
            && let Some(left) = INITIAL_LEAD.checked_sub(request.began.elapsed())
        {
            left.min(normal)
        } else {
            normal
        }
    }
    /// A smooth change needs sound and picture to change in step.
    pub fn one_track_left(&self) -> bool {
        let Some((_, tap)) = &self.audio else {
            return false;
        };
        let silent = match &self.dry {
            Some(_) => self.audio_eos_sent,
            None => sound_ended(tap) && self.first_deadline.is_none_or(|end| Instant::now() >= end),
        };
        let blind = !self.output.has_picture()
            && (self.output.input_ended() || self.pictured.elapsed() > NO_PICTURE);
        self.step.is_none() && (silent || blind)
    }
    pub fn pending_terminal(&self) -> bool {
        self.step.is_some()
    }
    /// The change cannot go on in steps.
    pub fn stuck(&self) -> bool {
        self.step.is_none()
            && (self.request.as_ref()).is_some_and(|r| r.declined || r.moved.elapsed() > NO_STEP)
    }
    /// A step is on its way and still worth waiting for. This ends before the step's own
    /// deadline, and also when the output clock stands still.
    pub fn step_due(&self) -> bool {
        (self.step.as_ref()).is_some_and(|s| s.began.elapsed() < Duration::from_millis(250))
    }
    pub fn watch_ready(&self, native: &FeasibilitySession) -> Option<(NativeWake, u64)> {
        (native.state() == PlaybackState::Playing || self.pending_terminal())
            .then(|| (self.wake.clone(), self.wake.observed()))
    }
    pub fn paired(&self) -> bool {
        self.audio.is_some()
    }

    pub(crate) fn awaiting_neutral(&self) -> bool {
        self.sequence.is_some() && !self.changed_speed && self.neutral_receipt.is_some()
    }
    pub fn pause(&mut self, native: &mut FeasibilitySession) -> Result<()> {
        if self.first_deadline.take().is_some()
            && let Some((p, _)) = &self.audio
        {
            p.cancel_cut();
        }
        self.warm_declined = false;
        let was_playing = native.state() == PlaybackState::Playing;
        if was_playing && self.key != native.timing_key() {
            // A direct change just before this pause started anew.
            self.reset_source(native)?;
        }
        let turn = was_playing
            .then(|| self.output.begin_display_pause())
            .flatten();
        if self.sequence.is_none() || !was_playing {
            native.pause().map_err(reason)?;
            if was_playing {
                self.anchor = None;
                self.window = SourceWindow::default();
                self.output.preroll_paused_display(native, turn)?;
            }
            return Ok(());
        }
        // Pausing retires the processed PCM grant. Keep the exact paused
        // playhead for the next Play; an intervening seek supersedes it.
        let restore = self.changed_speed || self.neutral_receipt.is_none();
        native
            .pause_mix(restore && self.audio.is_some())
            .map_err(reason)?;
        if restore {
            self.paused_mix = Some((
                native.timing_key(),
                native.retained_pause_position().map_err(reason)?,
            ));
        } else {
            self.dry = None;
            self.sequence = None;
            self.anchor = None;
            self.neutral_receipt = None;
            self.window = SourceWindow::default();
        }
        self.output.preroll_paused_display(native, turn)
    }
    pub fn restore_paused_mix(&mut self, native: &mut FeasibilitySession) -> Result<()> {
        self.pictured = Instant::now();
        if let Some((key, position)) = self.paused_mix
            && key == native.timing_key()
            && native.state() == PlaybackState::Paused
        {
            native.seek(position).map_err(reason)?;
        }
        self.paused_mix = None;
        Ok(())
    }
    pub fn capture(
        &mut self,
        native: &mut FeasibilitySession,
        public: DeliveryKey,
    ) -> std::result::Result<Option<crate::audio::CapturedAudio>, crate::session::SessionError>
    {
        if self.held_capture.front().is_some_and(|a| a.key == public) {
            return Ok(self.held_capture.pop_front());
        }
        if self.step.is_none() {
            self.held_capture.clear();
        }
        if self.held_capture.len() >= 8 {
            return Ok(None);
        }
        let sample = native.capture(Duration::ZERO)?;
        if let Some(ref a) = sample
            && self
                .step
                .as_ref()
                .is_some_and(|s| s.id().key == a.key && a.key != public)
        {
            self.held_capture.push_back(sample.unwrap());
            return Ok(None);
        }
        Ok(sample)
    }
    pub fn begin_rebuild(
        &mut self,
        native: &mut FeasibilitySession,
    ) -> Result<crate::session::retained_rate_carry::Rebind> {
        let token = self.output.begin_graph_replacement(native)?;
        self.release_source();
        Ok(token)
    }
    pub fn begin_accepted_rebuild(
        &mut self,
        native: &mut FeasibilitySession,
        previous: DeliveryKey,
    ) -> Result<crate::session::retained_rate_carry::Rebind> {
        let token = self
            .output
            .begin_graph_replacement_after_accept(native, previous)?;
        self.release_source();
        Ok(token)
    }
    fn release_source(&mut self) {
        if let Some((handle, _)) = self.audio.take() {
            handle.cancel_cut();
        }
        self.held_capture.clear();
        self.window = SourceWindow::default();
        self.anchor = None;
        self.sequence = None;
        self.audio_eos_sent = false;
        self.first_deadline = None;
        self.warm_declined = false;
        self.paused_mix = None;
        self.step = None;
        self.neutral_receipt = None;
        self.changed_speed = false;
        self.dry = None;
        self.request = None;
    }
    pub fn finish_rebuild(
        &mut self,
        native: &FeasibilitySession,
        token: &crate::session::retained_rate_carry::Rebind,
    ) -> Result<()> {
        let Some(handle) = native.pcm_handle() else {
            self.output.finish_video_only_replacement(native, token)?;
            self.key = native.timing_key();
            self.faulted = false;
            return Ok(());
        };
        let terminal = native.native_output().map_err(reason)?;
        handle
            .set_owner_thread(std::thread::current())
            .map_err(reason)?;
        let pad = handle
            .dry_sink()
            .map_err(reason)?
            .static_pad("sink")
            .ok_or("replacement dry source pad missing")?;
        self.output
            .finish_graph_replacement(native, token, &terminal)?;
        self.audio = Some((handle, pad));
        self.key = native.timing_key();
        self.faulted = false;
        Ok(())
    }
    pub fn fence_failed_output(&mut self, native: &mut FeasibilitySession) -> Result<()> {
        self.faulted = true;
        native
            .fail_retained_output(&self.output.graph()?)
            .map_err(reason)
    }
    fn prime_current(
        &mut self,
        native: &FeasibilitySession,
        graph: &gst::Pipeline,
        now: gst::ClockTime,
    ) -> Result<()> {
        if self.first_deadline.is_none() {
            let (handle, pad) = self.audio.as_ref().unwrap();
            let seq = pad
                .sticky_event::<gst::event::Segment>(0)
                .ok_or("original sequence missing")?
                .seqnum();
            let Some(lead) = handle.ordinary_reservation_lead(self.key, seq) else {
                return Ok(());
            };
            let source = self
                .window
                .mapped_source(now + time(lead))
                .ok_or("native source clock missing")?;
            let deadline = Instant::now() + Duration::from_millis(180);
            let rate = native.snapshot().map_err(reason)?.rate;
            let span = (12_000_000. * rate).round() as u64;
            handle
                .reserve_covered(
                    self.key,
                    seq,
                    source,
                    deadline,
                    self.window.protection(span),
                )
                .map_err(reason)?;

            self.first_deadline = Some(deadline);
            if let Some(request) = &mut self.request {
                request.first_cut.requested_source_ns = source.nseconds();
            }
        }
        if self.dry.is_none() {
            let (port, pad) = self.audio.as_ref().unwrap();
            let Some(cut) = port.held_cut() else {
                if self
                    .first_deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    let too_late = port.cut_offered();
                    port.cancel_cut();
                    // No sound is left to hand over. The end of the file cancels the change.
                    if self.request.is_some() && sound_ended(pad) {
                        return Ok(());
                    }
                    self.first_deadline = None;

                    // The next turn tries again if only this thread was late, or without a request.
                    // At 0.1x one block of the ordinary sound can outlast several tries, and only
                    // its end allows the handover.
                    if let Some(r) = &mut self.request {
                        r.declined = !too_late;
                    }
                    return Ok(());
                }
                if self.request.is_none()
                    && self.first_deadline.is_some_and(|end| Instant::now() < end)
                {
                    port.wake_passive_supply().map_err(reason)?;
                }
                return Ok(());
            };
            if let Some(r) = &mut self.request {
                r.first_cut.observed_cut = Some((cut.source.nseconds(), cut.running.nseconds()));
            }
            if cut.source != cut.prior_end || cut.original_key != self.key {
                return Err("original handoff lost its source boundary".into());
            }
            let source = cut.source.nseconds();
            let rate = native.snapshot().map_err(reason)?.rate;
            let span = (12_000_000. * rate).round() as u64;
            if !self.window.ready_for_cut(source, span)? {
                if let Some(r) = &mut self.request {
                    r.first_cut.short_source_polls += 1;
                }
                return Ok(());
            }
            if !crate::audio::retained_pcm::owner_can_consume(now, cut.running) {
                return Ok(());
            }

            if !port.claim_dsp(&cut).map_err(reason)? {
                return Ok(());
            }
            let mut audio = self.window.start_dsp(source)?;
            use gst::glib::translate::IntoGlib;
            audio.align_direct(
                cut.original_key,
                cut.original_seq.into_glib(),
                source,
                cut.running.nseconds(),
                &port.replaced_sound(&cut),
            )?;
            let reserved = audio.reserve(graph, source, cut.running.nseconds(), rate, span)?;
            if reserved.prefix.is_some() {
                return Err("unexpected prefix at original audio boundary".into());
            }
            if graph
                .current_running_time()
                .is_none_or(|t| t >= cut.running)
                || port.held_cut().as_ref() != Some(&cut)
            {
                return Ok(());
            }
            let p = &reserved.packet;
            let authority = self
                .window
                .submission_proof(&audio, &p.dry, p.source_first_frame_ns)
                .ok_or("original audio grant expired before handoff")?;
            if let Err(error) = port.send_span(
                authority,
                self.key,
                cut.original_seq,
                &p.segment,
                &p.wet,
                time(p.source_first_frame_ns),
                time(p.source_end_ns),
            ) {
                // The hold ran out since the check above. Nothing was handed over.
                if port.cut_missed(&cut) {
                    return Ok(());
                }
                self.faulted = port.retired(authority);
                return Err(reason(error));
            }

            self.neutral_receipt = Some(ReservedPcm {
                dry: p.dry.clone(),
                wet: p.wet.clone(),
                segment: p.segment.clone(),
                source_key: p.source_key,
                source_sequence: p.source_sequence,
                source_ns: p.source_ns,
                running_ns: p.running_ns,
                clock: p.clock.clone(),
                base: p.base,
            });
            audio.accept(reserved)?;
            self.dry = Some(audio);
            self.sequence = Some(cut.original_seq);
            self.first_deadline = None;
        }
        Ok(())
    }
    /// The output may have no free slot when a step starts, so this repeats while it waits.
    fn supply_step(&mut self) -> Result<()> {
        let (Some(step), Some(dry), Some((handle, _))) = (&self.step, &mut self.dry, &self.audio)
        else {
            return Ok(());
        };
        if dry.scheduled_source().is_none_or(|sent| sent >= step.until) {
            return Ok(());
        }
        let (id, slots) = (step.id(), handle.available_receipt_slots());
        dry.send_current_limited(
            step.until,
            slots.map_err(reason)?,
            |source, start, end, segment, buffer| {
                let proof = self
                    .window
                    .proof(source)
                    .ok_or("original PCM grant expired")?;
                let (start, end) = (time(start), time(end));
                handle
                    .send_span(proof, id.key, id.sequence, segment, buffer, start, end)
                    .map_err(reason)
            },
        )?;
        Ok(())
    }
    fn supply_due_audio(
        &mut self,
        now: gst::ClockTime,
        horizon: u64,
        past_picture: bool,
    ) -> Result<()> {
        let (Some(dry), Some(seq)) = (&mut self.dry, self.sequence) else {
            return Ok(());
        };
        if self.audio_eos_sent {
            return Ok(());
        }
        let handle = &self
            .audio
            .as_ref()
            .ok_or("retained audio output missing")?
            .0;
        let horizon = if !past_picture
            && self.request.is_some()
            && self.output.first_interior_deadline().is_none()
        {
            refill_horizon(now.nseconds(), horizon, self.output.ramp_deadline())
        } else {
            horizon
        };
        let wanted = dry.source_at_running((now + time(horizon)).nseconds());
        if let (Some(mut end), Some(limit), Some(already)) =
            (wanted, dry.renderable_through(), dry.scheduled_source())
        {
            end = end.min(limit);
            if self.request.is_some() && self.output.held() > 0 {
                // Preserve the first future native picture as a possible speed cut. Sending
                // rounds to the nearest sample, so aim half a sample lower: just past its
                // start, this picture is refused, and at 25 or 50 a second so is every other.
                let soon = |ms: u64| now.nseconds() + ms * 1_000_000;
                end = if !past_picture {
                    end.min(self.output.front()?.source.saturating_sub(HALF_SAMPLE))
                } else if dry.scheduled_running_ns().is_some_and(|e| e < soon(6)) {
                    end.min(dry.source_at_running(soon(8)).unwrap_or(end))
                } else {
                    return Ok(());
                };
            }
            // Refill in batches. A source callback arriving a few microseconds
            // early must not consume a whole receipt slot for just one sample.
            let refill = dry
                .scheduled_running_ns()
                .is_none_or(|next| next <= now.nseconds().saturating_add(horizon / 2));
            if end > already && refill {
                let slots = handle.available_receipt_slots().map_err(reason)?;
                if slots == 0
                    && dry
                        .scheduled_running_ns()
                        .is_some_and(|last| now.nseconds().saturating_sub(last) >= 250_000_000)
                {
                    return Err(
                        "native audio still has no free receipt after all scheduled PCM was due"
                            .into(),
                    );
                }
                dry.send_current_limited(end, slots, |source, start, end, segment, buffer| {
                    let proof = self
                        .window
                        .proof(source)
                        .ok_or("original PCM grant expired")?;
                    handle
                        .send_span(
                            proof,
                            self.key,
                            seq,
                            segment,
                            buffer,
                            time(start),
                            time(end),
                        )
                        .map_err(reason)
                })?;
            }
        }
        if dry.completely_scheduled() {
            handle.finish_drain().map_err(reason)?;
            self.audio_eos_sent = true;
        }
        Ok(())
    }
    pub fn poll(&mut self, native: &mut FeasibilitySession) -> Result<Option<(DeliveryKey, f64)>> {
        // On every pass: a tick that began during a step is already partly over after it.
        let look = Instant::now();
        if self.output.has_picture() {
            self.pictured = look;
        }
        if let Ok(graph) = self.output.graph()
            && let Some(now) = graph.current_running_time()
            && self.tick.0 != now
        {
            self.tick = (now, self.looked);
        }
        self.looked = look;
        let done = self.advance(native)?;
        // The device clock stands still for 10 ms at a time. When the sound ends before its
        // next move, sound sent after that comes too late, and so does the picture it stopped
        // at. Shortly before, send some past that picture, unless it just started a step.
        if done.is_none()
            && !self.faulted
            && self.request.is_some()
            && self.step.is_none()
            && native.state() == PlaybackState::Playing
            && self.tick.1.elapsed() >= Duration::from_millis(6)
        {
            self.supply_due_audio(self.tick.0, 14_000_000, true)?;
        }
        Ok(done)
    }
    fn advance(&mut self, native: &mut FeasibilitySession) -> Result<Option<(DeliveryKey, f64)>> {
        if self.faulted {
            return Ok(None);
        }
        if self
            .request
            .as_ref()
            .is_some_and(|r| r.target == 1.0 && r.interpolation_started.is_some())
        {
            self.output.graph()?;
        }
        if !matches!(
            native.state(),
            PlaybackState::Paused | PlaybackState::Playing
        ) {
            return Ok(None);
        }
        if self.step.is_none() && self.key != native.timing_key() {
            self.reset_source(native)?;
        }
        if self.audio.is_none() {
            self.collect(native)?;
            if self.output.has_submitted_frame() {
                self.output.try_readback_video_only(native)?;
            }
            if !self.output.has_submitted_frame() && self.output.held() > 0 {
                if native.state() == PlaybackState::Playing {
                    self.output.skip_late(native, None, None)?;
                }
                self.output.submit_video_only(native)?;
            }
            self.output.forward_eos_if_drained()?;
            return Ok(None);
        }
        if native.state() != PlaybackState::Playing {
            return Ok(None);
        }
        if let Some(step) = &mut self.step {
            let port = &self.audio.as_ref().unwrap().0;
            let mut completed = None;
            for _ in 0..8 {
                let actual = port.poll_rendered().map_err(reason)?;
                completed = step.poll(&mut self.output, native, actual.as_ref())?;
                if completed.is_some() || actual.is_none() {
                    break;
                }
            }
            let Some(done) = completed else {
                self.supply_step()?;
                return Ok(None);
            };
            let applied_at = self.output.graph()?.current_running_time();
            self.step = None;
            self.key = done.video.key;
            self.changed_speed = true;
            self.sequence = Some(done.video.sequence);
            self.anchor = Some(done.video.accepted_audio_anchor);
            if let Some(request) = self.request.as_mut() {
                request.moved = Instant::now();
                request.held_without_new_picture =
                    done.video.held.is_some() && done.ratio != request.target;
            }
            if self
                .request
                .as_ref()
                .is_some_and(|r| r.target == done.ratio)
            {
                self.request = None;
            }
            // Only a completed interior can grant an extra service turn.
            // The existing endpoint reservation horizon is 60 ms. Return
            // through command handling, cancellation and normal publication.
            if self.request.is_some()
                && self
                    .output
                    .ramp_deadline()
                    .zip(applied_at)
                    .is_some_and(|(end, now)| end.saturating_sub(now.nseconds()) <= 60_000_000)
            {
                (self._notice)();
            }
            return Ok(Some((self.key, done.ratio)));
        }
        // Retire any previously acknowledged continuous output before scheduling its successors.
        for _ in 0..8 {
            let Some(rendered) = self
                .audio
                .as_ref()
                .unwrap()
                .0
                .poll_rendered()
                .map_err(reason)?
            else {
                break;
            };
            if let Some(expected) = &self.neutral_receipt {
                self.output
                    .bind_unchanged_audio_clock(native, &rendered, expected)?;

                self.neutral_receipt = None;
            }
        }
        if self
            .request
            .as_ref()
            .is_some_and(|r| r.target == 1.0 && r.interpolation_started.is_some())
        {
            self.output.graph()?;
        }
        self.collect(native)?;
        // After the last sound, the pictures go on by the clock alone.
        if self.dry.is_none()
            && (self.request.is_none() || self.anchor.is_none())
            && let Some((port, tap)) = &self.audio
            && sound_ended(tap)
        {
            // No warm-up can finish now, and it would hold back the last sound.
            if self.first_deadline.take().is_some() {
                port.cancel_cut();
            }
            if self.output.has_submitted_frame() {
                self.output.readback_by_clock(native)?;
            }
            if !self.output.has_submitted_frame() && self.output.held() > 0 {
                self.output.skip_late(native, None, None)?;
                self.output.dispatch_original(native)?;
            }
            self.output.forward_eos_if_drained()?;
            return Ok(None);
        }
        let graph = self.output.graph()?;
        let Some(now) = graph.current_running_time() else {
            return Ok(None);
        };
        if self.dry.is_none() && self.anchor.is_some() {
            // After an explicit non-unity startup the direct tempo processor
            // is already running. Prepare exactly that same speed while the
            // original picture/clock continue; a later request still owns its
            // full measured command interval.
            let nonunity = self
                .window
                .latest()
                .and_then(|s| s.segment()?.downcast_ref::<gst::ClockTime>())
                .is_some_and(|s| s.rate() != 1.);
            if self.request.is_some()
                || (nonunity && (!self.warm_declined || self.first_deadline.is_some()))
            {
                // The current ordinary route stays in charge until all source
                // material through the lookahead has been checked.
                if !self
                    .audio
                    .as_ref()
                    .unwrap()
                    .0
                    .deferred_pending()
                    .map_err(reason)?
                    && let Err(error) = self.prime_current(native, &graph, now)
                {
                    // A warm-up that handed nothing over leaves the ordinary sound
                    // playing. Only a request or a begun handoff can fail here.
                    if self.request.is_some() || self.neutral_receipt.is_some() || self.faulted {
                        return Err(error);
                    }
                    self.audio.as_ref().unwrap().0.cancel_cut();
                    self.first_deadline = None;
                    self.warm_declined = true;
                }
            }
        }
        self.supply_due_audio(
            now,
            if self.request.is_some() {
                14_000_000
            } else {
                40_000_000
            },
            false,
        )?;
        if self.request.is_none() {
            let run = (now + time(25_000_000)).nseconds();
            let due = self
                .dry
                .as_ref()
                .and_then(|d| d.source_at_running(run))
                .or_else(|| self.window.mapped_source(time(run)).map(|v| v.nseconds()));
            if due.is_some() {
                self.present_before(native, due)?;
            }
            self.output.forward_eos_if_drained()?;
            return Ok(None);
        }
        let request = self.request.as_mut().unwrap();
        let Some(anchor) = &self.anchor else {
            return Ok(None);
        };
        // A new selection may have an outstanding warmup when speed is
        // requested. Honor the ordinary reservation lead, then sample the
        // running clock with that live ticket. No change is allowed before
        // the genuine neutral receipt, including after a failed warmup.
        // After the last sound no change can start either, and the end of the file cancels it.
        let awaiting_original =
            self.neutral_receipt.is_some() || self.dry.is_none() || self.audio_eos_sent;
        if request.interpolation_started.is_none()
            && (!awaiting_original
                || self.neutral_receipt.is_some()
                || (self.first_deadline.is_some_and(|end| Instant::now() < end)
                    && (native.snapshot().map_err(reason)?.rate == 1.
                        || (request.duration >= Duration::from_millis(160)
                            && request.began.elapsed() >= INITIAL_LEAD))))
        {
            self.output.request_with_duration(
                native,
                anchor,
                request.serial,
                request.target,
                request.duration,
            )?;
            let started = Instant::now();
            request.interpolation_started = Some(started);
        }
        if awaiting_original {
            let run = now + time(25_000_000);
            let due = self
                .dry
                .as_ref()
                .and_then(|d| d.source_at_running(run.nseconds()))
                .or_else(|| self.window.mapped_source(run).map(|t| t.nseconds()));
            self.present_before(native, due)?;
            self.output.forward_eos_if_drained()?;
            return Ok(None);
        }
        let began = request
            .interpolation_started
            .ok_or("missing rate envelope")?;
        if !self
            .output
            .first_tick_ready(now.nseconds(), began.elapsed())?
        {
            let due = self
                .dry
                .as_ref()
                .and_then(|d| d.source_at_running((now + time(25_000_000)).nseconds()));
            if self.output.held() > 0
                && !self.output.has_submitted_frame()
                && self.output.first_interior_deadline().is_some()
                && native.snapshot().map_err(reason)?.rate <= 0.25
            {
                // At most the old audio before the earliest held cut, or the
                // upcoming picture if sooner. Reserve a whole source sample for
                // rounding. No proposal or interpolation before the first tick.
                let elapsed = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let next = self.output.next_picture_running(anchor)?;
                let room = next.saturating_sub(now.nseconds()).saturating_sub(250_000);
                let horizon = 49_000_000u64.saturating_sub(elapsed).min(room);
                if horizon > 14_000_000 {
                    self.supply_due_audio(now, horizon, false)?;
                }
            }
            self.present_before(native, due)?;
            return Ok(None);
        }
        if self.output.has_submitted_frame() {
            self.output.try_readback()?;
        }
        if self.output.has_submitted_frame() || self.output.held() == 0 {
            if self.output.has_submitted_frame() {
                request.first_cut.readback_polls += 1;
            } else {
                request.first_cut.empty_video_polls += 1;
            }
            // No picture is left to finish the change at the end of the file. The end cancels it.
            self.output.forward_eos_if_drained()?;
            return Ok(None);
        }
        let sent = (self.dry.as_ref())
            .and_then(|dry| dry.scheduled_source())
            .filter(|_| request.moved.elapsed() > STEP_OVERDUE);
        self.output.skip_late(native, Some(anchor), sent)?;
        let (offer, span) = {
            let picture = self.output.front()?;
            let dry = self.dry.as_mut().unwrap();
            let running = self.output.next_picture_running(anchor)?;
            let now = graph
                .current_running_time()
                .ok_or("clock stopped choosing next picture")?;
            // A speed cut inside a held picture legitimately keeps the existing
            // image. Present the next original picture at that speed if it falls
            // within this ramp, before assigning it to a later speed instead.
            if request.held_without_new_picture
                && self
                    .output
                    .ramp_deadline()
                    .is_some_and(|end| running <= end)
            {
                self.output.submit_current(native, anchor)?;
                request.held_without_new_picture = false;
                return Ok(None);
            }
            // No margin here: a device clock moves in 10 ms steps, and pictures can come as
            // often. Each would then be just as far ahead, and none could start the last step.
            // One that gets late meanwhile is refused below. It is then shown at the present
            // speed, or skipped if the next one is due as well.
            if running <= now.nseconds()
                || dry
                    .scheduled_source()
                    .is_some_and(|end| picture.source < end)
            {
                // The sink takes one picture at a time. Given one before its time, it would
                // wait for the next clock step and beyond, and at 120 a second no picture
                // after it could start the last step in time.
                if running > now.nseconds() {
                    return Ok(None);
                }
                let ready = dry
                    .renderable_through()
                    .ok_or("original mixed source not ready")?;
                // Many files round times to 1 ms, so the next picture may start that much
                // before this one's end. Sound sent past its start would bar a step there.
                let until = (picture.source
                    + self
                        .output
                        .front_rate_span()?
                        .saturating_sub(1_000_000)
                        .min((12_000_000. * native.snapshot().map_err(reason)?.rate) as u64))
                .min(ready);
                if dry.scheduled_source().is_some_and(|end| until > end) {
                    let seq = self.sequence.ok_or("missing active sink sequence")?;
                    let handle = &self.audio.as_ref().unwrap().0;
                    let slots = handle.available_receipt_slots().map_err(reason)?;
                    let finished =
                        dry.send_current_limited(until, slots, |source, start, end, seg, b| {
                            let proof = self
                                .window
                                .proof(source)
                                .ok_or("original PCM grant expired")?;
                            self.audio
                                .as_ref()
                                .unwrap()
                                .0
                                .send_span(proof, self.key, seq, seg, b, time(start), time(end))
                                .map_err(reason)
                        })?;
                    if !finished {
                        return Ok(None);
                    }
                }
                self.output.submit_current(native, anchor)?;
                return Ok(None);
            }
            // A rendered interior already established this envelope. If its
            // finish is in the current packet horizon and the next genuine
            // picture is later, try the first actual PCM grid point at/after
            // the endpoint while the previously presented picture still holds.
            let endpoint_offer = if self.output.first_interior_deadline().is_none() {
                self.output.ramp_deadline().and_then(|end| {
                    let aim = held_endpoint_time(end, now.nseconds(), running);
                    let aim = aim.ok()?;
                    let mapped = dry.source_at_running(aim)?;
                    let at = mapped.max(dry.scheduled_source()?);
                    let first = dry.held_cut_source(at).ok()?;
                    [
                        Some(first),
                        first
                            .checked_add(20_834)
                            .and_then(|n| dry.held_cut_source(n).ok()),
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|&t| t < picture.source)
                    .find_map(|t| {
                        let offer = self.output.prepare_held_at(native, anchor, t);
                        let offer = offer.ok()?;
                        (offer.running >= aim && offer.ratio == request.target)
                            .then_some((offer, picture.source - t))
                    })
                })
            } else {
                None
            };
            // A held endpoint must leave an actual wet sample before the
            // next picture. Otherwise select a fresh full picture normally.
            let endpoint_offer = match endpoint_offer {
                Some((offer, len)) if dry.projects_packet(offer.source, offer.ratio, len)? => {
                    Some((offer, len))
                }
                _ => None,
            };
            let attempted = if let Some(endpoint) = endpoint_offer {
                Ok(endpoint)
            } else {
                advance::choose_cut_before(
                    &self.output,
                    native,
                    anchor,
                    dry,
                    now.nseconds(),
                    self.output
                        .first_interior_deadline()
                        .map(|deadline| (deadline, running)),
                )
            };
            match attempted {
                // Only native time elapsed. No source was consumed and no new
                // epoch was submitted. Re-read the presenter clock on the next tick.
                Err(e) if e == "already late before proposed native cut" => {
                    request.first_cut.preceding_pictures += 1;
                    return Ok(None);
                }
                // Nothing was handed over yet, so the speed can still change directly.
                Err(_e) => {
                    request.declined = true;
                    return Ok(None);
                }
                value => value?,
            }
        };
        if preserve_subsample_picture(
            request.target,
            offer.ratio,
            self.output.first_interior_deadline().is_none(),
            self.output.front()?.source,
            offer.source,
            self.output
                .ramp_deadline()
                .and_then(|end| end.checked_sub(offer.running)),
        ) {
            // No complete real stereo output interval can represent this last
            // intermediate. Deliver its actual picture at the already accepted
            // rate. The target still needs a new authenticated terminal cut.
            self.output.submit_current(native, anchor)?;
            return Ok(None);
        }
        // An interior may use less than its usual 60 ms when the same
        // physical envelope ends during this held picture. Preserve every
        // sample and the normal DSP cursor, stopping the current-rate grant
        // at the sample grid around the genuine future endpoint.
        let span = if offer.ratio != request.target {
            let left = self
                .output
                .ramp_deadline()
                .and_then(|end| end.checked_sub(offer.running));
            left.map_or(span, |remaining| {
                interior_input_span(span, offer.ratio, remaining)
            })
        } else {
            span
        };
        let dry = self.dry.as_mut().unwrap();
        // Nothing more is handed over until the step is confirmed, and that is when the output
        // has taken all of its first packet. Keep that one short and send enough behind it to
        // last until then, about 25 ms. A picture due sooner could not start a step anyway.
        let output = |ms: f64| (ms * 1_000_000. * offer.ratio).round() as u64;
        let ready = dry.renderable_through().unwrap_or(0);
        let ready = ready.saturating_sub(offer.source);
        let whole = span.min(output(60.)).max(ready.min(output(30.)));
        let span = whole.min(output(5.));
        // Half a sample less, because sending rounds to the nearest one. See supply_due_audio.
        let until = offer.source + whole.saturating_sub(HALF_SAMPLE);
        if !dry.projects_packet(offer.source, offer.ratio, span)? {
            if self.output.first_interior_deadline().is_none()
                && offer.ratio != request.target
                && self.output.front()?.source == offer.source
            {
                // The old rate remains authoritative. No prefix was sent,
                // no offer committed, and the pending target keeps its deadline.

                self.output.submit_current(native, anchor)?;
                return Ok(None);
            }
            return Err(format!(
                "no distinct PCM offset for proposed cut source={} span={} rate={}",
                offer.source, span, offer.ratio
            ));
        }
        if ready < whole {
            return Ok(None);
        }
        let handle = &self.audio.as_ref().unwrap().0;
        if let Some(seq) = self.sequence
            && dry.scheduled_source().is_some_and(|end| end < offer.source)
        {
            // Already playable prefix stays in the prior epoch. Advance the
            // DSP only after each successful send, even if the later cut expires.
            let slots = handle.available_receipt_slots().map_err(reason)?;
            let finished = dry.send_cut_prefix_limited(
                offer.source,
                offer.running,
                slots,
                |source, start, end, segment, buffer| {
                    let proof = self
                        .window
                        .proof(source)
                        .ok_or("original prefix grant expired")?;
                    handle
                        .send_span(
                            proof,
                            self.key,
                            seq,
                            segment,
                            buffer,
                            time(start),
                            time(end),
                        )
                        .map_err(reason)
                },
            )?;
            if !finished {
                return Ok(None);
            }
        }
        if handle.available_receipt_slots().map_err(reason)? == 0 {
            return Ok(None);
        }
        let reserved = dry.reserve(&graph, offer.source, offer.running, offer.ratio, span)?;
        if reserved.prefix.is_some() {
            return Err("original output prefix was not fully scheduled".into());
        }
        let proof = self
            .window
            .submission_proof(
                dry,
                &reserved.packet.dry,
                reserved.packet.source_first_frame_ns,
            )
            .ok_or("original cut grant expired")?;
        let end = time(reserved.packet.source_end_ns);
        let start = time(reserved.packet.source_first_frame_ns);
        let previous = native.timing_key();
        let step = advance::Step::begin(
            &mut self.output,
            native,
            offer,
            &reserved,
            until,
            |key, seq, p| {
                handle
                    .send_span(proof, key, seq, &p.segment, &p.wet, start, end)
                    .map_err(reason)
            },
        );
        match step {
            Err(error)
                if error == "joint cut became late before mutation"
                    && native.timing_key() == previous =>
            {
                if self.sequence.is_none() {
                    self.dry = None;
                }
                return Ok(None);
            }
            result => {
                self.step = Some(result?);
                dry.accept(reserved)?;
                self.supply_step()?;
            }
        }
        Ok(None)
    }
}
