// One short-lived journal on the existing clipped, stamped pad.
// Transfer only a complete bracketed run of originals, never synthesize it.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct Pending {
    observed_previous: bool,
    transferring: bool,
    // Reserve a single contiguous successor against the pre-transfer charge.
    // Never refill rows while an old owner can still consume them.
    flight: Option<(u64, u64, usize, usize)>,
    successor: Option<gst::Buffer>,
    staged: usize,
    deferred_ticket: Option<u64>,
    dsp_refs: usize,
    deferred: Option<gst::Sample>,
    owner: (Option<u64>, usize, usize),
    rows: VecDeque<gst::Buffer>,
    bytes: usize,
    stopped: bool,
    peak: [usize; 3],
    repairs: usize,
    full: usize,
    unmatched: usize,
}
fn bounds(b: &gst::BufferRef) -> Option<(u64, u64)> {
    let start = b.pts()?.nseconds();
    let duration = b.duration()?.nseconds();
    if b.size() == 0
        || b.size() > 38400
        || b.n_memory() != 1
        || !b.size().is_multiple_of(8)
        || duration == 0
        || duration > 100_000_000
        || duration.abs_diff(b.size() as u64 * 1_000_000_000 / 384000) > 1
        || b.flags().intersects(
            gst::BufferFlags::GAP | gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY,
        )
    {
        return None;
    }
    Some((start, start.checked_add(duration)?))
}
impl Pending {
    fn flush(&mut self) {
        self.flight = None;
        self.successor = None;
        self.deferred = None;
        self.deferred_ticket = None;
        self.rows.clear();
        self.bytes = 0;
        self.observed_previous = false;
    }
    fn start_transfer(&mut self, next: &gst::BufferRef) {
        let Some((start, end)) = bounds(next) else {
            self.flush();
            self.transferring = true;
            return;
        };
        if !self.rows.iter().any(|b| matches_buf(b, next)) {
            // With an unobserved successor there is no authenticated left
            // bracket. Remove stale earlier rows before taking new ownership.
            if self
                .rows
                .front()
                .is_some_and(|b| bounds(b).is_none_or(|(at, _)| at < end))
            {
                self.flush();
            }
            let first = self.owner.0.unwrap_or(start);
            while self.rows.back().is_some_and(|b| {
                self.owner.1 + next.size() + self.bytes > 192_000
                    || bounds(b).is_none_or(|(_, at)| at.saturating_sub(first) > 500_000_000)
            }) {
                self.bytes -= self.rows.pop_back().unwrap().size();
            }
            self.peak[0] = self.peak[0].max(self.owner.1 + self.bytes + next.size());
        }
        self.flight = None;
        self.successor = None;
        if !self.stopped
            && self.deferred.is_none()
            && self.dsp_refs == 0
            && self.rows.iter().any(|b| matches_buf(b, next))
            && let Some((_, through)) = self.rows.back().and_then(|b| bounds(b))
        {
            let first = self
                .owner
                .0
                .or_else(|| self.rows.front().and_then(|v| bounds(v)).map(|(a, _)| a))
                .unwrap_or(start);
            // Overcharge every queued buffer as a possible future protected
            // block. Leave room for the incoming sample and temporary wrapper.
            self.flight = Some((
                first,
                through,
                self.owner.1 + self.bytes,
                2 * (self.owner.2 + self.rows.len()) + 2,
            ));
        }
        // Keep accounting live until the recovered rows are transferred into
        // the window. The producer is nonblocking and declines new reservations.
        self.transferring = true;
        // Incoming monitor reference and at most one gst::Sample under construction.
        self.peak[1] = self.peak[1].max(self.owner.2 * 2 + self.rows.len() + self.dsp_refs + 2);
    }
    fn observe(&mut self, b: &gst::Buffer) {
        if !self.transferring {
            return self.admit(b);
        }
        if self.stopped || b.flags().contains(gst::BufferFlags::DISCONT) {
            self.flush();
            return;
        }
        let Some((head, tail, bytes, pins)) = self.flight.take() else {
            return;
        };
        let Some((start, end)) = bounds(b) else {
            self.flush();
            return;
        };
        let Some(span) = end.checked_sub(head) else {
            return;
        };
        if self.successor.is_some()
            || start != tail
            || bytes + b.size() > 192000
            || pins + 1 > 128
            || span > 500000000
        {
            return;
        }
        self.successor = Some(b.clone());
        self.staged += 1;
        for (peak, n) in self
            .peak
            .iter_mut()
            .zip([bytes + b.size(), pins + 1, span as usize])
        {
            *peak = (*peak).max(n);
        }
    }
    fn reconcile(&mut self, owner: (Option<u64>, usize, usize), dsp: bool) {
        self.owner = owner;
        self.dsp_refs = if dsp { owner.2 + 2 } else { 0 };
        // Monitored window, protected mix, DSP copies, packet and receipt.
        let pins = owner.2 * 2 + self.dsp_refs + usize::from(self.deferred.is_some());
        while !self.rows.is_empty()
            && (owner.1 + self.bytes > 192000
                || pins + self.rows.len() > 126
                || owner
                    .0
                    .zip(self.rows.back().and_then(|b| bounds(b)))
                    .is_some_and(|(a, (_, b))| {
                        b.checked_sub(a).is_none_or(|span| span > 500000000)
                    }))
        {
            let newest = self.rows.pop_back().unwrap();
            self.bytes -= newest.size();
        }
        self.peak[0] = self.peak[0].max(owner.1 + self.bytes);
        self.peak[1] = self.peak[1].max(pins + self.rows.len());
        if let Some((a, (_, b))) = owner.0.zip(self.rows.back().and_then(|b| bounds(b))) {
            self.peak[2] = self.peak[2].max(b.saturating_sub(a) as usize);
        }
        self.transferring = false;
        self.flight = None;
        if let Some(b) = self.successor.take() {
            self.admit(&b)
        }
    }
    fn handoff_pins(&mut self) -> Result<(), SessionError> {
        if self.transferring
            || self.stopped
            || self.deferred.is_some()
            || self.owner.2 > 49
            || self.owner.1 > 188160
        {
            return Err(native("invalid source ownership at DSP handoff"));
        }
        // No recovery is needed during DSP setup. The old reservation
        // (2x owner) now covers window and processor, plus packet and receipt.
        self.flush();
        self.dsp_refs = 2;
        let refs = self.owner.2 * 2 + self.dsp_refs;
        self.peak[1] = self.peak[1].max(refs);
        Ok(())
    }
    fn take_current(&mut self, ticket: Option<u64>) -> Option<gst::Sample> {
        if self.deferred.is_some() && (ticket.is_none() || self.deferred_ticket != ticket) {
            self.flush();
            return None;
        }
        self.deferred_ticket = None;
        self.deferred.take()
    }
    fn admit(&mut self, b: &gst::Buffer) {
        if self.stopped || self.transferring {
            return;
        }
        let Some((start, end)) = bounds(b) else {
            self.flush();
            return;
        };
        if b.flags().contains(gst::BufferFlags::DISCONT) {
            self.flush();
        }
        // Ahead of the owner, only the earliest continuous prefix is useful.
        // Later backlog or a skipped callback must never erase it.
        if self
            .rows
            .back()
            .is_some_and(|v| bounds(v).is_none_or(|(_, e)| e != start))
        {
            return;
        }
        let (first, bytes, refs) = self.owner;
        let head = first
            .or_else(|| self.rows.front()?.pts().map(|pts| pts.nseconds()))
            .unwrap_or(start);
        let Some(span) = end.checked_sub(head) else {
            self.flush();
            return;
        };
        // Count both window and protected references, but their payload only once.
        let charged = [
            self.bytes + bytes + b.size(),
            self.rows.len() + refs * 2 + 1 + usize::from(self.deferred.is_some()) + self.dsp_refs,
            span as usize,
        ];
        if charged[0] > 192000 || charged[1] > 126 || charged[2] > 500000000 {
            self.full += 1;
            return;
        }
        for (p, c) in self.peak.iter_mut().zip(charged) {
            *p = (*p).max(c);
        }
        self.bytes += b.size();
        self.rows.push_back(b.clone());
    }
    // A later monitor sample is only lookahead. Do not remove a complete,
    // earlier interval solely because this poll has already processed other work.
    fn defer_whole(&mut self, next: &gst::Sample, remaining: usize) -> bool {
        if self.stopped
            || remaining >= 15
            || !self.observed_previous
            || self.deferred.is_some()
            || self.owner.2 * 2 + self.rows.len() + self.dsp_refs >= 126
        {
            return false;
        }
        let Some(b) = next.buffer() else { return false };
        let Some(i) = self.rows.iter().position(|other| matches_buf(other, b)) else {
            return false;
        };
        if i <= remaining || i > 15 {
            return false;
        }
        self.deferred = Some(next.clone());
        self.peak[1] = self.peak[1].max(self.owner.2 * 2 + self.rows.len() + self.dsp_refs + 2);
        true
    }
    fn bracket(
        &mut self,
        previous: Option<&gst::Sample>,
        next: &gst::Sample,
        remaining: usize,
    ) -> Option<Vec<gst::Buffer>> {
        let current = next.buffer()?;
        let Some(i) = self.rows.iter().position(|b| matches_buf(b, current)) else {
            self.unmatched += 1;
            if self
                .rows
                .back()
                .and_then(|b| bounds(b))
                .zip(bounds(current))
                .is_some_and(|((_, a), (b, _))| a <= b)
            {
                self.flush();
            }
            self.observed_previous = false;
            return None;
        };
        let was_known = self.observed_previous;
        self.observed_previous = true;
        let mut lost = Vec::new();
        for n in 0..=i {
            let item = self.rows.pop_front()?;
            self.bytes -= item.size();
            if n < i && was_known && i <= remaining {
                lost.push(item)
            }
        }
        if lost.is_empty() {
            return None;
        }
        let previous = previous?;
        let mut at = bounds(previous.buffer()?)?.1;
        for item in &lost {
            let (start, end) = bounds(item)?;
            if at != start || item.flags().contains(gst::BufferFlags::DISCONT) {
                return None;
            }
            at = end;
        }
        if at != bounds(current)?.0
            || current.flags().contains(gst::BufferFlags::DISCONT)
            || previous.segment() != next.segment()
            || previous.caps() != next.caps()
            || crate::native_epoch::sample_stamp(previous)
                != crate::native_epoch::sample_stamp(next)
        {
            return None;
        }
        Some(lost)
    }
}

