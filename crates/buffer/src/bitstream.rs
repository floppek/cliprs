//! Video and audio bitstream utilities for ISO BMFF MP4 muxing.
//!
//! Handles Annex-B NAL splitting and AVCC/HVCC length-prefix conversion, H.264 `avcC`
//! and HEVC `hvcC` configuration record construction (including SPS RBSP parsing),
//! safe AAC ADTS header stripping, ISO 14496-3 `AudioSpecificConfig` synthesis,
//! and Opus `dOps` configuration construction.

use cliprs_common::{ClipError, Result, VideoCodec};

/// H.264 NAL unit type constants (ISO/IEC 14496-10).
pub const H264_NAL_IDR: u8 = 5;
pub const H264_NAL_SPS: u8 = 7;
pub const H264_NAL_PPS: u8 = 8;
pub const H264_NAL_AUD: u8 = 9;

/// HEVC NAL unit type constants (ITU-T H.265).
pub const HEVC_NAL_IDR_W_RADL: u8 = 19;
pub const HEVC_NAL_IDR_N_LP: u8 = 20;
pub const HEVC_NAL_CRA: u8 = 21;
pub const HEVC_NAL_VPS: u8 = 32;
pub const HEVC_NAL_SPS: u8 = 33;
pub const HEVC_NAL_PPS: u8 = 34;
pub const HEVC_NAL_AUD: u8 = 35;

/// Split an Annex-B bitstream (`00 00 01` or `00 00 00 01` start codes) into raw NAL units.
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let Some((_, mut nal_start)) = find_start_code(data, 0) else {
        return nals;
    };

    while nal_start < data.len() {
        match find_start_code(data, nal_start) {
            Some((next_sc_pos, next_nal_start)) => {
                if next_sc_pos > nal_start {
                    nals.push(&data[nal_start..next_sc_pos]);
                }
                nal_start = next_nal_start;
            }
            None => {
                if nal_start < data.len() {
                    nals.push(&data[nal_start..]);
                }
                break;
            }
        }
    }

    nals
}

/// Find the next 3-byte (`00 00 01`) or 4-byte (`00 00 00 01`) Annex-B start code at or after `from`.
/// Returns `(start_code_offset, first_nal_byte_offset)`.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = data.len();
    let mut i = from;
    while i + 2 < len {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, i + 3));
            }
            if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, i + 4));
            }
        }
        i += 1;
    }
    None
}

/// Try to parse `data` as 4-byte big-endian length-prefixed NAL units (AVCC/HVCC format).
/// Returns `Some(nals)` only when length prefixes cleanly partition the entire slice.
fn try_split_length_prefixed_nals(data: &[u8]) -> Option<Vec<&[u8]>> {
    if data.len() < 5 {
        return None;
    }
    let mut nals = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return None;
        }
        let nal_len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if nal_len == 0 || pos + nal_len > data.len() {
            return None;
        }
        nals.push(&data[pos..pos + nal_len]);
        pos += nal_len;
    }
    if nals.is_empty() {
        None
    } else {
        Some(nals)
    }
}

/// Extract NAL units from an Annex-B bitstream, falling back to 4-byte length-prefixed framing
/// if no Annex-B start code is present.
pub fn extract_nals(data: &[u8]) -> Result<Vec<&[u8]>> {
    let nals = split_annex_b_nals(data);
    if !nals.is_empty() {
        return Ok(nals);
    }
    if let Some(lp) = try_split_length_prefixed_nals(data) {
        return Ok(lp);
    }
    Err(ClipError::Muxer(
        "video packet contains neither Annex-B start codes nor valid length-prefixed NAL units"
            .to_string(),
    ))
}

/// Extract the codec-specific NAL unit type from a raw NAL slice.
#[inline]
pub fn nal_unit_type(codec: VideoCodec, nal: &[u8]) -> Option<u8> {
    if nal.is_empty() {
        return None;
    }
    match codec {
        VideoCodec::H264 => Some(nal[0] & 0x1F),
        VideoCodec::Hevc => {
            if nal.len() < 2 {
                None
            } else {
                Some((nal[0] >> 1) & 0x3F)
            }
        }
        VideoCodec::Av1 => None,
    }
}

