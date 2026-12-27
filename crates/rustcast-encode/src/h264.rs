//! H.264 Annex-B / AVCC NAL parsing and AAC AudioSpecificConfig builders for RTMP/FLV.

/// Splits an H.264 Annex-B byte stream into individual NAL units (without start codes).
pub fn parse_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();
    let mut i = 0;
    let mut nal_start: Option<usize> = None;

    while i < len {
        let sc_len = if i + 3 < len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            Some(4)
        } else if i + 2 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(3)
        } else {
            None
        };

        if let Some(sc) = sc_len {
            if let Some(start) = nal_start
                && i > start
            {
                nals.push(&data[start..i]);
            }
            i += sc;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = nal_start
        && start < len
    {
        nals.push(&data[start..len]);
    }
    nals
}

/// Returns true if the Annex-B buffer contains an H.264 IDR keyframe (NAL type 5).
pub fn is_keyframe_annex_b(data: &[u8]) -> bool {
    parse_annex_b_nals(data)
        .into_iter()
        .any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5)
}

/// Extracts the first SPS (NAL type 7) and PPS (NAL type 8) from an Annex-B buffer.
pub fn extract_sps_pps(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut sps = None;
    let mut pps = None;
    for nal in parse_annex_b_nals(data) {
        if nal.is_empty() {
            continue;
        }
        match nal[0] & 0x1F {
            7 if sps.is_none() => sps = Some(nal.to_vec()),
            8 if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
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
/// (excluding AUD/SPS/PPS headers which are sent in the sequence header).
pub fn annex_b_to_avcc(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in parse_annex_b_nals(data) {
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
}
