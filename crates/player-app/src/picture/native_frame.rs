#![forbid(unsafe_code)]
//! One optional spare per preview. No native mapping or frame lifetime is extended.
use std::{
    ffi::OsStr,
    sync::{Arc, Mutex},
};
const CAPACITY_LIMIT: usize = 64 * 1024 * 1024;
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NativeFrameMode {
    #[default]
    Copy,
    Reuse,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NativeFrameStats {
    pub fresh: u64,
    pub reused: u64,
    pub returned: u64,
    pub discarded: u64,
    pub spare_count: usize,
    pub spare_capacity: usize,
    pub peak_retained_capacity: usize,
    pub closed: bool,
}
#[derive(Default)]
struct Storage {
    spare: Option<Vec<u8>>,
    stats: NativeFrameStats,
}
#[derive(Clone)]
pub struct NativeFramePool {
    mode: NativeFrameMode,
    storage: Arc<Mutex<Storage>>,
}
impl NativeFramePool {
    pub fn new(mode: NativeFrameMode) -> Self {
        Self {
            mode,
            storage: Arc::new(Mutex::new(Storage::default())),
        }
    }
    pub fn acquire(&self, size: usize) -> Vec<u8> {
        let (spare, reuse) = {
            let mut s = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            let spare = if self.mode == NativeFrameMode::Reuse && !s.stats.closed {
                s.spare.take()
            } else {
                None
            };
            let reuse = spare
                .as_ref()
                .is_some_and(|v| v.capacity() >= size && v.capacity() <= CAPACITY_LIMIT);
            s.stats.spare_count = 0;
            s.stats.spare_capacity = 0;
            if reuse {
                s.stats.reused = s.stats.reused.saturating_add(1);
            } else {
                s.stats.fresh = s.stats.fresh.saturating_add(1);
                if spare.is_some() {
                    s.stats.discarded = s.stats.discarded.saturating_add(1);
                }
            }
            (spare, reuse)
        };
        if reuse {
            let mut rgba = spare.expect("qualified spare");
            rgba.clear();
            rgba
        } else {
            drop(spare);
            Vec::with_capacity(size)
        }
    }
    pub fn recycle(&self, rgba: Vec<u8>) {
        // A picture that went straight to the graphics card never took memory from here.
        if rgba.capacity() == 0 {
            return;
        }
        let mut returned = Some(rgba);
        let evicted = {
            let mut s = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            s.stats.returned = s.stats.returned.saturating_add(1);
            let capacity = returned.as_ref().expect("return owned").capacity();
            if self.mode == NativeFrameMode::Reuse && !s.stats.closed && capacity <= CAPACITY_LIMIT
            {
                let old = std::mem::replace(&mut s.spare, returned.take());
                s.stats.spare_count = 1;
                s.stats.spare_capacity = capacity;
                s.stats.peak_retained_capacity = s.stats.peak_retained_capacity.max(capacity);
                if old.is_some() {
                    s.stats.discarded = s.stats.discarded.saturating_add(1);
                }
                old
            } else {
                s.stats.discarded = s.stats.discarded.saturating_add(1);
                None
            }
        };
        drop(evicted);
        drop(returned);
    }
    pub fn close(&self) {
        let spare = {
            let mut s = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            s.stats.closed = true;
            let spare = s.spare.take();
            if spare.is_some() {
                s.stats.discarded = s.stats.discarded.saturating_add(1);
            }
            s.stats.spare_count = 0;
            s.stats.spare_capacity = 0;
            spare
        };
        drop(spare);
    }
    pub fn stats(&self) -> NativeFrameStats {
        self.storage.lock().unwrap_or_else(|e| e.into_inner()).stats
    }
    pub fn diagnostic(&self) -> String {
        let s = self.stats();
        format!(
            "native_frame_stats={{\"version\":1,\"mode\":\"{}\",\"fresh\":{},\"reused\":{},\"returned\":{},\"discarded\":{},\"spare_count\":{},\"spare_capacity\":{},\"peak_retained_capacity\":{},\"spare_limit\":1,\"capacity_limit\":67108864,\"closed\":{}}}",
            self.mode.as_str(),
            s.fresh,
            s.reused,
            s.returned,
            s.discarded,
            s.spare_count,
            s.spare_capacity,
            s.peak_retained_capacity,
            s.closed
        )
    }
}
impl NativeFrameMode {
    pub fn parse(value: Option<&OsStr>) -> Result<Self, &'static str> {
        match value {
            None => Ok(Self::Copy),
            Some(v) if v == "copy" => Ok(Self::Copy),
            Some(v) if v == "reuse" => Ok(Self::Reuse),
            _ => Err("TIBRO_NATIVE_FRAME must be copy or reuse"),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Reuse => "reuse",
        }
    }
}
