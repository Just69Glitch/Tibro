use super::*;
use gstreamer::{self as gst, glib::translate::IntoGlib, prelude::*};
use std::time::Instant;
mod resolver;

type Assignment = (u64, u64, u32, u64);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Request(SessionId, RequestId);
#[derive(Default, Debug)]
struct Interest {
    owner: Option<Request>,
    expected: Option<(DeliveryKey, Duration)>,
    assigned: Option<Assignment>,
}
#[derive(Default)]
struct Inner {
    interested: AtomicBool,
    closed: AtomicBool,
    interest: Mutex<Interest>,
    reader: Mutex<Option<resolver::Resolver>>,
}
/// Shared by one presenter's source sessions. The callback receives only what was
/// actually assigned to its image property. Older native generations cannot match.
#[derive(Clone, Default)]
pub struct EndpointPresentation(Arc<Inner>);
impl std::fmt::Debug for EndpointPresentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointPresentation")
            .field("pending", &self.pending())
            .finish()
    }
}
impl EndpointPresentation {
    /// Final presenter shutdown. Source replacement only invalidates that source's requests.
    pub fn close(&self) {
        let mut s = self.0.interest.lock().unwrap();
        self.0.closed.store(true, Ordering::Release);
        *s = Interest::default();
        self.0.interested.store(false, Ordering::Release);
        drop(s);
        if let Some(reader) = self.0.reader.lock().unwrap().as_ref() {
            reader.close()
        }
    }
    pub fn shutdown_finished(&self) -> bool {
        if !self.0.closed.load(Ordering::Acquire) {
            return false;
        }
        let mut slot = self.0.reader.lock().unwrap();
        if slot.as_mut().is_some_and(|w| !w.reap_if_finished()) {
            return false;
        }
        *slot = None;
        true
    }
    pub fn pending(&self) -> bool {
        self.0.interested.load(Ordering::Acquire)
    }
    pub fn assigned(&self, frame: Option<Assignment>) {
        if !self.pending() {
            return;
        }
        let mut s = self.0.interest.lock().unwrap();
        s.assigned = frame.filter(|&(session, generation, seq, time)| {
            seq != 0
                && s.expected.is_some_and(|(key, pts)| {
                    key.session.0 == session
                        && key.transition.0 == generation
                        && pts.as_nanos() == u128::from(time)
                })
        });
    }
    fn begin(&self, req: Request) -> bool {
        let mut s = self.0.interest.lock().unwrap();
        if self.0.closed.load(Ordering::Acquire) {
            return false;
        }
        *s = Interest {
            owner: Some(req),
            ..Default::default()
        };
        self.0.interested.store(false, Ordering::Release);
        true
    }
    fn current(&self, req: Request) -> bool {
        self.0.interest.lock().unwrap().owner == Some(req)
    }
    pub(super) fn invalidate(&self, session: SessionId, request: Option<RequestId>) {
        let mut s = self.0.interest.lock().unwrap();
        if s.owner
            .is_some_and(|r| r.0 == session && request.is_none_or(|id| id == r.1))
        {
            *s = Interest::default();
            self.0.interested.store(false, Ordering::Release);
        }
    }
    fn arm(&self, req: Request, key: DeliveryKey, time: Duration) -> bool {
        let mut s = self.0.interest.lock().unwrap();
        if s.owner != Some(req) {
            return false;
        }
        s.expected = Some((key, time));
        s.assigned = None;
        self.0.interested.store(true, Ordering::Release);
        true
    }
    fn claim(&self, req: Request, seq: Option<u32>, force: bool) -> bool {
        let mut s = self.0.interest.lock().unwrap();
        if s.owner != Some(req) || !force && !s.assigned.is_some_and(|a| Some(a.2) == seq) {
            return false;
        }
        s.expected = None;
        s.assigned = None;
        self.0.interested.store(false, Ordering::Release);
        true
    }
    fn lookup(&self, src: CaptionSource, video: TrackId) -> Option<resolver::Ticket> {
        let mut reader = self.0.reader.lock().unwrap();
        if self.0.closed.load(Ordering::Acquire) {
            return None;
        }
        if reader.is_none() {
            *reader = Some(resolver::Resolver::new().ok()?)
        }
        reader.as_ref()?.request(src, video).ok()
    }
}
enum Stage {
    Resolve(resolver::Ticket),
    Prime(Duration),
    Assigned { seq: u32, deadline: Instant },
    Fallback,
}
struct Pending {
    req: Request,
    target: Duration,
    origin: DeliveryKey,
    video: TrackId,
    front: EndpointPresentation,
    stage: Stage,
}
#[derive(Default)]
pub(super) struct Work {
    pending: Option<Pending>,
    cache: Option<(TrackId, Duration)>,
    coherent_position: Option<Duration>,
}
impl Work {
    pub(super) fn position(&self, mut timeline: TimelineSnapshot) -> TimelineSnapshot {
        if let Some(position) = self.coherent_position {
            timeline.position = position
        }
        timeline
    }
    pub(super) fn masked(&self) -> bool {
        self.coherent_position.is_some()
    }
    pub(super) fn awaiting_private_picture(&self) -> bool {
        self.masked() && self.pending.is_some()
    }
    pub(super) fn public_seek_applied(&mut self) {
        self.coherent_position = None
    }
}
pub(super) fn restore_position(owner: &mut Owner) -> Result<(), String> {
    if let Some(position) = owner.end_picture.coherent_position {
        owner.av.seek(position).map_err(|e| e.to_string())?;
        owner.end_picture.public_seek_applied();
    }
    Ok(())
}

