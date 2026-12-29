//! H.264 Annex-B / AVCC NAL parsing and AAC AudioSpecificConfig builders for RTMP/FLV.

/// Zero-allocation iterator over Annex-B NAL unit slices (stripped of 3-byte / 4-byte start codes).
struct AnnexBNalIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> AnnexBNalIter<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        let mut iter = Self { data, pos: 0 };
        // Advance to first start code
        if let Some((idx, sc_len)) = find_start_code(data, 0) {
            iter.pos = idx + sc_len;
        } else {
            iter.pos = data.len();
        }
        iter
    }
}

#[inline]
fn find_start_code(data: &[u8], mut i: usize) -> Option<(usize, usize)> {
    let len = data.len();
    while i + 2 < len {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

impl<'a> Iterator for AnnexBNalIter<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.data.len() {
            let start = self.pos;
            if let Some((next_sc, sc_len)) = find_start_code(self.data, start) {
                self.pos = next_sc + sc_len;
                if next_sc > start {
                    return Some(&self.data[start..next_sc]);
                }
            } else {
                self.pos = self.data.len();
                return Some(&self.data[start..]);
            }
        }
        None
    }
}

/// Splits an H.264 Annex-B byte stream into individual NAL units (without start codes).
pub fn parse_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    AnnexBNalIter::new(data).collect()
}

/// Returns true if the Annex-B buffer contains an H.264 IDR keyframe (NAL type 5) with zero allocations.
pub fn is_keyframe_annex_b(data: &[u8]) -> bool {
    AnnexBNalIter::new(data).any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5)
}

/// Extracts the first SPS (NAL type 7) and PPS (NAL type 8) from an Annex-B buffer.
pub fn extract_sps_pps(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut sps = None;
    let mut pps = None;
    for nal in AnnexBNalIter::new(data) {
        if nal.is_empty() {
            continue;
        }
        match nal[0] & 0x1F {
            7 if sps.is_none() => sps = Some(nal.to_vec()),
            8 if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
        if sps.is_some() && pps.is_some() {
            break;
        }
    }
    Some((sps?, pps?))
}

/// Builds an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` from SPS and PPS NAL units.
pub fn build_avc_decoder_config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let profile = sps.get(1).copied().unwrap_or(0x64);
    let compat = sps.get(2).copied().unwrap_or(0x00);
    let level = sps.get(3).copied().unwrap_or(0x2A);

    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(0x01); // configurationVersion
    out.push(profile); // AVCProfileIndication
    out.push(compat); // profile_compatibility
    out.push(level); // AVCLevelIndication
    out.push(0xFF); // 6 reserved bits (1) + lengthSizeMinusOne (3 => 4-byte NAL lengths)
    out.push(0xE1); // 3 reserved bits (1) + numOfSequenceParameterSets (1)
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(0x01); // numOfPictureParameterSets (1)
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

/// Converts an H.264 Annex-B packet into 4-byte length-prefixed AVCC format for FLV/RTMP
/// into a caller-owned scratch buffer (zero per-frame allocations).
pub fn annex_b_to_avcc_into(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(data.len() + 16);
    for nal in AnnexBNalIter::new(data) {
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        // Skip AUD (9); keep slices & SEI; SPS/PPS are already delivered via sequence header.
        if nal_type == 9 || nal_type == 7 || nal_type == 8 {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
}

/// Converts an H.264 Annex-B packet into 4-byte length-prefixed AVCC format for FLV/RTMP
/// (excluding AUD/SPS/PPS headers which are sent in the sequence header).
pub fn annex_b_to_avcc(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    annex_b_to_avcc_into(data, &mut out);
    out
}

/// Builds the 2-byte ISO 14496-3 `AudioSpecificConfig` for AAC-LC (e.g., 48 kHz stereo = `[0x11, 0x90]`).
pub fn build_aac_audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    let object_type: u16 = 2; // AAC-LC
    let sr_index: u16 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        _ => 3, // default 48 kHz
    };
    let ch = channels.clamp(1, 7);
    let packed = (object_type << 11) | (sr_index << 7) | (ch << 3);
    packed.to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_annex_b_extracts_sps_pps_and_detects_keyframe() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A]); // SPS (type 7)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]); // PPS (type 8)
        stream.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84]); // IDR (type 5)

        let nals = parse_annex_b_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert!(is_keyframe_annex_b(&stream));

        let (sps, pps) = extract_sps_pps(&stream).expect("must find SPS and PPS");
        assert_eq!(sps, vec![0x67, 0x64, 0x00, 0x2A]);
        assert_eq!(pps, vec![0x68, 0xEE, 0x3C, 0x80]);

        let cfg = build_avc_decoder_config(&sps, &pps);
        assert_eq!(&cfg[..5], &[0x01, 0x64, 0x00, 0x2A, 0xFF]);

        let avcc = annex_b_to_avcc(&stream);
        assert_eq!(avcc, vec![0, 0, 0, 3, 0x65, 0x88, 0x84]);
    }

    #[test]
    fn builds_standard_48khz_stereo_aac_specific_config() {
        assert_eq!(build_aac_audio_specific_config(48_000, 2), [0x11, 0x90]);
        assert_eq!(build_aac_audio_specific_config(44_100, 2), [0x12, 0x10]);
    }

    #[test]
    fn annex_b_to_avcc_into_reuses_scratch_capacity() {
        let stream = [0, 0, 0, 1, 0x67, 0x64, 0, 0, 1, 0x65, 0x88, 0x84, 0x11];
        let mut scratch = Vec::with_capacity(256);
        let ptr = scratch.as_ptr();
        annex_b_to_avcc_into(&stream, &mut scratch);
        assert_eq!(scratch, vec![0, 0, 0, 4, 0x65, 0x88, 0x84, 0x11]);
        assert_eq!(scratch.as_ptr(), ptr, "must reuse pre-allocated scratch without realloc");
    }
}
