use super::*;
use glib::subclass::types::ObjectSubclassIsExt;
use gst::glib;
use std::sync::{Arc, Mutex};

mod imp {
    use super::{glib, gst};
    use gst::{prelude::*, subclass::prelude::*};

    #[derive(Default)]
    pub struct PublicVideoBin {
        pub(super) terminal: std::sync::OnceLock<glib::WeakRef<gst::Element>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PublicVideoBin {
        const NAME: &'static str = "TibroRetainedApplicationVideoBin";
        type Type = super::PublicVideoBin;
        type ParentType = gst::Bin;
    }
    impl ObjectImpl for PublicVideoBin {}
    impl GstObjectImpl for PublicVideoBin {}
    impl ElementImpl for PublicVideoBin {
        fn send_event(&self, event: gst::Event) -> bool {
            if event.type_() == gst::EventType::Seek {
                // The exact event belongs on the only original source connection.
                // GstBin's default also dispatches to the isolated replay sink.
                return self
                    .obj()
                    .static_pad("sink")
                    .is_some_and(|p| p.push_event(event));
            }
            self.parent_send_event(event)
        }
    }
    impl BinImpl for PublicVideoBin {}
}
glib::wrapper! {pub struct PublicVideoBin(ObjectSubclass<imp::PublicVideoBin>) @extends gst::Bin, gst::Element, gst::Object, @implements gst::ChildProxy;}

// The ordinary owner claims each public sink once. Resolve our private bin to
// that same permanent identity before opening, including after an earlier close.
// The bin's weak identity cannot extend either sink's lifetime.

pub(super) fn register_output(wrapper: &gst::Element, terminal: &gst::Element) -> Result<()> {
    if !terminal.has_as_ancestor(wrapper) {
        return Err("public output is not in this video graph".into());
    }
    wrapper
        .downcast_ref::<PublicVideoBin>()
        .ok_or("missing genuine public video bin")?
        .imp()
        .terminal
        .set(terminal.downgrade())
        .map_err(|_| "public output identity already set".into())
}

pub(super) fn claim_target(wrapper: &gst::Element) -> Result<Option<gst::Element>> {
    let Some(bin) = wrapper.downcast_ref::<PublicVideoBin>() else {
        return Ok(None);
    };
    let terminal = bin
        .imp()
        .terminal
        .get()
        .and_then(|sink| sink.upgrade())
        .filter(|sink| sink.has_as_ancestor(wrapper))
        .ok_or("wrapped output lost its public sink")?;
    Ok(Some(terminal))
}

#[derive(Default)]
struct Ingress {
    /// The picture now entering the inlet. `pull_preroll` could not serve for it: every
    /// `try_pull_sample` of the owner, even an empty one, throws the inlet's preroll away. When that
    /// came first, the callback waited for good, and no picture followed.
    arriving: Option<gst::Buffer>,
    preroll: Option<(gst::Buffer, gst::Seqnum)>,
    eos: Option<gst::Event>,
    /// The inlet took a picture since the last flush or new stream.
    pictured: bool,
}
/// Repeat the inlet's own start, format and segment on the output.
fn open_output(inlet: &gst::Pad, output: &gst::Pad) -> Option<gst::Seqnum> {
    let start = inlet.sticky_event::<gst::event::StreamStart>(0)?;
    let caps = inlet.sticky_event::<gst::event::Caps>(0)?;
    let segment = inlet.sticky_event::<gst::event::Segment>(0)?;
    let seq = segment.seqnum();
    (output.push_event(start) && output.push_event(caps) && output.push_event(segment)).then(|| {
        pass_tags(inlet, output);
        seq
    })
}
/// The film's tags say, among other things, how its pictures have to be turned.
pub(super) fn pass_tags(inlet: &gst::Pad, output: &gst::Pad) {
    for tags in (0..).map_while(|index| inlet.sticky_event::<gst::event::Tag>(index)) {
        output.push_event(tags);
    }
}
// The input and owner can both supply a pause preroll. Never wait for the
// other sender, and never hold a mutex across a native push. A successful
// owner submission covers the remainder of this pause, until Play, flush or a new stream.
#[derive(Default)]
struct PrerollGate(std::sync::atomic::AtomicU8);
const INPUT: u8 = 1;
const PAUSE: u8 = 2;
const STAGING: u8 = 3;
const RETIRED: u8 = 4;

pub(crate) struct PrerollPermit {
    gate: Arc<PrerollGate>,
    sender: u8,
    sent: bool,
}
impl PrerollGate {
    fn observe_boundary(&self, event: &gst::EventRef, ingress: &Mutex<Ingress>) {
        // A paused seek cycles through READY and waits for new preroll
        // before it sends the flushing seek. Do not reserve that new stream.
        if matches!(
            event.view(),
            gst::EventView::StreamStart(_)
                | gst::EventView::FlushStart(_)
                | gst::EventView::FlushStop(_)
        ) {
            // Invalidate the outstanding push without letting a second
            // sender fill its slot. The live permit releases the retired
            // state even if the native push fails during the flush.
            use std::sync::atomic::Ordering;
            let _ = self
                .0
                .try_update(Ordering::AcqRel, Ordering::Acquire, |s| match s {
                    STAGING => Some(RETIRED),
                    PAUSE => Some(0),
                    _ => None,
                });
            *ingress.lock().unwrap() = Ingress::default();
        }
    }
    fn claim(self: &Arc<Self>, sender: u8) -> Option<PrerollPermit> {
        use std::sync::atomic::Ordering;
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                match (s, sender) {
                    // The turn of an earlier pause lasts until the inlet plays again.
                    (0 | PAUSE, PAUSE) => Some(STAGING),
                    (0, _) => Some(sender),
                    _ => None,
                }
            })
            .ok()?;
        Some(PrerollPermit {
            gate: self.clone(),
            sender,
            sent: false,
        })
    }
    fn release(&self, sender: u8) {
        use std::sync::atomic::Ordering;
        let _ = self
            .0
            .compare_exchange(sender, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}
impl PrerollPermit {
    pub(super) fn active(&self) -> bool {
        self.gate.0.load(std::sync::atomic::Ordering::Acquire) == STAGING
    }
    pub(super) fn paused(mut self) {
        use std::sync::atomic::Ordering;
        self.sent = self
            .gate
            .0
            .compare_exchange(STAGING, PAUSE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
    }
}
impl Drop for PrerollPermit {
    fn drop(&mut self) {
        if !self.sent {
            if self.sender == PAUSE {
                // Only this permit owns STAGING or RETIRED until released.
                use std::sync::atomic::Ordering;
                let _ = self
                    .gate
                    .0
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                        matches!(s, STAGING | RETIRED).then_some(0)
                    });
            } else {
                self.gate.release(self.sender);
            }
        }
    }
}

