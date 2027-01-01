use crate::metrics::Metrics;
use std::{sync::Arc, time::Instant};
pub const COST_PHASE_COUNT: usize = 15;
pub const MAX_SEEK_TIMINGS: usize = 48;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum CostPhase {
    NativeBuildCall,
    NativeOpen,
    SeekSendCall,
    SeekToSample,
    NativeSamplePrepare,
    AtlasCopy,
    NativeNullCall,
    NativeDispose,
    OwnerWitness,
    JpegEncode,
    ArtifactWrite,
    LeaseRead,
    JpegDecode,
    Crop,
    Publication,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhaseTiming {
    pub started: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub abandoned: u64,
    pub total_ns: u64,
    pub max_ns: u64,
    pub active_elapsed_ns: Option<u64>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingEnd {
    Active,
    Succeeded,
    Failed,
    Abandoned,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekTiming {
    pub ordinal: u8,
    pub elapsed_ns: u64,
    pub end: TimingEnd,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CostSnapshot {
    pub phases: [PhaseTiming; COST_PHASE_COUNT],
    pub seeks: [Option<SeekTiming>; MAX_SEEK_TIMINGS],
    pub atlas_cells_copied: u64,
    pub jpeg_bytes_encoded: u64,
    pub artifact_bytes_written: u64,
    pub lease_bytes_read: u64,
    pub decoded_rgb_bytes: u64,
    pub cropped_rgb_bytes: u64,
    pub overflowed: bool,
}
impl Default for CostSnapshot {
    fn default() -> Self {
        Self {
            phases: [PhaseTiming::default(); COST_PHASE_COUNT],
            seeks: [None; MAX_SEEK_TIMINGS],
            atlas_cells_copied: 0,
            jpeg_bytes_encoded: 0,
            artifact_bytes_written: 0,
            lease_bytes_read: 0,
            decoded_rgb_bytes: 0,
            cropped_rgb_bytes: 0,
            overflowed: false,
        }
    }
}
#[derive(Clone, Copy)]
pub(crate) enum CostCounter {
    AtlasCellsCopied,
    JpegBytesEncoded,
    ArtifactBytesWritten,
    LeaseBytesRead,
    DecodedRgbBytes,
    CroppedRgbBytes,
}
#[derive(Clone, Copy)]
struct Stamp {
    real: Instant,
}
impl Stamp {
    fn now() -> Self {
        Self {
            real: Instant::now(),
        }
    }
    fn elapsed(self) -> u64 {
        self.real.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
    }
}
#[derive(Default)]
pub(crate) struct CostState {
    snapshot: CostSnapshot,
    active: [Option<Stamp>; COST_PHASE_COUNT],
    seek: Option<usize>,
}
impl CostState {
    fn snapshot(&self) -> CostSnapshot {
        let mut s = self.snapshot.clone();
        for (i, start) in self.active.iter().enumerate() {
            if let Some(start) = start {
                let elapsed = start.elapsed();
                s.phases[i].active_elapsed_ns = Some(elapsed);
                if i == CostPhase::SeekToSample as usize
                    && let Some(slot) = self.seek
                {
                    s.seeks[slot] = Some(SeekTiming {
                        ordinal: slot as u8,
                        elapsed_ns: elapsed,
                        end: TimingEnd::Active,
                    });
                }
            }
        }
        s
    }
}
pub(crate) struct CostSpan {
    metrics: Arc<Metrics>,
    phase: CostPhase,
    valid: bool,
}
impl CostSpan {
    pub(crate) fn finish(mut self, succeeded: bool) {
        self.close(if succeeded {
            TimingEnd::Succeeded
        } else {
            TimingEnd::Failed
        });
    }
    fn close(&mut self, end: TimingEnd) {
        if !self.valid {
            return;
        }
        self.valid = false;
        let mut state = self.metrics.cost.lock().unwrap_or_else(|e| e.into_inner());
        let i = self.phase as usize;
        let Some(start) = state.active[i].take() else {
            state.snapshot.overflowed = true;
            return;
        };
        let elapsed = start.elapsed();
        let p = &mut state.snapshot.phases[i];
        match end {
            TimingEnd::Succeeded => p.succeeded = p.succeeded.saturating_add(1),
            TimingEnd::Failed => p.failed = p.failed.saturating_add(1),
            TimingEnd::Abandoned => p.abandoned = p.abandoned.saturating_add(1),
            TimingEnd::Active => unreachable!(),
        };
        p.total_ns = p.total_ns.saturating_add(elapsed);
        p.max_ns = p.max_ns.max(elapsed);
        if i == CostPhase::SeekToSample as usize
            && let Some(slot) = state.seek.take()
        {
            state.snapshot.seeks[slot] = Some(SeekTiming {
                ordinal: slot as u8,
                elapsed_ns: elapsed,
                end,
            });
        }
    }
}
impl Drop for CostSpan {
    fn drop(&mut self) {
        self.close(TimingEnd::Abandoned);
    }
}
impl Metrics {
    pub(crate) fn span(self: &Arc<Self>, phase: CostPhase) -> CostSpan {
        self.start_cost(phase, None)
    }
    pub(crate) fn seek_span(self: &Arc<Self>, ordinal: u8) -> CostSpan {
        self.start_cost(CostPhase::SeekToSample, Some(ordinal))
    }
    fn start_cost(self: &Arc<Self>, phase: CostPhase, ordinal: Option<u8>) -> CostSpan {
        let mut state = self.cost.lock().unwrap_or_else(|e| e.into_inner());
        let i = phase as usize;
        let slot = ordinal.map(usize::from);
        let invalid = state.active[i].is_some()
            || slot.is_some_and(|n| n >= MAX_SEEK_TIMINGS || state.snapshot.seeks[n].is_some());
        if invalid {
            state.snapshot.overflowed = true;
        } else {
            state.active[i] = Some(Stamp::now());
            state.seek = if phase == CostPhase::SeekToSample {
                slot
            } else {
                state.seek
            };
            state.snapshot.phases[i].started = state.snapshot.phases[i].started.saturating_add(1);
        }
        CostSpan {
            metrics: self.clone(),
            phase,
            valid: !invalid,
        }
    }
    pub(crate) fn add_cost(&self, counter: CostCounter, amount: u64) {
        let mut s = self.cost.lock().unwrap_or_else(|e| e.into_inner());
        let v = match counter {
            CostCounter::AtlasCellsCopied => &mut s.snapshot.atlas_cells_copied,
            CostCounter::JpegBytesEncoded => &mut s.snapshot.jpeg_bytes_encoded,
            CostCounter::ArtifactBytesWritten => &mut s.snapshot.artifact_bytes_written,
            CostCounter::LeaseBytesRead => &mut s.snapshot.lease_bytes_read,
            CostCounter::DecodedRgbBytes => &mut s.snapshot.decoded_rgb_bytes,
            CostCounter::CroppedRgbBytes => &mut s.snapshot.cropped_rgb_bytes,
        };
        *v = v.saturating_add(amount);
    }
    pub fn cost_snapshot(&self) -> CostSnapshot {
        self.cost
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }
}
