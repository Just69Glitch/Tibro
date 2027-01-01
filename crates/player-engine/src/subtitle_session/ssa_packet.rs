//! Matroska SSA omits the ASS Layer value in its otherwise shared packet layout.
//! https://www.matroska.org/technical/subtitles.html#ssaass-subtitles
//! Keep this bounded normalization on the collector, after stream-time mapping.
use super::{CaptionCancellation, CaptionFailure, MAX_PACKET, SubtitlePacket, validate_packet};

fn check(cancel: &CaptionCancellation) -> Result<(), CaptionFailure> {
    if cancel.is_cancelled() {
        Err(CaptionFailure::Cancelled)
    } else {
        Ok(())
    }
}

pub(super) fn normalize_packet(
    mut packet: SubtitlePacket,
    cancel: &CaptionCancellation,
) -> Result<SubtitlePacket, CaptionFailure> {
    check(cancel)?;
    if packet.data.len() > MAX_PACKET {
        return Err(CaptionFailure::ResourceLimit(
            "normalized SSA packet 256KiB",
        ));
    }
    let first = packet
        .data
        .iter()
        .position(|byte| *byte == b',')
        .ok_or(CaptionFailure::InvalidData("SSA timed packet fields"))?;
    let second = packet.data[first + 1..]
        .iter()
        .position(|byte| *byte == b',')
        .map(|relative| first + 1 + relative)
        .ok_or(CaptionFailure::InvalidData("SSA timed packet fields"))?;
    match &packet.data[first + 1..second] {
        b"" => {
            let length = packet
                .data
                .len()
                .checked_add(1)
                .filter(|length| *length <= MAX_PACKET)
                .ok_or(CaptionFailure::ResourceLimit(
                    "normalized SSA packet 256KiB",
                ))?;
            check(cancel)?;
            // The sole new byte is bounded before allocating; ReadOrder, the
            // other seven fields and every text comma/tag/UTF-8 byte stay exact.
            let mut data = Vec::with_capacity(length);
            data.extend_from_slice(&packet.data[..first + 1]);
            data.push(b'0');
            data.extend_from_slice(&packet.data[first + 1..]);
            packet.data = data;
        }
        b"0" => {}
        _ => {
            validate_packet(&packet)?;
            return Err(CaptionFailure::InvalidData("SSA packet layer"));
        }
    }
    // Reuse the established UTF-8/NUL/field/ReadOrder/interval contract. A bad
    // packet fails the entire scan before the normalized bytes reach its log.
    validate_packet(&packet)?;
    check(cancel)?;
    Ok(packet)
}