pub(super) struct UserDisplay {
    gate: Arc<PrerollGate>,
    ingress: Arc<Mutex<Ingress>>,
    pad: gst::Pad,
    events: Option<gst::PadProbeId>,
}
impl Drop for UserDisplay {
    fn drop(&mut self) {
        if let Some(id) = self.events.take() {
            self.pad.remove_probe(id);
        }
    }
}
impl UserDisplay {
    pub(super) fn claim_pause(&self) -> Option<PrerollPermit> {
        self.gate.claim(PAUSE)
    }
    pub(super) fn forget_old_ingress(&self) {
        self.gate.release(PAUSE);
        *self.ingress.lock().unwrap() = Ingress::default();
    }
    pub(super) fn install(
        input: &AppSink,
        injection: &gst::Pad,
        wake: &NativeWake,
    ) -> Result<Self> {
        let shared = Arc::new(Mutex::new(Ingress::default()));
        let gate = Arc::new(PrerollGate::default());
        let flushing = gate.clone();
        let incoming = gate.clone();
        let pad = input
            .static_pad("sink")
            .ok_or("missing original picture inlet")?;
        let (route, received) = (injection.downgrade(), shared.clone());
        let ending = gate.clone();
        let events = pad
            .add_probe(
                gst::PadProbeType::BUFFER
                    | gst::PadProbeType::EVENT_DOWNSTREAM
                    | gst::PadProbeType::EVENT_FLUSH,
                move |inlet, info| {
                    if let Some(buffer) = info.buffer() {
                        received.lock().unwrap().arriving = Some(buffer.clone());
                    }
                    if let Some(event) = info.event() {
                        flushing.observe_boundary(event, &received);
                        match event.view() {
                            gst::EventView::FlushStart(_) | gst::EventView::FlushStop(_) => {
                                if let Some(route) = route.upgrade() {
                                    route.push_event(event.clone());
                                }
                            }
                            gst::EventView::Eos(_) | gst::EventView::Gap(_) => {
                                // A jump past the last picture brings only gaps or the end. The
                                // output waits for any of these, and the owner for the output.
                                let alone = !received.lock().unwrap().pictured;
                                let sent = alone
                                    && ending.claim(INPUT).is_some_and(|_permit| {
                                        route.upgrade().is_some_and(|output| {
                                            open_output(inlet, &output).is_some()
                                                && output.push_event(event.clone())
                                        })
                                    });
                                if !sent && event.type_() == gst::EventType::Eos {
                                    received.lock().unwrap().eos = Some(event.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or("cannot observe normal video flush and EOS")?;
        let (route, received) = (injection.downgrade(), shared.clone());
        input.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample({
                    let (wake, received) = (wake.clone(), shared.clone());
                    let playing = gate.clone();
                    move |_| {
                        // Only now has the inlet left the pause. Until then its next picture
                        // would still come as a preroll, out of turn.
                        playing.release(PAUSE);
                        let mut received = received.lock().unwrap();
                        received.pictured = true;
                        received.arriving = None;
                        drop(received);
                        wake.ready();
                        Ok(gst::FlowSuccess::Ok)
                    }
                })
                .eos({
                    let wake = wake.clone();
                    move |_| wake.ready()
                })
                .new_preroll(move |input| {
                    let mut arrived = received.lock().unwrap();
                    arrived.pictured = true;
                    let b = arrived.arriving.take().ok_or(gst::FlowError::Flushing)?;
                    drop(arrived);
                    let Some(_permit) = incoming.claim(INPUT) else {
                        // pull_sample returns this same input after Play. Do not
                        // issue the original segment over the paused successor.
                        return Ok(gst::FlowSuccess::Ok);
                    };
                    let inlet = input
                        .static_pad("sink")
                        .ok_or(gst::FlowError::NotNegotiated)?;
                    let output = route.upgrade().ok_or(gst::FlowError::Flushing)?;
                    let seq = open_output(&inlet, &output).ok_or(gst::FlowError::NotNegotiated)?;
                    output.push(b.clone())?;
                    received.lock().unwrap().preroll = Some((b, seq));
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Ok(Self {
            gate,
            ingress: shared,
            pad,
            events: Some(events),
        })
    }
    pub(super) fn take_replay(&self, buf: &gst::Buffer, seq: gst::Seqnum) -> bool {
        self.ingress
            .lock()
            .unwrap()
            .preroll
            .take()
            .is_some_and(|(previous, old)| {
                old == seq && std::ptr::eq(previous.as_ref(), buf.as_ref())
            })
    }
    pub(super) fn take_eos(&self) -> Option<gst::Event> {
        self.ingress.lock().unwrap().eos.take()
    }
}
