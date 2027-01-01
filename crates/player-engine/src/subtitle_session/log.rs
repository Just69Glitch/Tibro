use super::caption_capsule::{CapsuleLease, CapsuleSeal};
use super::{
    CaptionFailure, CaptionWindow, IndexedPacket, MAX_PACKET, SubtitlePacket, io, validate_packet,
};
use gstreamer as gst;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
const DISK_CAP: u64 = 128 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"CHCAP001";
const FOOTER: u64 = 25;
const SEED: u64 = 14695981039346656037;
const CREATE_ATTEMPTS: usize = 16;
static NEXT: AtomicU64 = AtomicU64::new(0);
fn hash(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h = (h ^ u64::from(*b)).wrapping_mul(1099511628211);
    }
    h
}
pub(super) struct PacketLog {
    file: Option<File>,
    path: Option<PathBuf>,
    capsule: Option<Box<dyn CapsuleLease>>,
    log_offset: u64,
    bytes: u64,
    checksum: u64,
    sealed: Option<(u64, u64, u64)>,
    cap: u64,
}

impl Drop for PacketLog {
    fn drop(&mut self) {
        self.file = None;
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}
impl PacketLog {
    pub(super) fn create(dir: &Path) -> Result<Self, CaptionFailure> {
        // No directory cleanup, glob deletion, or persistent reuse. create_new is
        // the ownership proof for exactly this file, including on failure.
        Self::create_with_paths((0..CREATE_ATTEMPTS).map(|_| {
            dir.join(format!(
                "tibro-caption-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
        }))
    }
    fn create_with_paths(paths: impl IntoIterator<Item = PathBuf>) -> Result<Self, CaptionFailure> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        for path in paths.into_iter().take(CREATE_ATTEMPTS) {
            let file = match options.open(&path) {
                Ok(file) => file,
                // Existing paths have no ownership proof. Leave them untouched
                // and try only the next bounded candidate.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(io(error)),
            };
            let mut log = Self {
                file: Some(file),
                path: Some(path),
                capsule: None,
                log_offset: 0,
                bytes: 0,
                checksum: SEED,
                sealed: None,
                cap: DISK_CAP,
            };
            // On header failure Drop still closes/removes only this file,
            // whose exclusive create_new succeeded above.
            log.write(MAGIC)?;
            return Ok(log);
        }
        Err(CaptionFailure::ResourceLimit(
            "caption log filename candidates",
        ))
    }
    pub(super) fn set_cap(&mut self, cap: u64) -> Result<(), CaptionFailure> {
        if cap < self.bytes + FOOTER {
            return Err(CaptionFailure::ResourceLimit(
                "aggregate caption disk budget",
            ));
        }
        self.cap = cap.min(DISK_CAP);
        Ok(())
    }
    pub(super) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
    pub(super) fn bytes(&self) -> u64 {
        self.bytes
    }
    fn file(&mut self) -> Result<&mut File, CaptionFailure> {
        self.file.as_mut().ok_or(CaptionFailure::CorruptLog)
    }
    pub(super) fn from_capsule(owner: Box<dyn CapsuleLease>, seal: CapsuleSeal, cap: u64) -> Self {
        let sealed = (seal.len - FOOTER, seal.hash, seal.count);
        Self {
            file: None,
            path: None,
            capsule: Some(owner),
            log_offset: seal.start,
            bytes: seal.len,
            checksum: seal.hash,
            sealed: Some(sealed),
            cap,
        }
    }
    pub(super) fn into_capsule(mut self) -> Option<Box<dyn CapsuleLease>> {
        self.capsule.take()
    }
    pub(super) fn copy_sealed(
        &mut self,
        bytes: &mut [u8],
        stop: impl Fn() -> bool,
    ) -> Result<(), CaptionFailure> {
        if self.sealed.is_none() || bytes.len() as u64 != self.bytes {
            return Err(CaptionFailure::CorruptLog);
        }
        let file = self.file()?;
        let cursor = file.stream_position().map_err(io)?;
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        let read = (|| {
            for chunk in bytes.chunks_mut(64 * 1024) {
                if stop() {
                    return Err(CaptionFailure::Cancelled);
                }
                file.read_exact(chunk).map_err(io)?;
            }
            Ok(())
        })();
        file.seek(SeekFrom::Start(cursor)).map_err(io)?;
        read
    }
    fn rewind(&mut self) -> Result<(), CaptionFailure> {
        let offset = self.log_offset;
        match &mut self.capsule {
            Some(capsule) => capsule.seek(SeekFrom::Start(offset)),
            None => self.file()?.seek(SeekFrom::Start(0)),
        }
        .map_err(io)?;
        Ok(())
    }
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<(), CaptionFailure> {
        match &mut self.capsule {
            Some(capsule) => capsule.read_exact(bytes),
            None => self.file()?.read_exact(bytes),
        }
        .map_err(|_| CaptionFailure::CorruptLog)
    }
    fn reserve(&self, n: u64) -> Result<(), CaptionFailure> {
        if self.sealed.is_some()
            || self
                .bytes
                .checked_add(n)
                .and_then(|v| v.checked_add(FOOTER))
                .is_none_or(|v| v > self.cap)
        {
            Err(CaptionFailure::ResourceLimit(
                "128MiB ephemeral caption log",
            ))
        } else {
            Ok(())
        }
    }
    fn write(&mut self, bytes: &[u8]) -> Result<(), CaptionFailure> {
        self.file()?.write_all(bytes).map_err(io)?;
        self.bytes += bytes.len() as u64;
        self.checksum = hash(self.checksum, bytes);
        Ok(())
    }
    pub(super) fn metadata(&mut self, bytes: &[u8]) -> Result<(), CaptionFailure> {
        self.reserve(5 + bytes.len() as u64)?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| CaptionFailure::ResourceLimit("metadata length"))?;
        self.write(&[2])?;
        self.write(&len.to_le_bytes())?;
        self.write(bytes)
    }
    pub(super) fn font_reference(&mut self, bytes: &[u8]) -> Result<(), CaptionFailure> {
        // Reserve the complete metadata record before hashing the original
        // attachment. The scanner may retain a normalized SFNT.
        self.reserve(53)?;
        let mut checksum = gst::glib::Checksum::new(gst::glib::ChecksumType::Sha256)
            .ok_or_else(|| super::native("font SHA-256 initialization"))?;
        checksum.update(bytes);
        let mut descriptor = [0u8; 48];
        descriptor[..8].copy_from_slice(b"CHFONT01");
        descriptor[8..16].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        descriptor[16..].copy_from_slice(&checksum.digest());
        self.metadata(&descriptor)
    }
    pub(super) fn packet(
        &mut self,
        ordinal: u64,
        packet: &SubtitlePacket,
    ) -> Result<(), CaptionFailure> {
        validate_packet(packet)?;
        self.reserve(29 + packet.data.len() as u64)?;
        self.write(&[1])?;
        self.write(&ordinal.to_le_bytes())?;
        self.write(&packet.pts_ms.to_le_bytes())?;
        self.write(&packet.duration_ms.to_le_bytes())?;
        self.write(&(packet.data.len() as u32).to_le_bytes())?;
        self.write(&packet.data)
    }
    pub(super) fn finish(&mut self, count: u64) -> Result<(), CaptionFailure> {
        self.reserve(0)?;
        let seal = (self.bytes, self.checksum, count);
        let mut footer = vec![255];
        footer.extend_from_slice(&seal.0.to_le_bytes());
        footer.extend_from_slice(&seal.1.to_le_bytes());
        footer.extend_from_slice(&seal.2.to_le_bytes());
        self.file()?.write_all(&footer).map_err(io)?;
        self.file()?.flush().map_err(io)?;
        self.file()?.sync_data().map_err(io)?;
        self.bytes += FOOTER;
        self.sealed = Some(seal);
        Ok(())
    }
    pub(super) fn query(&mut self, q: i64) -> Result<Vec<IndexedPacket>, CaptionFailure> {
        self.query_window(q).map(|window| window.packets)
    }
    pub(super) fn query_window(&mut self, q: i64) -> Result<CaptionWindow, CaptionFailure> {
        self.query_window_bounded(q, 8 * 1024 * 1024)
    }
    pub(super) fn query_window_bounded(
        &mut self,
        q: i64,
        max_active: usize,
    ) -> Result<CaptionWindow, CaptionFailure> {
        self.query_window_checked(q, max_active, || Ok(()))
    }
    pub(super) fn query_window_checked(
        &mut self,
        q: i64,
        max_active: usize,
        checkpoint: impl Fn() -> Result<(), CaptionFailure>,
    ) -> Result<CaptionWindow, CaptionFailure> {
        let (end, expected_hash, count) = self.sealed.ok_or(CaptionFailure::CorruptLog)?;
        let length = match &self.capsule {
            Some(capsule) => capsule.byte_len().checked_sub(self.log_offset),
            None => Some(self.file()?.metadata().map_err(io)?.len()),
        };
        if length != Some(self.bytes) || self.bytes > self.cap {
            return Err(CaptionFailure::CorruptLog);
        }
        self.rewind()?;
        let mut h = SEED;
        let mut position = 0u64;
        let mut ordinal = 0u64;
        let mut active_bytes = 0usize;
        let mut result = Vec::new();
        let mut next_boundary_ms: Option<i64> = None;
        if self.read(8, &mut h, &mut position, end)? != MAGIC {
            return Err(CaptionFailure::CorruptLog);
        }
        while position < end {
            checkpoint()?;
            let tag = self.read(1, &mut h, &mut position, end)?[0];
            if tag == 2 {
                let len = u32::from_le_bytes(
                    self.read(4, &mut h, &mut position, end)?
                        .try_into()
                        .map_err(|_| CaptionFailure::CorruptLog)?,
                ) as usize;
                let mut remaining = len;
                while remaining > 0 {
                    checkpoint()?;
                    let n = remaining.min(64 * 1024);
                    self.read(n, &mut h, &mut position, end)?;
                    remaining -= n;
                }
                continue;
            }
            if tag != 1 {
                return Err(CaptionFailure::CorruptLog);
            }
            let header = self.read(28, &mut h, &mut position, end)?;
            let seq = u64::from_le_bytes(
                header[0..8]
                    .try_into()
                    .map_err(|_| CaptionFailure::CorruptLog)?,
            );
            let pts_ms = i64::from_le_bytes(
                header[8..16]
                    .try_into()
                    .map_err(|_| CaptionFailure::CorruptLog)?,
            );
            let duration_ms = i64::from_le_bytes(
                header[16..24]
                    .try_into()
                    .map_err(|_| CaptionFailure::CorruptLog)?,
            );
            let len = u32::from_le_bytes(
                header[24..28]
                    .try_into()
                    .map_err(|_| CaptionFailure::CorruptLog)?,
            ) as usize;
            if seq != ordinal || len == 0 || len > MAX_PACKET {
                return Err(CaptionFailure::CorruptLog);
            }
            let end_ms = pts_ms
                .checked_add(duration_ms)
                .ok_or(CaptionFailure::CorruptLog)?;
            let active = pts_ms <= q && q < end_ms;
            if active {
                active_bytes = active_bytes
                    .checked_add(len)
                    .ok_or(CaptionFailure::ResourceLimit("active packet bytes"))?;
                if result.len() >= 4096 || active_bytes > max_active.min(8 * 1024 * 1024) {
                    return Err(CaptionFailure::ResourceLimit(
                        "active subtitle packet reservation",
                    ));
                }
            }
            let data = self.read(len, &mut h, &mut position, end)?;
            let packet = SubtitlePacket {
                data,
                pts_ms,
                duration_ms,
            };
            validate_packet(&packet)?;
            let end_ms = pts_ms
                .checked_add(duration_ms)
                .ok_or(CaptionFailure::CorruptLog)?;
            for boundary in [pts_ms, end_ms] {
                if boundary > q {
                    next_boundary_ms =
                        Some(next_boundary_ms.map_or(boundary, |old| old.min(boundary)));
                }
            }
            if pts_ms <= q && q < end_ms {
                result.push(IndexedPacket { ordinal, packet });
            }
            ordinal = ordinal.checked_add(1).ok_or(CaptionFailure::CorruptLog)?;
        }
        if ordinal != count || h != expected_hash {
            return Err(CaptionFailure::CorruptLog);
        }
        let mut footer = [0u8; 25];
        self.read_exact(&mut footer)?;
        if footer[0] != 255
            || footer[1..9] != end.to_le_bytes()
            || footer[9..17] != expected_hash.to_le_bytes()
            || footer[17..25] != count.to_le_bytes()
        {
            return Err(CaptionFailure::CorruptLog);
        }
        Ok(CaptionWindow {
            packets: result,
            next_boundary_ms,
        })
    }
    fn read(
        &mut self,
        len: usize,
        h: &mut u64,
        position: &mut u64,
        end: u64,
    ) -> Result<Vec<u8>, CaptionFailure> {
        let next = position
            .checked_add(len as u64)
            .filter(|p| *p <= end)
            .ok_or(CaptionFailure::CorruptLog)?;
        let mut b = vec![0; len];
        self.read_exact(&mut b)?;
        *h = hash(*h, &b);
        *position = next;
        Ok(b)
    }
}