/// Returns `true` if the NAL unit is a parameter set or access unit delimiter that should
/// be excluded from `avc1`/`hvc1` `mdat` samples per ISO/IEC 14496-15.
#[inline]
pub fn is_non_vcl_header_nal(codec: VideoCodec, nal: &[u8]) -> bool {
    let Some(t) = nal_unit_type(codec, nal) else {
        return true;
    };
    match codec {
        VideoCodec::H264 => matches!(t, H264_NAL_SPS | H264_NAL_PPS | H264_NAL_AUD),
        VideoCodec::Hevc => matches!(t, HEVC_NAL_VPS | HEVC_NAL_SPS | HEVC_NAL_PPS | HEVC_NAL_AUD),
        VideoCodec::Av1 => false,
    }
}

/// Convert an Annex-B (or length-prefixed) video access unit into 4-byte big-endian
/// length-prefixed AVCC/HVCC sample bytes suitable for MP4 `mdat`.
///
/// Parameter-set NALs (SPS/PPS/VPS) and AUD NALs are stripped from `mdat` samples per
/// ISO/IEC 14496-15 `avc1`/`hvc1` rules (falling back to keeping non-AUD NALs if a
/// sample contains no other NALs).
pub fn convert_sample_to_length_prefixed(codec: VideoCodec, data: &[u8]) -> Result<Vec<u8>> {
    let nals = extract_nals(data)?;
    let mut out = Vec::with_capacity(data.len() + nals.len() * 4);
    let mut written = 0usize;

    for nal in &nals {
        if is_non_vcl_header_nal(codec, nal) {
            continue;
        }
        let len = u32::try_from(nal.len())
            .map_err(|_| ClipError::Muxer("NAL unit exceeds 4 GiB length prefix".to_string()))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
        written += 1;
    }

    if written == 0 {
        // Fallback: if a packet only contained non-VCL NALs, preserve non-empty NALs rather
        // than producing a zero-length invalid video sample.
        for nal in &nals {
            if nal.is_empty() {
                continue;
            }
            let len = u32::try_from(nal.len()).map_err(|_| {
                ClipError::Muxer("NAL unit exceeds 4 GiB length prefix".to_string())
            })?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(nal);
            written += 1;
        }
    }

    if written == 0 {
        return Err(ClipError::Muxer(
            "video sample contains no usable NAL units".to_string(),
        ));
    }

    Ok(out)
}

/// Collected H.264 parameter sets (or pre-built `avcC` record) for `avcC` generation.
#[derive(Debug, Default, Clone)]
pub struct H264ConfigCollector {
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub raw_avcc: Option<Vec<u8>>,
}

impl H264ConfigCollector {
    /// Collect SPS/PPS from an Annex-B stream (or raw `avcC` record if passed via `codec_config`).
    pub fn collect_codec_config(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let annex_b = split_annex_b_nals(bytes);
        if !annex_b.is_empty() {
            self.collect_nals(&annex_b);
            return;
        }
        // ISO/IEC 14496-15 AVCDecoderConfigurationRecord starts with configurationVersion == 1,
        // reserved bits 111111 in byte 4, reserved bits 111 in byte 5, and at least 7 bytes.
        if bytes.len() >= 7
            && bytes[0] == 1
            && (bytes[4] & 0xFC) == 0xFC
            && (bytes[5] & 0xE0) == 0xE0
        {
            self.raw_avcc = Some(bytes.to_vec());
            return;
        }
        if let Some(lp) = try_split_length_prefixed_nals(bytes) {
            self.collect_nals(&lp);
        }
    }

    /// Scan an encoded video packet payload for inline SPS/PPS NAL units.
    pub fn collect_from_packet(&mut self, bytes: &[u8]) {
        if let Ok(nals) = extract_nals(bytes) {
            self.collect_nals(&nals);
        }
    }