pub(super) struct Tap {
    journal: Arc<Mutex<Pending>>,
    dirty: Arc<AtomicBool>,
    probe: Option<(gst::Pad, gst::PadProbeId)>,
}
impl Tap {
    pub(super) fn install(sink: &app::AppSink) -> Result<Option<Self>, SessionError> {
        let pad = sink
            .static_pad("sink")
            .ok_or_else(|| native("missing dry pad"))?;
        let journal = Arc::new(Mutex::new(Pending::default()));
        let dirty = Arc::new(AtomicBool::new(false));
        let skipped = dirty.clone();
        let producer = journal.clone();
        let id = pad
            .add_probe(
                gst::PadProbeType::BUFFER
                    | gst::PadProbeType::BUFFER_LIST
                    | gst::PadProbeType::EVENT_DOWNSTREAM
                    | gst::PadProbeType::EVENT_FLUSH,
                move |_, info| {
                    if let Ok(mut j) = producer.try_lock() {
                        if skipped.swap(false, Ordering::AcqRel) {
                            j.flush()
                        }
                        if let Some(b) = info.buffer() {
                            j.observe(b)
                        } else if info.buffer_list().is_some()
                            || info.event().is_some_and(|e| {
                                matches!(
                                    e.view(),
                                    gst::EventView::FlushStart(_)
                                        | gst::EventView::FlushStop(_)
                                        | gst::EventView::StreamStart(_)
                                        | gst::EventView::Segment(_)
                                        | gst::EventView::Caps(_)
                                        | gst::EventView::Gap(_)
                                )
                            })
                        {
                            j.flush()
                        }
                    } else if info
                        .buffer()
                        .is_none_or(|b| b.flags().contains(gst::BufferFlags::DISCONT))
                    {
                        skipped.store(true, Ordering::Release);
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .ok_or_else(|| native("could not observe stamped original samples"))?;
        Ok(Some(Self {
            journal,
            dirty,
            probe: Some((pad, id)),
        }))
    }
    pub(super) fn take_deferred(
        &self,
        ticket: Option<u64>,
    ) -> Result<Option<gst::Sample>, SessionError> {
        let mut j = self.journal.lock().map_err(native)?;
        if self.dirty.swap(false, Ordering::AcqRel) {
            j.flush();
        }
        Ok(j.take_current(ticket))
    }
    pub(super) fn cancel(&self) {
        if let Ok(mut j) = self.journal.lock() {
            j.flush();
            // Preserve the live owner's charge. Only a source reset retires it.
        }
    }
    pub(super) fn reset(&self, stop: bool) {
        if let Ok(mut j) = self.journal.lock() {
            j.flush();
            j.owner = (None, 0, 0);
            j.stopped = stop;
            j.dsp_refs = 0;
            j.transferring = false;
        }
    }
}
impl Drop for Tap {
    fn drop(&mut self) {
        if let Some((pad, id)) = self.probe.take() {
            pad.remove_probe(id)
        }
        if let Ok(mut j) = self.journal.lock() {



            j.flush();

        }
    }
}
impl PcmHandle {
    pub(crate) fn deferred_pending(&self) -> Result<bool, SessionError> {
        let p = self.port()?;
        let Some(t) = &p.journal else {
            return Ok(false);
        };
        let j = t.journal.lock().map_err(native)?;
        Ok(j.deferred.is_some())
    }
    pub(crate) fn may_defer(&self, block: &DryPcm, remaining: usize) -> Result<bool, SessionError> {
        let p = self.port()?;
        let Some(t) = &p.journal else {
            return Ok(false);
        };
        let state = p.state.lock().map_err(native)?;
        let Some(ticket) = state
            .request
            .as_ref()
            .filter(|r| {
                r.key == block.authority.source.key
                    && r.seq.into_glib() == block.authority.source.segment_seqnum
                    && matches!(r.fence, SourceFence::Monitored(_))
                    && Instant::now() < r.deadline
                    && !state.closed
                    && !state.wet
                    && Arc::ptr_eq(&state.generation, &block.authority.generation)
            })
            .map(|r| r.ticket)
        else {
            return Ok(false);
        };
        let mut j = t.journal.lock().map_err(native)?;
        if t.dirty.swap(false, Ordering::AcqRel) {
            j.flush();
        }
        let deferred = j.defer_whole(&block.sample, remaining);
        if deferred {
            j.deferred_ticket = Some(ticket);
        }

        Ok(deferred)
    }
    pub(crate) fn transfer(
        &self,
        key: DeliveryKey,
        deadline: Option<Instant>,
        next: &DryPcm,
    ) -> Result<WindowTransfer, SessionError> {
        let p = self.port()?;
        let mut s = p.state.lock().map_err(native)?;
        if s.closed || s.wet || !Arc::ptr_eq(&s.generation, &next.authority.generation) {
            return Err(native("retired mixed input transfer"));
        }
        let ticket = match s.request.as_mut() {
            None => None,
            Some(r) if Some(r.deadline) == deadline && r.key == key => {
                let Some(grant) = r.fence.monitored_mut() else {
                    return Err(native("unexpected ordinary fence during transfer"));
                };
                // No coverage claim while the window is mutable. A previously
                // held cut is rechecked under the same ticket on publication.
                drop(grant.take());
                Some(r.ticket)
            }
            _ => return Err(native("mixed input transfer ticket mismatch")),
        };
        let generation = s.generation.clone();
        drop(s);
        let tx = WindowTransfer {
            p,
            generation,
            ticket,
            finished: false,
        };
        if let Some(t) = &tx.p.journal {
            let mut j = t.journal.lock().map_err(native)?;
            if t.dirty.swap(false, Ordering::AcqRel) {
                j.flush();
            }
            let b = next
                .sample
                .buffer()
                .ok_or_else(|| native("missing original input"))?;
            if b.size().saturating_add(j.owner.1) > 192000 {
                return Err(native("incoming dry buffer exceeds transfer headroom"));
            }
            j.start_transfer(b);
        }
        Ok(tx)
    }
    pub(crate) fn claim_dsp(&self, cut: &Cut) -> Result<bool, SessionError> {
        let p = self.port()?;
        if let Some(t) = &p.journal {
            let mut s = p.state.lock().map_err(native)?;
            if s.closed || s.wet {
                return Ok(false);
            }
            let Some(r) = s.request.as_mut() else {
                return Ok(false);
            };
            if r.held.as_ref() != Some(cut)
                || Instant::now() >= r.deadline
                || !r.fence.covers(r.key, r.seq, cut.source)
            {
                return Ok(false);
            }
            let Some(grant) = r.fence.monitored_mut() else {
                return Ok(false);
            };
            let mut j = t.journal.lock().map_err(native)?;
            if t.dirty.swap(false, Ordering::AcqRel) {
                j.flush();
                return Ok(false);
            }
            // The owner still has the entire immutable window. Transfer the
            // duplicate pin allowance to DSP only once the exact held cut is
            // verified. A retry needs a newly published grant.
            drop(grant.take());
            j.handoff_pins()?;
        }
        Ok(true)
    }
    pub(crate) fn fill_missing(
        &self,
        previous: Option<&gst::Sample>,
        next: &DryPcm,
        passive: bool,
        remaining: usize,
    ) -> Result<Option<Vec<DryPcm>>, SessionError> {
        let p = self.port()?;
        let Some(t) = &p.journal else { return Ok(None) };
        let state = p.state.lock().map_err(native)?;
        let mut j = t.journal.lock().map_err(native)?;
        if t.dirty.swap(false, Ordering::AcqRel) {
            j.flush();
        }

        let Some(lost) = j.bracket(previous, &next.sample, remaining) else {
            return Ok(None);
        };
        if !passive
            || j.stopped
            || state.closed
            || state.wet
            || !Arc::ptr_eq(&state.generation, &next.authority.generation)
            || state.request.as_ref().is_none_or(|r| {
                r.key != next.authority.source.key
                    || r.seq.into_glib() != next.authority.source.segment_seqnum
                    || Instant::now() >= r.deadline
                    || !matches!(r.fence, SourceFence::Monitored(_))
            })
        {
            return Ok(None);
        }
        let Some((caps, segment)) = next.sample.caps().zip(next.sample.segment()) else {
            return Ok(None);
        };
        if !caps.is_fixed() || !caps.is_subset(super::caps().as_ref()) {
            return Ok(None);
        }
        let active = state.request.as_ref().unwrap();
        if (p.expected_key)(active.seq) != Some(active.key) {
            return Ok(None);
        }
        let mut originals = Vec::with_capacity(lost.len());
        let mut cursor = None;
        for b in lost {
            let original = gst::Sample::builder()
                .buffer(&b)
                .caps(&caps.to_owned())
                .segment(segment)
                .build();
            if crate::native_epoch::sample_stamp(&original) != Some(next.authority.source) {
                return Ok(None);
            }
            let recovered = p.validate_dry(&state, original)?;
            if cursor.is_some_and(|at| at != recovered.authority.start) {
                return Ok(None);
            }
            cursor = Some(recovered.authority.end);
            originals.push(recovered);
        }
        if cursor != Some(next.authority.start)
            || Instant::now() >= active.deadline
            || t.dirty.load(Ordering::Acquire)
            || (p.expected_key)(active.seq) != Some(active.key)
        {
            return Ok(None);
        }
        j.repairs += originals.len();
        drop(j);
        drop(state);

        Ok(Some(originals))
    }
}

pub(crate) struct WindowTransfer {
    p: Arc<RetainedPcmPort>,
    generation: Arc<()>,
    ticket: Option<u64>,
    finished: bool,
}
impl WindowTransfer {
    pub(crate) fn bounded(&self) -> bool {
        self.p.journal.is_some()
    }
    pub(crate) fn publish(
        mut self,
        owner: (Option<u64>, usize, usize),
        coverage: impl FnOnce() -> Option<ProtectedMix>,
    ) -> Result<(), SessionError> {
        if let Some(t) = &self.p.journal {
            let mut j = t.journal.lock().map_err(native)?;
            if t.dirty.swap(false, Ordering::AcqRel) {
                j.flush();
            }
            if !j.transferring {
                return Err(native("stale mixed input ownership"));
            }
            j.reconcile(owner, false);
        }
        // Old grant references are gone and new pin headroom is reserved.
        // Materialize the immutable replacement outside the state mutex.
        let updated = if self.ticket.is_some() {
            coverage()
        } else {
            None
        };
        let mut s = self.p.state.lock().map_err(native)?;
        if s.closed || s.wet || !Arc::ptr_eq(&self.generation, &s.generation) {
            return Err(native("source retired during mixed input update"));
        }
        if let Some(r) = s.request.as_mut() {
            if Some(r.ticket) != self.ticket || !matches!(r.fence, SourceFence::Monitored(_)) {
                return Err(native("mixed input ticket changed during update"));
            }
            r.fence = SourceFence::Monitored(updated.filter(|_| Instant::now() < r.deadline));
            if r.held
                .as_ref()
                .is_some_and(|cut| !r.fence.covers(r.key, r.seq, cut.source))
            {
                r.held = None;
                self.p.wake.notify_all();
                signal(&s);
            }
        }
        self.finished = true;
        Ok(())
    }
}
impl Drop for WindowTransfer {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Ok(mut s) = self.p.state.lock() {
            if !Arc::ptr_eq(&self.generation, &s.generation) {
                return;
            }
            if let Some(t) = &self.p.journal {
                t.reset(true);
            }
            if s.request
                .as_ref()
                .is_some_and(|r| Some(r.ticket) == self.ticket)
            {
                s.request = None;
                self.p.wake.notify_all();
                signal(&s);
            }
        }
    }
}
