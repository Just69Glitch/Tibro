/// Read a single progressive 8-bit 4:2:0 SPS and confirm that the only PPS
/// references it. In-band AVC3 and configurations outside this subset retain
/// the decoder's normal caps. This runs only on compressed CAPS changes.
pub(super) fn signalled_range(config: &[u8]) -> Option<(u32, u32, bool)> {
    if config.len() > 4096
        || *config.first()? != 1
        || *config.get(4)? != 0xff
        || *config.get(5)? != 0xe1
    {
        return None;
    }
    let (sps, tail) = length_prefixed_nal(config.get(6..)?, 7)?;
    if tail.first() != Some(&1) {
        return None;
    }
    let (pps, extra) = length_prefixed_nal(tail.get(1..)?, 8)?;
    let mut sps = Bits::from_nal(sps)?;
    let profile = sps.read(8)?;
    if profile != u32::from(config[1])
        || sps.read(8)? != u32::from(config[2])
        || sps.read(8)? != u32::from(config[3])
    {
        return None;
    }
    let sps_id = sps.ue()?;
    let mut pps = Bits::from_nal(pps)?;
    let _pps_id = pps.ue()?;
    if sps_id > 31 || pps.ue()? != sps_id {
        return None;
    }
    match profile {
        66 | 77 if extra.is_empty() => {}
        100 if extra.is_empty() || extra == [0xfd, 0xf8, 0xf8, 0] => {
            if sps.ue()? != 1 || sps.ue()? != 0 || sps.ue()? != 0 {
                return None;
            }
            let _transform_bypass = sps.read(1)?;
            // Custom scaling matrices.
            if sps.read(1)? != 0 {
                return None;
            }
        }
        _ => return None,
    }
    let _log2_max_frame_num_minus4 = sps.ue()?;
    match sps.ue()? {
        0 => {
            let _log2_max_pic_order_cnt_lsb_minus4 = sps.ue()?;
        }
        2 => {}
        _ => return None,
    }
    let _max_num_ref_frames = sps.ue()?;
    let _gaps_in_frame_num_allowed = sps.read(1)?;
    let mut width = (sps.ue()? + 1) * 16;
    let mut height = (sps.ue()? + 1) * 16;
    // Interlaced.
    if sps.read(1)? == 0 {
        return None;
    }
    let _direct_8x8_inference = sps.read(1)?;
    if sps.read(1)? != 0 {
        width = width.checked_sub(2 * (sps.ue()? + sps.ue()?))?;
        height = height.checked_sub(2 * (sps.ue()? + sps.ue()?))?;
    }
    // No VUI.
    if sps.read(1)? == 0 {
        return None;
    }
    if sps.read(1)? != 0 && sps.read(8)? == 255 {
        sps.read(32)?;
    } // Extended SAR.
    if sps.read(1)? != 0 {
        sps.read(1)?;
    } // Overscan.
    // No explicit video signal type.
    if sps.read(1)? == 0 {
        return None;
    }
    let _video_format = sps.read(3)?;
    let full = sps.read(1)? != 0;
    // The encoded caps and the SPS must agree on the known matrix.
    if sps.read(1)? == 0 {
        return None;
    }
    let _primaries = sps.read(8)?;
    let _transfer = sps.read(8)?;
    if sps.read(8)? != 1 {
        return None;
    }
    Some((width, height, full))
}

fn length_prefixed_nal(bytes: &[u8], nal_type: u8) -> Option<(&[u8], &[u8])> {
    let length = usize::from(u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?));
    let (nal, tail) = bytes.get(2..)?.split_at_checked(length)?;
    let (&header, payload) = nal.split_first()?;
    (header & 0x80 == 0 && header & 0x60 != 0 && header & 0x1f == nal_type)
        .then_some((payload, tail))
}

struct Bits {
    rbsp: Vec<u8>,
    bit: usize,
}

impl Bits {
    fn from_nal(bytes: &[u8]) -> Option<Self> {
        let mut rbsp = Vec::with_capacity(bytes.len());
        let mut zeros = 0;
        for (index, &byte) in bytes.iter().enumerate() {
            if zeros == 2 && byte <= 3 {
                if byte != 3 || *bytes.get(index + 1)? > 3 {
                    return None;
                }
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            rbsp.push(byte);
        }
        Some(Self { rbsp, bit: 0 })
    }
    fn read(&mut self, count: usize) -> Option<u32> {
        if self.bit + count > self.rbsp.len() * 8 {
            return None;
        }
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | u32::from((self.rbsp[self.bit / 8] >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(value)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut leading = 0;
        while self.read(1)? == 0 {
            leading += 1;
            if leading > 16 {
                return None;
            }
        }
        Some((1 << leading) - 1 + self.read(leading)?)
    }
}