    fn collect_nals(&mut self, nals: &[&[u8]]) {
        for &nal in nals {
            match nal_unit_type(VideoCodec::H264, nal) {
                Some(H264_NAL_SPS) if !self.sps.iter().any(|s| s.as_slice() == nal) => {
                    self.sps.push(nal.to_vec());
                }
                Some(H264_NAL_PPS) if !self.pps.iter().any(|p| p.as_slice() == nal) => {
                    self.pps.push(nal.to_vec());
                }
                _ => {}
            }
        }
    }

    /// Build a standards-compliant ISO/IEC 14496-15 `avcC` box payload.
    pub fn build_avcc(&self) -> Result<Vec<u8>> {
        if let Some(ref raw) = self.raw_avcc {
            if self.sps.is_empty() || self.pps.is_empty() {
                return Ok(raw.clone());
            }
        }

        let first_sps = self.sps.first().ok_or_else(|| {
            ClipError::Muxer(
                "missing H.264 SPS NAL unit (not found in codec_config or keyframes)".to_string(),
            )
        })?;
        if first_sps.len() < 4 {
            return Err(ClipError::Muxer(format!(
                "H.264 SPS NAL is too short ({} bytes, need at least 4)",
                first_sps.len()
            )));
        }
        if self.pps.is_empty() {
            return Err(ClipError::Muxer(
                "missing H.264 PPS NAL unit (not found in codec_config or keyframes)".to_string(),
            ));
        }

        let profile_idc = first_sps[1];
        let profile_compat = first_sps[2];
        let level_idc = first_sps[3];

        let sps_count = self.sps.len().min(31);
        let pps_count = self.pps.len().min(255);

        let mut out = Vec::with_capacity(32 + first_sps.len());
        out.push(1); // configurationVersion
        out.push(profile_idc); // AVCProfileIndication
        out.push(profile_compat); // profile_compatibility
        out.push(level_idc); // AVCLevelIndication
        out.push(0xFF); // reserved(6)=111111 | lengthSizeMinusOne(2)=3 (4-byte NAL length)
        out.push(0xE0 | (sps_count as u8)); // reserved(3)=111 | numOfSequenceParameterSets

        for sps in self.sps.iter().take(sps_count) {
            let len = u16::try_from(sps.len())
                .map_err(|_| ClipError::Muxer("H.264 SPS exceeds 65535 bytes".to_string()))?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(sps);
        }

        out.push(pps_count as u8);
        for pps in self.pps.iter().take(pps_count) {
            let len = u16::try_from(pps.len())
                .map_err(|_| ClipError::Muxer("H.264 PPS exceeds 65535 bytes".to_string()))?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(pps);
        }

        // ISO/IEC 14496-15 Section 5.2.4.1.1 extended profile fields for High profiles.
        if matches!(profile_idc, 100 | 110 | 122 | 144) {
            let (chroma_format_idc, bit_depth_luma_minus8, bit_depth_chroma_minus8) =
                parse_h264_sps_chroma_info(first_sps);
            out.push(0xFC | (chroma_format_idc & 0x03));
            out.push(0xF8 | (bit_depth_luma_minus8 & 0x07));
            out.push(0xF8 | (bit_depth_chroma_minus8 & 0x07));
            out.push(0); // numOfSequenceParameterSetExt
        }

        Ok(out)
    }
}

/// Collected HEVC parameter sets (or pre-built `hvcC` record) for `hvcC` generation.
#[derive(Debug, Default, Clone)]
pub struct HevcConfigCollector {
    pub vps: Vec<Vec<u8>>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub raw_hvcc: Option<Vec<u8>>,
}

impl HevcConfigCollector {
    /// Collect VPS/SPS/PPS from Annex-B bytes (or accept a pre-built `hvcC` record).
    pub fn collect_codec_config(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let annex_b = split_annex_b_nals(bytes);
        if !annex_b.is_empty() {
            self.collect_nals(&annex_b);
            return;
        }
        // ISO/IEC 14496-15 HEVCDecoderConfigurationRecord starts with configurationVersion == 1
        // and has a 23-byte fixed header.
        if bytes.len() >= 23 && bytes[0] == 1 && (bytes[13] & 0xF0) == 0xF0 {
            self.raw_hvcc = Some(bytes.to_vec());
            return;
        }
        if let Some(lp) = try_split_length_prefixed_nals(bytes) {
            self.collect_nals(&lp);
        }
    }