fn frontend(shared: &Shared) -> Option<EndpointPresentation> {
    shared.snapshot.lock().unwrap().endpoint.clone()
}
pub(super) fn duplicate(shared: &Shared, session: SessionId, id: RequestId) -> bool {
    frontend(shared).is_some_and(|p| p.current(Request(session, id)))
}
pub(super) fn invalidate(shared: &Shared, session: SessionId) {
    if let Some(p) = frontend(shared) {
        p.invalidate(session, None)
    }
}
pub(super) fn begin(
    owner: &mut Owner,
    open: &LiveOpen,
    shared: &Shared,
    request: RequestId,
    target: Duration,
) -> Option<ApplyDisposition> {
    let sink = open.outputs.video.as_ref()?;
    // An ordinary position never reads the file, starts the resolver, or issues a native query here.
    let (front, public) = {
        let published = shared.snapshot.lock().unwrap();
        (published.endpoint.clone()?, published.timeline.clone()?)
    };
    if public.state != PlaybackState::Paused || public.duration != Some(target) || target.is_zero()
    {
        return None;
    }
    let t = owner.av.snapshot().ok()?;
    if t.state != PlaybackState::Paused || target == Duration::ZERO || t.duration != Some(target) {
        return None;
    }
    if front.0.closed.load(Ordering::Acquire) {
        return None;
    }
    sink.static_pad("sink")?;
    let mut vids = owner
        .source
        .media_info()
        .tracks
        .iter()
        .filter(|v| v.kind == TrackKind::Video);
    let video = vids.next()?.id.clone();
    if vids.next().is_some() {
        return None;
    }
    let req = Request(open.session, request);
    // Admission and the worker's initial claim are serialized by the same inbox.
    {
        let inbox = shared.inbox.lock().unwrap();
        if shared.cancelled.load(Ordering::Acquire) {
            return Some(ApplyDisposition::Cancelled);
        }
        if inbox
            .commands
            .iter()
            .any(|c| matches!(c.action, LiveAction::Seek(_)))
        {
            complete(shared, request, CompletionResult::Superseded);
            return Some(ApplyDisposition::Published);
        }
        if !front.begin(req) {
            return None;
        }
    }
    let stage = if let Some((_, time)) = owner
        .end_picture
        .cache
        .as_ref()
        .filter(|(v, _)| v == &video)
    {
        Stage::Prime(*time)
    } else {
        match front.lookup(owner.source.clone(), video.clone()) {
            Some(t) => Stage::Resolve(t),
            None => Stage::Fallback,
        }
    };
    owner.end_picture.pending = Some(Pending {
        req,
        target,
        origin: t.key,
        video,
        front,
        stage,
    });
    Some(ApplyDisposition::Published)
}
fn done(shared: &Shared, p: &Pending, result: CompletionResult) {
    let result = if result == CompletionResult::Superseded {
        // Seek and Close both disarm the presenter. Read the admission decision
        // under its own lock, after it has finished publishing cancellation.
        let inbox = shared.inbox.lock().unwrap();
        if inbox.close.is_some()
            || inbox.closed
            || shared.cancelled.load(Ordering::Acquire)
            || p.front.0.closed.load(Ordering::Acquire)
        {
            CompletionResult::Cancelled
        } else {
            result
        }
    } else {
        result
    };
    complete(shared, p.req.1, result);
    p.front.invalidate(p.req.0, Some(p.req.1));
}
pub(super) fn cancel(owner: &mut Owner, shared: &Shared, result: CompletionResult) {
    if let Some(p) = owner.end_picture.pending.take() {
        done(shared, &p, result)
    }
}
fn current_segment(open: &LiveOpen) -> Option<(u32, Duration)> {
    let pad = open.outputs.video.as_ref()?.static_pad("sink")?;
    let event = pad.sticky_event::<gst::event::Segment>(0)?;
    let s = event.segment().downcast_ref::<gst::ClockTime>()?;
    let start = s.start()?;
    let time = s.to_stream_time(start)?;
    Some((
        event.seqnum().into_glib(),
        Duration::from_nanos(time.nseconds()),
    ))
}
fn finish(owner: &mut Owner, shared: &Shared, p: &Pending) {
    let before = owner.av.timing_key();
    let result = owner.av.seek(p.target);
    let final_key = owner.av.timing_key();
    if final_key != before
        && let Some(timing) = shared.profiler.request_timing()
    {
        let captions = owner.layers.processing_enabled()
            && !shared.snapshot.lock().unwrap().enabled_subtitles.is_empty();
        timing.bind(
            Operation::seek(p.req.0, p.req.1),
            final_key,
            owner.av.timing_modalities(captions),
        );
    }
    if result.is_ok() {
        owner.end_picture.public_seek_applied()
    }
    let timeline = owner
        .av
        .snapshot()
        .ok()
        .map(|t| owner.end_picture.position(t));
    let native = owner.av.native_bus_snapshot().ok();
    let state = owner.av.native_playback_state();
    let status = match result {
        Ok(()) => CompletionResult::Applied,
        Err(SessionError::Obsolete) => CompletionResult::Cancelled,
        Err(e) => CompletionResult::Rejected(e.to_string()),
    };
    let outcome = match &status {
        CompletionResult::Applied => Outcome::Applied,
        CompletionResult::Cancelled => Outcome::Cancelled,
        _ => Outcome::Failed,
    };
    let mut snapshot = shared.snapshot.lock().unwrap();
    if timeline.is_some() || !owner.end_picture.masked() {
        snapshot.timeline = timeline;
    }
    snapshot.native = native;
    snapshot.native_playback_state = state;
    snapshot.ended = false;
    if let CompletionResult::Rejected(reason) = &status {
        snapshot.last_error = Some(reason.clone());
    }
    complete_published(&mut snapshot, p.req.1, status);
    snapshot.revision += 1;
    drop(snapshot);
    if let Some(timing) = shared.profiler.request_timing() {
        timing.finish(Operation::seek(p.req.0, p.req.1), outcome);
    }
    p.front.invalidate(p.req.0, Some(p.req.1));
}
pub(super) fn service(owner: &mut Owner, open: &LiveOpen, shared: &Shared, force: bool) {
    let Some(mut p) = owner.end_picture.pending.take() else {
        return;
    };
    if shared.cancelled.load(Ordering::Acquire)
        || p.front.0.closed.load(Ordering::Acquire)
        || owner.av.check_owner().is_err()
    {
        done(shared, &p, CompletionResult::Cancelled);
        return;
    }
    if !p.front.current(p.req) {
        done(shared, &p, CompletionResult::Superseded);
        return;
    }
    let key = owner.av.timing_key();
    let expected = match p.stage {
        Stage::Assigned { .. } => p.origin.transition.0.checked_add(1),
        _ => Some(p.origin.transition.0),
    };
    if key.session != p.origin.session || Some(key.transition.0) != expected {
        done(shared, &p, CompletionResult::Cancelled);
        return;
    }
    if force {
        p.stage = Stage::Fallback
    }
    if let Stage::Resolve(ref lookup) = p.stage {
        match lookup.try_take() {
            None => {
                owner.end_picture.pending = Some(p);
                return;
            }
            Some(Ok(time)) if time < p.target => {
                owner.end_picture.cache = Some((p.video.clone(), time));
                p.stage = Stage::Prime(time)
            }
            _ => p.stage = Stage::Fallback,
        }
    }
    if let Stage::Prime(time) = p.stage {
        let Some(n) = key.transition.0.checked_add(1) else {
            done(
                shared,
                &p,
                CompletionResult::Rejected("transition exhausted".into()),
            );
            return;
        };
        let next = DeliveryKey {
            transition: TransitionId(n),
            ..key
        };
        if !p.front.arm(p.req, next, time) {
            done(shared, &p, CompletionResult::Superseded);
            return;
        }
        let Some(visible) = shared
            .snapshot
            .lock()
            .unwrap()
            .timeline
            .as_ref()
            .map(|t| t.position)
        else {
            done(shared, &p, CompletionResult::Cancelled);
            return;
        };
        owner.end_picture.coherent_position.get_or_insert(visible);
        let prior_segment = current_segment(open);
        match owner.av.seek(time) {
            Err(SessionError::Obsolete) => {
                // Close or source replacement revoked the native seek while preroll was in flight.
                done(shared, &p, CompletionResult::Cancelled);
                return;
            }
            Err(e) => {
                let e = e.to_string();
                update(shared, |s| s.last_error = Some(e.clone()));
                done(shared, &p, CompletionResult::Rejected(e));
                return;
            }
            Ok(()) if owner.av.timing_key() == next => {
                p.stage = match current_segment(open) {
                    Some((seq, mapped))
                        if seq != 0
                            && Some(seq) != prior_segment.map(|s| s.0)
                            && mapped == time =>
                    {
                        Stage::Assigned {
                            seq,
                            deadline: Instant::now() + Duration::from_secs(2),
                        }
                    }
                    _ => Stage::Fallback,
                }
            }
            Ok(()) => {
                done(shared, &p, CompletionResult::Cancelled);
                return;
            }
        }
    }
    let (seq, force) = match p.stage {
        Stage::Assigned { seq, deadline } => (Some(seq), Instant::now() >= deadline),
        Stage::Fallback => (None, true),
        _ => unreachable!(),
    };
    // Once claimed, this native operation precedes a subsequently admitted Seek.
    // A newer request already accepted by send() has invalidated the claim.
    let claimed = p.front.claim(p.req, seq, force);
    if claimed {
        finish(owner, shared, &p)
    } else if p.front.current(p.req) {
        owner.end_picture.pending = Some(p)
    } else {
        done(shared, &p, CompletionResult::Superseded)
    }
}
