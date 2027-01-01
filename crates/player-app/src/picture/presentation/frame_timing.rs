use super::{OwnedVideoFrame, PresentationKey};
use player_engine::{
    contracts::{DeliveryKey, TransitionId},
    request_timing::{KeyWindow, OutputFact, OutputStage, RequestTiming},
    session::SessionId,
};
use std::time::Instant;
pub(super) fn key(k: PresentationKey) -> DeliveryKey {
    DeliveryKey {
        session: SessionId(k.session),
        transition: TransitionId(k.transition),
    }
}
#[derive(Clone, Copy, Default)]
pub(super) struct Taken {
    pub(super) origin: Option<super::AssignedVideo>,
    pub(super) video: Option<OutputFact>,
    pub(super) caption: Option<OutputFact>,
}
pub(super) struct FrameTiming {
    pub(super) window: KeyWindow,
    origin: Instant,
    next: u64,
    pending: Taken,
}
impl FrameTiming {
    pub(super) fn new(k: PresentationKey, t: &RequestTiming) -> Self {
        let mut window = KeyWindow::default();
        window.advance(key(k));
        Self {
            window,
            origin: t.clock_origin(),
            next: 0,
            pending: Taken::default(),
        }
    }
    fn now(origin: Instant) -> u64 {
        origin.elapsed().as_nanos().try_into().unwrap_or(u64::MAX)
    }
    pub(super) fn advance(&mut self, k: PresentationKey) {
        self.window.advance(key(k));
        self.pending = Taken::default();
    }
    fn serial(&mut self) -> Option<u64> {
        let n = self.next.checked_add(1)?;
        self.next = n;
        Some(n)
    }
    pub(super) fn sample(&mut self, k: PresentationKey, sample: &gstreamer::Sample, preroll: bool) {
        let k = key(k);
        let origin = self.origin;
        self.window.first(k, OutputStage::NativeVideo, || {
            let pts = sample.buffer().and_then(|b| b.pts());
            let stream = pts.and_then(|p| {
                sample
                    .segment()?
                    .downcast_ref::<gstreamer::ClockTime>()?
                    .to_stream_time(p)
            });
            OutputFact {
                at_ns: Self::now(origin),
                pts_ns: pts.map(|v| v.nseconds()),
                stream_ns: stream.map(|v| v.nseconds()),
                sequence: player_engine::native_epoch::sample_stamp(sample)
                    .filter(|s| s.key == k)
                    .map(|s| s.segment_seqnum),
                preroll: Some(preroll),
                ..Default::default()
            }
        });
    }
    pub(super) fn video(
        &mut self,
        k: PresentationKey,
        frame: &OwnedVideoFrame,
        origin: Option<super::AssignedVideo>,
    ) {
        // A newer submission can replace the native first sample before the
        // UI takes it. Keep only facts from this exact keyed CPU frame.
        let origin = origin.filter(|v| v.key == k && Some(v.pts_ns) == frame.pts_ns);
        let fact = OutputFact {
            submission: self.serial(),
            pts_ns: frame.pts_ns,
            stream_ns: origin.map(|v| v.stream_ns),
            sequence: origin.map(|v| v.sequence),
            preroll: origin.map(|v| v.preroll),
            ..Default::default()
        };
        self.pending.video = Some(fact);
        let origin = self.origin;
        self.window
            .first(key(k), OutputStage::VideoSubmitted, || OutputFact {
                at_ns: Self::now(origin),
                ..fact
            });
    }
    pub(super) fn caption(
        &mut self,
        k: PresentationKey,
        viewport: u64,
        revision: u64,
        images: usize,
    ) {
        if player_engine::live_session::timing_caption::is_generated(key(k)) {
            self.pending.caption = None;
            return;
        }
        let fact = OutputFact {
            submission: self.serial(),
            viewport_revision: Some(viewport),
            revision: Some(revision),
            count: u64::try_from(images).ok(),
            ..Default::default()
        };
        self.pending.caption = Some(fact);
        let origin = self.origin;
        self.window
            .first(key(k), OutputStage::CaptionsSubmitted, || OutputFact {
                at_ns: Self::now(origin),
                ..fact
            });
    }
    pub(super) fn take(&mut self, allow_video: bool, real_caption: bool) -> Taken {
        let video = if allow_video {
            self.pending.video.take()
        } else {
            None
        };
        let caption = self.pending.caption.take().filter(|_| real_caption);
        Taken {
            video,
            caption,
            origin: None,
        }
    }
    pub(super) fn assigned(&mut self, k: PresentationKey, stage: OutputStage, fact: OutputFact) {
        let origin = self.origin;
        self.window.first(key(k), stage, || OutputFact {
            at_ns: Self::now(origin),
            ..fact
        });
    }
}