    /// Scan an encoded HEVC packet payload for inline VPS/SPS/PPS NAL units.
    pub fn collect_from_packet(&mut self, bytes: &[u8]) {
        if let Ok(nals) = extract_nals(bytes) {
            self.collect_nals(&nals);
        }
    }

    fn collect_nals(&mut self, nals: &[&[u8]]) {
        for &nal in nals {
            match nal_unit_type(VideoCodec::Hevc, nal) {
                Some(HEVC_NAL_VPS) if !self.vps.iter().any(|v| v.as_slice() == nal) => {
                    self.vps.push(nal.to_vec());
                }
                Some(HEVC_NAL_SPS) if !self.sps.iter().any(|s| s.as_slice() == nal) => {
                    self.sps.push(nal.to_vec());
                }
                Some(HEVC_NAL_PPS) if !self.pps.iter().any(|p| p.as_slice() == nal) => {
                    self.pps.push(nal.to_vec());
                }
                _ => {}
            }
        }
    }

    /// Build a standards-compliant ISO/IEC 14496-15 `hvcC` box payload.
    pub fn build_hvcc(&self) -> Result<Vec<u8>> {
        if let Some(ref raw) = self.raw_hvcc {
            if self.sps.is_empty() || self.pps.is_empty() {
                return Ok(raw.clone());
            }
        }

        let first_sps = self.sps.first().ok_or_else(|| {
            ClipError::Muxer(
                "missing HEVC SPS NAL unit (not found in codec_config or keyframes)".to_string(),
            )
        })?;
        if self.pps.is_empty() {
            return Err(ClipError::Muxer(
                "missing HEVC PPS NAL unit (not found in codec_config or keyframes)".to_string(),
            ));
        }

        let info = parse_hevc_sps_info(first_sps);

        let mut arrays: Vec<(u8, &[Vec<u8>])> = Vec::with_capacity(3);
        if !self.vps.is_empty() {
            arrays.push((HEVC_NAL_VPS, &self.vps));
        }
        if !self.sps.is_empty() {
            arrays.push((HEVC_NAL_SPS, &self.sps));
        }
        if !self.pps.is_empty() {
            arrays.push((HEVC_NAL_PPS, &self.pps));
        }

        let mut out = Vec::with_capacity(64);
        out.push(1); // configurationVersion
        out.push(info.general_profile_byte);
        out.extend_from_slice(&info.general_profile_compatibility_flags);
        out.extend_from_slice(&info.general_constraint_indicator_flags);
        out.push(info.general_level_idc);
        out.extend_from_slice(&[0xF0, 0x00]); // reserved(4)=1111 | min_spatial_segmentation_idc(12)=0
        out.push(0xFC); // reserved(6)=111111 | parallelismType(2)=0
        out.push(0xFC | (info.chroma_format_idc & 0x03));
        out.push(0xF8 | (info.bit_depth_luma_minus8 & 0x07));
        out.push(0xF8 | (info.bit_depth_chroma_minus8 & 0x07));
        out.extend_from_slice(&[0x00, 0x00]); // avgFrameRate = 0 (unspecified)
        let temporal_flags = ((info.num_temporal_layers & 0x07) << 3)
            | ((u8::from(info.temporal_id_nested)) << 2)
            | 0x03; // lengthSizeMinusOne = 3 (4-byte NAL length)
        out.push(temporal_flags);
        out.push(arrays.len() as u8);

        for (nal_type, nals) in arrays {
            out.push(0x80 | (nal_type & 0x3F)); // array_completeness(1)=1 | reserved(1)=0 | NAL_unit_type(6)
            let count = u16::try_from(nals.len()).map_err(|_| {
                ClipError::Muxer("HEVC NAL array exceeds 65535 entries".to_string())
            })?;
            out.extend_from_slice(&count.to_be_bytes());
            for nal in nals {
                let len = u16::try_from(nal.len()).map_err(|_| {
                    ClipError::Muxer("HEVC parameter set NAL exceeds 65535 bytes".to_string())
                })?;
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(nal);
            }
        }

        Ok(out)
    }
}

