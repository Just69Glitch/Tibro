use super::dry::{DryAudio, Reservation, WetPacket};
use crate::{
    contracts::DeliveryKey,
    native_epoch::sample_stamp,
    session::{
        FeasibilitySession,
        retained_rate_carry::{CapturedAnchor, JointId, JointOutcome, ReservedPcm, RetainedOutput},
    },
};
use gstreamer as gst;

type Result<T> = std::result::Result<T, String>;

/// One in-flight transaction for the playback owner. It holds owned native
/// identities between ticks and never keeps a borrow of the session or sink.
pub struct Step {
    id: JointId,
    pub began: std::time::Instant,
    ratio: f64,
    first: Option<gst::ClockTime>,
    /// How far the sound has to reach to last until the step is confirmed.
    pub until: u64,
    rendered: Option<gst::Sample>,
}

pub struct Applied {
    pub ratio: f64,
    _audio: gst::Sample,
    pub video: JointOutcome,
}

/// Prefer a real new picture when it can still supply the first intermediate
/// rate. A long-held picture may instead use a real PCM instant before the
/// original ramp ends. The native receipt still validates that instant.
pub fn choose_cut_before(
    output: &RetainedOutput,
    native: &FeasibilitySession,
    anchor: &CapturedAnchor,
    dry: &DryAudio,
    now: u64,
    first_deadline_and_picture: Option<(u64, u64)>,
) -> Result<(crate::session::retained_rate_carry::ProposedCut, u64)> {
    let picture = output.front()?;
    let committed = dry.scheduled_source().ok_or("no mixed source anchor")?;
    let horizon = |lead| {
        now.checked_add(lead)
            .and_then(|t| dry.source_at_running(t))
            .ok_or_else(|| "source clock cannot represent the presentation interval".to_string())
    };
    if picture.source < committed.saturating_sub(20_834) {
        return Err("a scheduled audio interval still needs its original picture".into());
    }
    let picture_in_time =
        first_deadline_and_picture.is_none_or(|(deadline, picture)| picture < deadline);
    if (picture_in_time && picture.source <= horizon(68_000_000)?) || picture.source <= committed {
        return Ok((output.prepare(native, anchor)?, output.front_rate_span()?));
    }
    // Select only a point ahead of the terminal and inside the actual held
    // picture. prepare_held_at independently checks both ends at the sink.
    let lead = first_deadline_and_picture.map_or(35_000_000, |(deadline, _)| {
        35_000_000.min(deadline.saturating_sub(now) / 2)
    });
    let at = dry.held_cut_source(horizon(lead)?.max(committed))?;
    let interval = picture
        .source
        .checked_sub(at)
        .ok_or("past next original picture")?;
    if interval == 0 {
        return Ok((output.prepare(native, anchor)?, output.front_rate_span()?));
    }
    Ok((output.prepare_held_at(native, anchor, at)?, interval))
}

fn owned(packet: &WetPacket) -> ReservedPcm {
    ReservedPcm {
        dry: packet.dry.clone(),
        wet: packet.wet.clone(),
        segment: packet.segment.clone(),
        source_key: packet.source_key,
        source_sequence: packet.source_sequence,
        source_ns: packet.source_ns,
        running_ns: packet.running_ns,
        clock: packet.clock.clone(),
        base: packet.base,
    }
}

impl Step {
    pub fn begin(
        output: &mut RetainedOutput,
        native: &mut FeasibilitySession,
        offer: crate::session::retained_rate_carry::ProposedCut,
        reservation: &Reservation,
        until: u64,
        send: impl FnOnce(DeliveryKey, gst::Seqnum, &ReservedPcm) -> Result<()>,
    ) -> Result<Self> {
        let id = output.begin_joint(native, offer, owned(&reservation.packet), send)?;
        Ok(Self {
            id,
            began: std::time::Instant::now(),
            ratio: reservation.packet.segment.applied_rate(),
            first: reservation.packet.wet.pts(),
            until,
            rendered: None,
        })
    }
    pub fn id(&self) -> JointId {
        self.id
    }
    pub fn cancel(self, output: &mut RetainedOutput, native: &mut FeasibilitySession) -> bool {
        output.retire_joint(native, self.id)
    }
    pub fn poll(
        &mut self,
        output: &mut RetainedOutput,
        native: &mut FeasibilitySession,
        actual: Option<&gst::Sample>,
    ) -> Result<Option<Applied>> {
        // Last-sample is non-destructive and may still contain the previous
        // output. A stale or unchanged sink cannot complete this transaction.
        let actual = actual.filter(|s| {
            self.rendered.is_none()
                && s.buffer().and_then(|b| b.pts()) == self.first
                && sample_stamp(s).is_some_and(|stamp| {
                    use gst::glib::translate::IntoGlib;
                    stamp.key == self.id.key && stamp.segment_seqnum == self.id.sequence.into_glib()
                })
        });
        if let Some(sample) = actual {
            self.rendered = Some(sample.clone());
        }
        let Some(video) = output.poll_joint(native, self.id, actual)? else {
            return Ok(None);
        };
        let audio = self
            .rendered
            .take()
            .ok_or("missing actual synchronized mixed audio")?;
        Ok(Some(Applied {
            ratio: self.ratio,
            _audio: audio,
            video,
        }))
    }
}
