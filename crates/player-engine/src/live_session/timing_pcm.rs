use crate::{
    audio::CapturedAudio,
    contracts::DeliveryKey,
    request_timing::{OutputFact, OutputStage, RequestTiming},
};
pub(super) fn observe(timing: &RequestTiming, current: DeliveryKey, audio: &CapturedAudio) {
    if audio.key == current && !audio.samples.is_empty() {
        timing.observe_key(audio.key, OutputStage::PcmCaptured, || OutputFact {
            at_ns: timing.now(),
            pts_ns: audio.pts.as_nanos().try_into().ok(),
            stream_ns: audio.stream_time.as_nanos().try_into().ok(),
            sequence: Some(audio.segment_seqnum),
            count: u64::try_from(audio.samples.len() / 2).ok(),
            ..Default::default()
        });
    }
}