/// Safely strip a 7-byte (or 9-byte CRC-protected) ADTS header from an AAC frame if present.
///
/// Validates both the 12-bit ADTS syncword (`0xFFF`), layer bits (`00`), and the 13-bit
/// `aac_frame_length` field against `data.len()` so raw AAC frames are never accidentally
/// truncated.
pub fn strip_adts_header(data: &[u8]) -> &[u8] {
    if data.len() < 7 {
        return data;
    }
    if data[0] != 0xFF || (data[1] & 0xF6) != 0xF0 {
        return data;
    }
    let protection_absent = (data[1] & 0x01) != 0;
    let header_len = if protection_absent { 7 } else { 9 };
    if data.len() <= header_len {
        return data;
    }
    let frame_len = ((usize::from(data[3] & 0x03)) << 11)
        | (usize::from(data[4]) << 3)
        | (usize::from(data[5] & 0xE0) >> 5);
    if frame_len == data.len() {
        &data[header_len..]
    } else {
        data
    }
}

/// Synthesize a standards-compliant ISO/IEC 14496-3 AAC-LC `AudioSpecificConfig`.
///
/// Produces the canonical 2-byte record for all standard MPEG-4 sampling frequencies
/// (e.g. `[0x11, 0x90]` for 48 kHz stereo, `[0x12, 0x10]` for 44.1 kHz stereo), or a
/// 5-byte explicit-rate record for custom sampling frequencies.
pub fn synthesize_aac_lc_asc(sample_rate: u32, channels: u16) -> Result<Vec<u8>> {
    let channel_cfg: u8 = match channels {
        1..=6 => channels as u8,
        8 => 7,
        _ => {
            return Err(ClipError::Muxer(format!(
                "unsupported AAC channel count {channels} (expected 1..=6 or 8)"
            )));
        }
    };

    const OBJECT_TYPE_AAC_LC: u8 = 2;

    if let Some(freq_idx) = aac_sampling_frequency_index(sample_rate) {
        let b0 = (OBJECT_TYPE_AAC_LC << 3) | ((freq_idx >> 1) & 0x07);
        let b1 = ((freq_idx & 0x01) << 7) | ((channel_cfg & 0x0F) << 3);
        Ok(vec![b0, b1])
    } else {
        if sample_rate == 0 || sample_rate > 0x00FF_FFFF {
            return Err(ClipError::Muxer(format!(
                "invalid AAC sample rate {sample_rate}"
            )));
        }
        // audioObjectType(5) | 0xF(4) | samplingFrequency(24) | channelConfiguration(4) | gas(3) = 40 bits (5 bytes)
        let mut bits: u64 = 0;
        bits |= u64::from(OBJECT_TYPE_AAC_LC) << 35;
        bits |= 0x0Fu64 << 31;
        bits |= u64::from(sample_rate) << 7;
        bits |= u64::from(channel_cfg) << 3;
        Ok(bits.to_be_bytes()[3..8].to_vec())
    }
}

fn aac_sampling_frequency_index(sample_rate: u32) -> Option<u8> {
    match sample_rate {
        96_000 => Some(0),
        88_200 => Some(1),
        64_000 => Some(2),
        48_000 => Some(3),
        44_100 => Some(4),
        32_000 => Some(5),
        24_000 => Some(6),
        22_050 => Some(7),
        16_000 => Some(8),
        12_000 => Some(9),
        11_025 => Some(10),
        8_000 => Some(11),
        7_350 => Some(12),
        _ => None,
    }
}

