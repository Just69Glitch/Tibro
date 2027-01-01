//! Fixed per-run wall-span aggregates; live snapshots are nontransactional.
pub mod video_queue;

use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
pub const EDGES_NS: [u64; 9] = [
    1_000_000,
    4_000_000,
    8_000_000,
    12_000_000,
    16_700_000,
    25_000_000,
    33_400_000,
    50_000_000,
    100_000_000,
];
macro_rules! metrics_enum {($name:ident,$($v:ident),+)=>{#[derive(Clone,Copy,Debug)] #[repr(usize)] pub enum $name {$($v),+} impl $name {pub const ALL:&'static [Self]=&[$(Self::$v),+];pub const fn name(self)->&'static str {match self {$(Self::$v=>stringify!($v)),+}}}};}
metrics_enum!(
    Span,
    NativePrerollCallback,
    NativeSampleCallback,
    NativeMapCopy,
    VideoSubmit,
    CaptionSubmit,
    VideoPendingAge,
    CaptionPendingAge,
    UiFrameCallback,
    UiVideoAllocate,
    UiVideoCopy,
    UiVideoAssign,
    UiCaptionBitmapModelBuild,
    UiCaptionAssign,
    CaptionRuntimeTick,
    CaptionNativeAdapterRender,
    CaptionPublishCallback,
    UiControlPoll,
    UiVideoPrepare,
    NativeVideoMap,
    NativeVideoAllocate,
    NativeVideoRowCopy
);
metrics_enum!(
    Counter,
    NativePrerolls,
    NativeSamples,
    UnknownKeys,
    DuplicatePrerolls,
    NativeErrors,
    NativeCopiedBytes,
    VideoAccepted,
    VideoRejected,
    VideoReplaced,
    CaptionAccepted,
    CaptionRejected,
    CaptionReplaced,
    UiCallbacks,
    UiVideoAssignments,
    UiVideoClears,
    UiVideoCopiedBytes,
    UiCaptionAssignments,
    UiCaptionImagesBuilt,
    UiCaptionCopiedBytes,
    CaptionTicks,
    CaptionUnchanged,
    CaptionErrors,
    CaptionOutputFrames,
    CaptionOutputImages,
    CaptionOutputBytes,
    UiControlPolls,
    UiCaptionClears,
    CaptionPublishedClears,
    VideoQueueInBuffers,
    VideoQueueOutBuffers,
    VideoQueueInBufferLists,
    VideoQueueOutBufferLists,
    VideoQueueInMissingPts,
    VideoQueueOutMissingPts,
    VideoQueueInDiscont,
    VideoQueueOutDiscont,
    VideoQueueInSegments,
    VideoQueueOutSegments,
    VideoQueueInFlushStarts,
    VideoQueueOutFlushStarts
);
#[derive(Clone, Default)]
pub struct Profiler(
    Option<Arc<Metrics>>,
    Option<crate::request_timing::RequestTiming>,
);
struct Metrics {
    native_video_trace: bool,
    epoch: Instant,
    saturated: AtomicBool,
    spans: [AtomicSpan; Span::ALL.len()],
    counters: [AtomicU64; Counter::ALL.len()],
}
#[derive(Default)]
struct AtomicSpan {
    bins: [AtomicU64; 10],
    samples: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}
#[derive(Clone, Debug, Default)]
pub struct SpanSnapshot {
    pub bins: [u64; 10],
    pub samples: u64,
    pub total_ns: u64,
    pub max_ns: u64,
}
impl Metrics {
    fn clamp(&self, n: u128) -> u64 {
        if n > u64::MAX as u128 {
            self.saturated.store(true, Ordering::Relaxed);
            u64::MAX
        } else {
            n as u64
        }
    }
    fn add(&self, to: &AtomicU64, n: u64) {
        let _ = to.try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            if old.checked_add(n).is_none() {
                self.saturated.store(true, Ordering::Relaxed);
            }
            Some(old.saturating_add(n))
        });
    }
}
impl Profiler {
    pub fn enabled() -> Self {
        Self::with_native_video_trace(false)
    }
    pub fn enabled_with_native_video_trace() -> Self {
        Self::with_native_video_trace(true)
    }
    fn with_native_video_trace(native_video_trace: bool) -> Self {
        Self(
            Some(Arc::new(Metrics {
                native_video_trace,
                epoch: Instant::now(),
                saturated: AtomicBool::new(false),
                spans: std::array::from_fn(|_| AtomicSpan::default()),
                counters: std::array::from_fn(|_| AtomicU64::new(0)),
            })),
            None,
        )
    }
    pub fn with_request_timing(mut self) -> Self {
        if self.is_enabled() && self.1.is_none() {
            self.1 = Some(Default::default());
        }
        self
    }
    pub fn request_timing(&self) -> Option<&crate::request_timing::RequestTiming> {
        self.1.as_ref()
    }
    pub fn native_video_trace_enabled(&self) -> bool {
        self.0.as_ref().is_some_and(|m| m.native_video_trace)
    }
    fn span_enabled(&self, span: Span) -> bool {
        self.is_enabled()
            && ((span as usize) < Span::NativeVideoMap as usize
                || self.native_video_trace_enabled())
    }
    pub fn is_enabled(&self) -> bool {
        self.0.is_some()
    }
    pub fn start(&self) -> Option<Instant> {
        self.0.as_ref().map(|_| Instant::now())
    }
    pub fn observe_since(&self, span: Span, start: Option<Instant>) {
        if self.span_enabled(span)
            && let Some(start) = start
        {
            self.observe(span, start.elapsed());
        }
    }
    pub fn observe(&self, span: Span, duration: Duration) {
        if !self.span_enabled(span) {
            return;
        }
        if let Some(m) = &self.0 {
            let ns = m.clamp(duration.as_nanos());
            let s = &m.spans[span as usize];
            let bin = EDGES_NS.iter().position(|&edge| ns <= edge).unwrap_or(9);
            m.add(&s.bins[bin], 1);
            m.add(&s.samples, 1);
            m.add(&s.total_ns, ns);
            s.max_ns.fetch_max(ns, Ordering::Relaxed);
        }
    }
    pub fn add(&self, counter: Counter, n: u64) {
        if (counter as usize) >= Counter::VideoQueueInBuffers as usize
            && !self.native_video_trace_enabled()
        {
            return;
        }
        if let Some(m) = &self.0 {
            m.add(&m.counters[counter as usize], n)
        }
    }
    pub fn snapshot(&self) -> Option<ProfileSnapshot> {
        self.0.as_ref().map(|m| {
            let elapsed_ns = m.clamp(m.epoch.elapsed().as_nanos());
            let captured_unix_ns = m.clamp(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
            );
            ProfileSnapshot {
                native_video_trace: m.native_video_trace,
                elapsed_ns,
                captured_unix_ns,
                spans: std::array::from_fn(|i| {
                    let s = &m.spans[i];
                    SpanSnapshot {
                        bins: std::array::from_fn(|b| s.bins[b].load(Ordering::Relaxed)),
                        samples: s.samples.load(Ordering::Relaxed),
                        total_ns: s.total_ns.load(Ordering::Relaxed),
                        max_ns: s.max_ns.load(Ordering::Relaxed),
                    }
                }),
                counters: std::array::from_fn(|i| m.counters[i].load(Ordering::Relaxed)),
                saturated: m.saturated.load(Ordering::Relaxed),
            }
        })
    }
    /// Borrowed guard: no allocation or Arc clone. Disabled guards read no clocks.
    pub fn guard(&self, span: Span) -> SpanGuard<'_> {
        SpanGuard {
            profiler: self,
            span,
            start: if self.span_enabled(span) {
                self.start()
            } else {
                None
            },
        }
    }
}
pub struct SpanGuard<'a> {
    profiler: &'a Profiler,
    span: Span,
    start: Option<Instant>,
}
impl Drop for SpanGuard<'_> {
    fn drop(&mut self) {
        self.profiler.observe_since(self.span, self.start)
    }
}
#[derive(Clone, Debug)]
pub struct ProfileSnapshot {
    pub native_video_trace: bool,
    pub elapsed_ns: u64,
    pub captured_unix_ns: u64,
    pub saturated: bool,
    pub spans: [SpanSnapshot; Span::ALL.len()],
    pub counters: [u64; Counter::ALL.len()],
}
impl ProfileSnapshot {
    /// Version 1: cumulative integer nanoseconds/counts, approximate while writers run.
    pub fn write_line(&self, out: &mut impl Write) -> io::Result<()> {
        write!(
            out,
            "{{\"version\":1,\"schema\":3,\"native_video_trace\":{},\"captured_unix_ns\":{},\"elapsed_ns\":{},\"saturated\":{},\"edges_ns\":{:?},\"spans\":{{",
            self.native_video_trace,
            self.captured_unix_ns,
            self.elapsed_ns,
            self.saturated,
            EDGES_NS
        )?;
        for (i, span) in Span::ALL.iter().enumerate() {
            if i > 0 {
                write!(out, ",")?;
            }
            let s = &self.spans[i];
            write!(
                out,
                "\"{}\":{{\"bins\":{:?},\"samples\":{},\"total_ns\":{},\"max_ns\":{}}}",
                span.name(),
                s.bins,
                s.samples,
                s.total_ns,
                s.max_ns
            )?;
        }
        write!(out, "}},\"counters\":{{")?;
        for (i, counter) in Counter::ALL.iter().enumerate() {
            if i > 0 {
                write!(out, ",")?;
            }
            write!(out, "\"{}\":{}", counter.name(), self.counters[i])?;
        }
        writeln!(out, "}}}}")
    }
}
