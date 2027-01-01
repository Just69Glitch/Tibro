//! Native ingress stamps. Read the stamp from the exact Sample before delaying it.
use crate::{
    contracts::DeliveryKey,
    contracts::TransitionId,
    session::{SessionError, SessionId, native},
};
use gst::{glib::translate::IntoGlib, prelude::*};
use gstreamer as gst;
use std::sync::{Arc, Mutex};
const REFERENCE: &str = "timestamp/x-tibro-delivery";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeSampleStamp {
    pub key: DeliveryKey,
    pub segment_seqnum: u32,
}
/// No mutable session state is consulted: an old Sample retains its original stamp.
pub fn sample_stamp(sample: &gst::Sample) -> Option<NativeSampleStamp> {
    let buffer = sample.buffer()?;
    for meta in buffer.iter_meta::<gst::ReferenceTimestampMeta>() {
        let s = meta.reference().structure(0)?;
        if s.name() == REFERENCE {
            return Some(NativeSampleStamp {
                key: DeliveryKey {
                    session: SessionId(s.get("session").ok()?),
                    transition: TransitionId(s.get("transition").ok()?),
                },
                segment_seqnum: s.get("seqnum").ok()?,
            });
        }
    }
    None
}
pub(crate) struct Epoch {
    desired: Arc<Mutex<(DeliveryKey, Option<gst::Seqnum>)>>,
    probes: Mutex<Vec<(gst::Pad, gst::PadProbeId)>>,
}
impl Epoch {
    pub fn new(key: DeliveryKey) -> Self {
        Self {
            desired: Arc::new(Mutex::new((
                key,
                if key.transition.0 == 0 {
                    None
                } else {
                    Some(gst::Seqnum::next())
                },
            ))),
            probes: Mutex::new(Vec::new()),
        }
    }
    pub fn begin(&self, key: DeliveryKey, seqnum: gst::Seqnum) -> Result<(), SessionError> {
        *self.desired.lock().map_err(native)? = (key, Some(seqnum));
        Ok(())
    }
    /// Read-only resolution of an actual native SEGMENT against source authority.
    pub(crate) fn segment_authority(
        &self,
    ) -> Arc<dyn Fn(gstreamer::Seqnum) -> Option<DeliveryKey> + Send + Sync> {
        let desired = self.desired.clone();
        Arc::new(move |seq| {
            let (key, expected) = *desired.lock().ok()?;
            expected.is_none_or(|wanted| wanted == seq).then_some(key)
        })
    }
    pub fn attach(&self, sink: &gst::Element) -> Result<(), SessionError> {
        self.attach_inner(sink, false)
    }
    pub(crate) fn attach_retained(&self, sink: &gst::Element) -> Result<(), SessionError> {
        self.attach_inner(sink, true)
    }
    fn attach_inner(&self, sink: &gst::Element, preserve_source: bool) -> Result<(), SessionError> {
        let desired = self.desired.clone();
        // A branch's active caps change only in native event order. Initial READY
        // preroll is deliberately unstamped while a target seek segment is pending.
        let reference = Mutex::new(None::<gst::Caps>);
        let pad = sink
            .static_pad("sink")
            .ok_or_else(|| native("Output has no sink pad"))?;
        let id = pad
            .add_probe(
                gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER,
                move |_, info| {
                    let mut reference = reference.lock().expect("segment reference");
                    if let Some(gst::PadProbeData::Event(event)) = &info.data
                        && let gst::EventView::Segment(_) = event.view()
                    {
                        let (key, expected) = *desired.lock().expect("epoch lock");
                        *reference = if expected.is_none_or(|seq| seq == event.seqnum()) {
                            let builder = gst::Caps::builder(REFERENCE)
                                .field("session", key.session.0)
                                .field("transition", key.transition.0)
                                .field("seqnum", event.seqnum().into_glib());
                            Some(builder.build())
                        } else {
                            None
                        };
                    }
                    if let Some(buffer) = info.buffer_mut()
                        && let Some(reference) = &*reference
                    {
                        if preserve_source {
                            let mut stamps = buffer
                                .iter_meta::<gst::ReferenceTimestampMeta>()
                                .filter(|m| {
                                    m.reference()
                                        .structure(0)
                                        .is_some_and(|s| s.name() == REFERENCE)
                                });
                            if let Some(existing) = stamps.next() {
                                return if existing.reference() == reference.as_ref()
                                    && stamps.next().is_none()
                                {
                                    gst::PadProbeReturn::Ok
                                } else {
                                    gst::PadProbeReturn::Drop
                                };
                            }
                        }
                        let pts = buffer.pts().unwrap_or(gst::ClockTime::ZERO);
                        gst::ReferenceTimestampMeta::add(buffer.make_mut(), reference, pts, None);
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| native("Cannot install output epoch guard"))?;
        self.probes.lock().map_err(native)?.push((pad, id));
        Ok(())
    }
    pub fn detach(&self) {
        for (pad, id) in self.probes.lock().expect("epoch probes").drain(..) {
            pad.remove_probe(id);
        }
    }
}

// A native sink may be rebuilt by its original owner, but cannot be claimed by
// another session. Weak entries do not extend native lifetimes and are pruned.
static CLAIMED_OUTPUTS: Mutex<Vec<gst::glib::WeakRef<gst::Element>>> = Mutex::new(Vec::new());
pub(crate) fn claim_output(sink: &gst::Element) -> Result<(), SessionError> {
    let mut claimed = CLAIMED_OUTPUTS.lock().map_err(native)?;
    claimed.retain(|entry| entry.upgrade().is_some());
    if claimed
        .iter()
        .any(|entry| entry.upgrade().as_ref() == Some(sink))
    {
        return Err(SessionError::InvalidControl(
            "native output was already owned by a session".into(),
        ));
    }
    if claimed.len() >= 128 {
        return Err(SessionError::InvalidControl(
            "128 live claimed native outputs limit exceeded".into(),
        ));
    }
    claimed.push(sink.downgrade());
    Ok(())
}