/// Build an ISO BMFF Opus `dOps` (`OpusSpecificBox`) payload (version 0).
///
/// Reuses a caller-supplied `dOps` payload directly, converts an Ogg `OpusHead` packet if
/// provided, or synthesizes a clean channel-mapping-family-0 `dOps` payload from
/// `sample_rate` and `channels`.
pub fn build_opus_dops(
    sample_rate: u32,
    channels: u16,
    existing_config: Option<&[u8]>,
) -> Result<Vec<u8>> {
    if let Some(cfg) = existing_config {
        if cfg.len() >= 19 && &cfg[0..8] == b"OpusHead" {
            // Convert little-endian OpusHead to big-endian dOps.
            let ch = cfg[9];
            let pre_skip = u16::from_le_bytes([cfg[10], cfg[11]]);
            let input_rate = u32::from_le_bytes([cfg[12], cfg[13], cfg[14], cfg[15]]);
            let output_gain = i16::from_le_bytes([cfg[16], cfg[17]]);
            let mapping_family = cfg[18];
            let mut out = Vec::with_capacity(11 + cfg.len().saturating_sub(19));
            out.push(0); // Version = 0
            out.push(ch);
            out.extend_from_slice(&pre_skip.to_be_bytes());
            out.extend_from_slice(&input_rate.to_be_bytes());
            out.extend_from_slice(&output_gain.to_be_bytes());
            out.push(mapping_family);
            if mapping_family != 0 && cfg.len() > 19 {
                out.extend_from_slice(&cfg[19..]);
            }
            return Ok(out);
        }
        if cfg.len() >= 11 && cfg[0] == 0 {
            return Ok(cfg.to_vec());
        }
    }

    if channels == 0 || channels > 2 {
        return Err(ClipError::Muxer(format!(
            "synthesizing Opus dOps without explicit channel mapping supports 1 or 2 channels, got {channels}"
        )));
    }

    let mut out = Vec::with_capacity(11);
    out.push(0); // Version = 0
    out.push(channels as u8); // OutputChannelCount
    out.extend_from_slice(&0u16.to_be_bytes()); // PreSkip
    out.extend_from_slice(&sample_rate.to_be_bytes()); // InputSampleRate
    out.extend_from_slice(&0i16.to_be_bytes()); // OutputGain
    out.push(0); // ChannelMappingFamily = 0 (mono / stereo)
    Ok(out)
}

/// Remove `00 00 03` RBSP emulation prevention bytes from a NAL payload slice.
fn remove_emulation_prevention_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zero_count = 0u8;
    for &b in data {
        if zero_count == 2 && b == 0x03 {
            zero_count = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zero_count = zero_count.saturating_add(1).min(2);
        } else {
            zero_count = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        if byte_idx >= self.data.len() {
            return None;
        }
        self.bit_pos += 1;
        Some((self.data[byte_idx] >> bit_idx) & 1)
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Some(val)
    }

    fn skip_bits(&mut self, count: usize) -> Option<()> {
        if self.bit_pos.checked_add(count)? > self.data.len() * 8 {
            return None;
        }
        self.bit_pos += count;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some(((1u32 << leading_zeros) - 1).saturating_add(suffix))
    }
}

/// Parse `(chroma_format_idc, bit_depth_luma_minus8, bit_depth_chroma_minus8)` from an
/// H.264 High-profile SPS NAL, defaulting to `(1, 0, 0)` (4:2:0 8-bit) on truncated/synthetic SPS.
fn parse_h264_sps_chroma_info(sps_nal: &[u8]) -> (u8, u8, u8) {
    if sps_nal.len() <= 4 {
        return (1, 0, 0);
    }
    let rbsp = remove_emulation_prevention_bytes(&sps_nal[1..]);
    let mut br = BitReader::new(&rbsp);
    let Some(profile_idc) = br.read_bits(8) else {
        return (1, 0, 0);
    };
    if br.skip_bits(16).is_none() || br.read_ue().is_none() {
        return (1, 0, 0);
    }
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let Some(chroma) = br.read_ue() else {
            return (1, 0, 0);
        };
        if chroma == 3 && br.read_bit().is_none() {
            return (3, 0, 0);
        }
        let luma = br.read_ue().unwrap_or(0);
        let chroma_bd = br.read_ue().unwrap_or(0);
        return (
            (chroma as u8).min(3),
            (luma as u8).min(7),
            (chroma_bd as u8).min(7),
        );
    }
    (1, 0, 0)
}

struct HevcSpsInfo {
    general_profile_byte: u8,
    general_profile_compatibility_flags: [u8; 4],
    general_constraint_indicator_flags: [u8; 6],
    general_level_idc: u8,
    chroma_format_idc: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    num_temporal_layers: u8,
    temporal_id_nested: bool,
}

