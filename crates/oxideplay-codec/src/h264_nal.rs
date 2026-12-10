//! Pure-Rust H.264 Annex-B <-> AVCC bitstream conversion helpers for cross-platform interoperability
//! between Windows Media Foundation (Annex-B start codes) and Apple VideoToolbox (length-prefixed AVCC).

/// Splits an H.264 Annex-B byte stream into individual NAL unit slices (without start codes).
/// Supports both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes.
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();
    let mut i = 0;

    // Find first start code
    let mut current_start: Option<usize> = None;
    while i < len {
        if let Some(sc_len) = start_code_len_at(data, i) {
            if let Some(nal_start) = current_start {
                if nal_start < i {
                    nals.push(&data[nal_start..i]);
                }
            }
            i += sc_len;
            current_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(nal_start) = current_start {
        if nal_start < len {
            nals.push(&data[nal_start..len]);
        }
    }

    nals
}

#[inline]
fn start_code_len_at(data: &[u8], i: usize) -> Option<usize> {
    if i + 3 <= data.len() && data[i] == 0 && data[i + 1] == 0 {
        if data[i + 2] == 1 {
            return Some(3);
        }
        if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
            return Some(4);
        }
    }
    None
}

/// Extracts optional SPS (NAL type 7) and PPS (NAL type 8) parameter sets from an Annex-B stream
/// and converts the remaining VCL/SEI NALs into 4-byte big-endian length-prefixed AVCC payloads.
pub fn extract_sps_pps_and_avcc(annex_b: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>, Vec<u8>) {
    let nals = split_annex_b_nals(annex_b);
    let mut sps = None;
    let mut pps = None;
    let mut avcc = Vec::with_capacity(annex_b.len() + 16);

    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        match nal_type {
            7 => sps = Some(nal.to_vec()),
            8 => pps = Some(nal.to_vec()),
            _ => {
                let len_bytes = (nal.len() as u32).to_be_bytes();
                avcc.extend_from_slice(&len_bytes);
                avcc.extend_from_slice(nal);
            }
        }
    }

    (sps, pps, avcc)
}

/// Converts a length-prefixed AVCC buffer (typically 4-byte big-endian NAL lengths) into Annex-B,
/// optionally prepending SPS & PPS NAL units (e.g., on keyframes).
pub fn avcc_to_annex_b(
    avcc: &[u8],
    sps: Option<&[u8]>,
    pps: Option<&[u8]>,
    nal_len_size: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(avcc.len() + 96);

    if let Some(sps_bytes) = sps {
        if !sps_bytes.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(sps_bytes);
        }
    }
    if let Some(pps_bytes) = pps {
        if !pps_bytes.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(pps_bytes);
        }
    }

    let len_bytes = nal_len_size.clamp(1, 4);
    let mut pos = 0usize;
    while pos + len_bytes <= avcc.len() {
        let mut nal_len = 0usize;
        for b in &avcc[pos..pos + len_bytes] {
            nal_len = (nal_len << 8) | usize::from(*b);
        }
        pos += len_bytes;
        if nal_len == 0 || pos + nal_len > avcc.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[pos..pos + nal_len]);
        pos += nal_len;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_annex_b_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F, // SPS
            0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR
        ];
        let nals = split_annex_b_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42, 0x00, 0x1F]);
        assert_eq!(nals[1], &[0x68, 0xCE, 0x3C, 0x80]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x84, 0x21]);
    }

    #[test]
    fn roundtrips_annex_b_to_avcc_and_back() {
        let sps_raw = [0x67, 0x42, 0xC0, 0x1E];
        let pps_raw = [0x68, 0xCE, 0x38, 0x80];
        let idr_raw = [0x65, 0x88, 0x84, 0x21, 0xAA, 0xBB];

        let mut annex_b = Vec::new();
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&sps_raw);
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&pps_raw);
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&idr_raw);

        let (sps, pps, avcc) = extract_sps_pps_and_avcc(&annex_b);
        assert_eq!(sps.as_deref(), Some(sps_raw.as_slice()));
        assert_eq!(pps.as_deref(), Some(pps_raw.as_slice()));
        assert_eq!(avcc[0..4], (idr_raw.len() as u32).to_be_bytes());
        assert_eq!(&avcc[4..], &idr_raw);

        let back = avcc_to_annex_b(&avcc, sps.as_deref(), pps.as_deref(), 4);
        assert_eq!(back, annex_b);
    }
}