impl Default for HevcSpsInfo {
    fn default() -> Self {
        Self {
            general_profile_byte: 1, // Main profile
            general_profile_compatibility_flags: [0x60, 0x00, 0x00, 0x00],
            general_constraint_indicator_flags: [0x90, 0x00, 0x00, 0x00, 0x00, 0x00],
            general_level_idc: 120, // Level 4.0
            chroma_format_idc: 1,   // 4:2:0
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            num_temporal_layers: 1,
            temporal_id_nested: true,
        }
    }
}

/// Extract `profile_tier_level` and chroma/bit-depth metadata from an HEVC SPS NAL unit.
fn parse_hevc_sps_info(sps_nal: &[u8]) -> HevcSpsInfo {
    let mut info = HevcSpsInfo::default();
    if sps_nal.len() <= 2 {
        return info;
    }
    let rbsp = remove_emulation_prevention_bytes(&sps_nal[2..]);
    let mut br = BitReader::new(&rbsp);

    let Some(_vps_id) = br.read_bits(4) else {
        return info;
    };
    let Some(max_sub_layers_minus1) = br.read_bits(3) else {
        return info;
    };
    let Some(temporal_id_nesting) = br.read_bit() else {
        return info;
    };
    info.num_temporal_layers = ((max_sub_layers_minus1 + 1) as u8).min(7);
    info.temporal_id_nested = temporal_id_nesting != 0;

    // profile_tier_level(1, max_sub_layers_minus1): 12 bytes for general profile/tier/level
    let Some(profile_byte) = br.read_bits(8) else {
        return info;
    };
    info.general_profile_byte = profile_byte as u8;

    for b in &mut info.general_profile_compatibility_flags {
        let Some(v) = br.read_bits(8) else {
            return info;
        };
        *b = v as u8;
    }
    for b in &mut info.general_constraint_indicator_flags {
        let Some(v) = br.read_bits(8) else {
            return info;
        };
        *b = v as u8;
    }
    let Some(level_idc) = br.read_bits(8) else {
        return info;
    };
    info.general_level_idc = level_idc as u8;

    // Sub-layer profile/level presence flags
    let sub_layers = max_sub_layers_minus1 as usize;
    let mut sub_profile_present = [false; 8];
    let mut sub_level_present = [false; 8];
    for i in 0..sub_layers.min(8) {
        let Some(p) = br.read_bit() else {
            return info;
        };
        let Some(l) = br.read_bit() else {
            return info;
        };
        sub_profile_present[i] = p != 0;
        sub_level_present[i] = l != 0;
    }
    if sub_layers > 0 {
        for _ in sub_layers..8 {
            if br.skip_bits(2).is_none() {
                return info;
            }
        }
    }
    for i in 0..sub_layers.min(8) {
        if sub_profile_present[i] && br.skip_bits(88).is_none() {
            return info;
        }
        if sub_level_present[i] && br.skip_bits(8).is_none() {
            return info;
        }
    }

    // sps_seq_parameter_set_id, chroma_format_idc
    if br.read_ue().is_none() {
        return info;
    }
    let Some(chroma) = br.read_ue() else {
        return info;
    };
    info.chroma_format_idc = (chroma as u8).min(3);
    if chroma == 3 && br.read_bit().is_none() {
        return info;
    }
    // pic_width_in_luma_samples, pic_height_in_luma_samples
    if br.read_ue().is_none() || br.read_ue().is_none() {
        return info;
    }
    // conformance_window_flag
    if let Some(conf_win) = br.read_bit() {
        if conf_win != 0 {
            for _ in 0..4 {
                if br.read_ue().is_none() {
                    return info;
                }
            }
        }
    } else {
        return info;
    }
    if let Some(bd_luma) = br.read_ue() {
        info.bit_depth_luma_minus8 = (bd_luma as u8).min(7);
    }
    if let Some(bd_chroma) = br.read_ue() {
        info.bit_depth_chroma_minus8 = (bd_chroma as u8).min(7);
    }

    info
}
