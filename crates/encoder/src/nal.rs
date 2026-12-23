//! Cross-platform Annex-B NAL unit utilities for H.264 (AVC) and H.265 (HEVC).
//!
//! Provides zero-copy Annex-B start-code scanning (3-byte `00 00 01` and 4-byte
//! `00 00 00 01`), parameter-set extraction (`SPS + PPS` for H.264, `VPS + SPS + PPS`
//! for HEVC), IDR keyframe detection, 4-byte start-code normalization, and streaming
//! Access Unit assembly for continuous pipe/MFT encoders.

use bytes::{BufMut, Bytes, BytesMut};
use cliprs_common::VideoCodec;

/// Canonical 4-byte Annex-B NAL start code prefix.
pub const ANNEX_B_START_CODE_4: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// H.264 NAL unit types relevant to packet framing and keyframe detection.
pub mod h264 {
    /// Coded slice of a non-IDR picture.
    pub const NAL_SLICE: u8 = 1;
    /// Coded slice data partition A.
    pub const NAL_DPA: u8 = 2;
    /// Coded slice data partition B.
    pub const NAL_DPB: u8 = 3;
    /// Coded slice data partition C.
    pub const NAL_DPC: u8 = 4;
    /// Coded slice of an IDR picture.
    pub const NAL_IDR_SLICE: u8 = 5;
    /// Supplemental enhancement information (SEI).
    pub const NAL_SEI: u8 = 6;
    /// Sequence Parameter Set (SPS).
    pub const NAL_SPS: u8 = 7;
    /// Picture Parameter Set (PPS).
    pub const NAL_PPS: u8 = 8;
    /// Access Unit Delimiter (AUD).
    pub const NAL_AUD: u8 = 9;
    /// End of sequence.
    pub const NAL_END_SEQ: u8 = 10;
    /// End of stream.
    pub const NAL_END_STREAM: u8 = 11;
    /// Filler data.
    pub const NAL_FILLER: u8 = 12;

    /// Extract the 5-bit H.264 NAL unit type from the first header byte.
    #[inline]
    pub const fn nal_type(first_byte: u8) -> u8 {
        first_byte & 0x1F
    }
}

/// HEVC (H.265) NAL unit types relevant to packet framing and keyframe detection.
pub mod hevc {
    /// Coded slice segment of a non-TSA, non-STSA trailing picture.
    pub const NAL_TRAIL_N: u8 = 0;
    pub const NAL_TRAIL_R: u8 = 1;
    /// IDR picture with RADL pictures (`IDR_W_RADL`).
    pub const NAL_IDR_W_RADL: u8 = 19;
    /// IDR picture without leading pictures (`IDR_N_LP`).
    pub const NAL_IDR_N_LP: u8 = 20;
    /// Clean Random Access picture (`CRA_NUT`).
    pub const NAL_CRA_NUT: u8 = 21;
    /// Video Parameter Set (VPS).
    pub const NAL_VPS: u8 = 32;
    /// Sequence Parameter Set (SPS).
    pub const NAL_SPS: u8 = 33;
    /// Picture Parameter Set (PPS).
    pub const NAL_PPS: u8 = 34;
    /// Access Unit Delimiter (AUD).
    pub const NAL_AUD: u8 = 35;
    /// Prefix SEI.
    pub const NAL_PREFIX_SEI: u8 = 39;
    /// Suffix SEI.
    pub const NAL_SUFFIX_SEI: u8 = 40;

    /// Extract the 6-bit HEVC NAL unit type from the first header byte (`(b >> 1) & 0x3F`).
    #[inline]
    pub const fn nal_type(first_byte: u8) -> u8 {
        (first_byte >> 1) & 0x3F
    }
}

/// A single NAL unit parsed out of an Annex-B byte slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnnexBNal<'a> {
    /// Byte offset in the source buffer where this NAL's start code begins.
    pub start_code_offset: usize,
    /// Length of the start code (`3` for `00 00 01` or `4` for `00 00 00 01`).
    pub start_code_len: usize,
    /// Byte offset in the source buffer where the NAL unit payload (header byte) begins.
    pub payload_offset: usize,
    /// Raw NAL unit bytes excluding the start code and including the NAL header.
    pub data: &'a [u8],
}

impl<'a> AnnexBNal<'a> {
    /// Returns the 5-bit H.264 NAL unit type if the NAL is non-empty.
    #[inline]
    pub fn h264_nal_type(&self) -> Option<u8> {
        self.data.first().copied().map(h264::nal_type)
    }

    /// Returns the 6-bit HEVC NAL unit type if the NAL has at least a 2-byte HEVC header.
    #[inline]
    pub fn hevc_nal_type(&self) -> Option<u8> {
        if self.data.len() < 2 {
            return None;
        }
        Some(hevc::nal_type(self.data[0]))
    }

    /// Returns `true` if this NAL is a codec parameter set (H.264 SPS/PPS; HEVC VPS/SPS/PPS).
    #[inline]
    pub fn is_parameter_set(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => {
                matches!(self.h264_nal_type(), Some(h264::NAL_SPS | h264::NAL_PPS))
            }
            VideoCodec::Hevc => matches!(
                self.hevc_nal_type(),
                Some(hevc::NAL_VPS | hevc::NAL_SPS | hevc::NAL_PPS)
            ),
            VideoCodec::Av1 => false,
        }
    }

    /// Returns `true` if this NAL is an Instantaneous Decoder Refresh (IDR) slice.
    #[inline]
    pub fn is_idr(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => matches!(self.h264_nal_type(), Some(h264::NAL_IDR_SLICE)),
            VideoCodec::Hevc => matches!(
                self.hevc_nal_type(),
                Some(hevc::NAL_IDR_W_RADL | hevc::NAL_IDR_N_LP)
            ),
            VideoCodec::Av1 => false,
        }
    }

    /// Returns `true` if this NAL is a Video Coding Layer (VCL) slice NAL.
    #[inline]
    pub fn is_vcl(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => matches!(
                self.h264_nal_type(),
                Some(h264::NAL_SLICE..=h264::NAL_IDR_SLICE)
            ),
            VideoCodec::Hevc => matches!(self.hevc_nal_type(), Some(0..=31)),
            VideoCodec::Av1 => false,
        }
    }

    /// Returns `true` if this NAL is an Access Unit Delimiter (AUD).
    #[inline]
    pub fn is_aud(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => matches!(self.h264_nal_type(), Some(h264::NAL_AUD)),
            VideoCodec::Hevc => matches!(self.hevc_nal_type(), Some(hevc::NAL_AUD)),
            VideoCodec::Av1 => false,
        }
    }

    /// Returns `true` if this VCL NAL begins the first slice of a new coded picture.
    ///
    /// - H.264: `first_mb_in_slice == 0` (`ue(0)` starts with MSB `1` at `data[1]`).
    /// - HEVC: `first_slice_segment_in_pic_flag == 1` (MSB `1` at `data[2]`).
    #[inline]
    pub fn is_first_slice_of_picture(&self, codec: VideoCodec) -> bool {
        if !self.is_vcl(codec) {
            return false;
        }
        match codec {
            VideoCodec::H264 => self.data.get(1).is_some_and(|b| (b & 0x80) != 0),
            VideoCodec::Hevc => self.data.get(2).is_some_and(|b| (b & 0x80) != 0),
            VideoCodec::Av1 => false,
        }
    }

    /// Returns `true` if this non-VCL NAL typically precedes the primary coded picture in an AU.
    #[inline]
    pub fn is_au_prefix_non_vcl(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => matches!(
                self.h264_nal_type(),
                Some(h264::NAL_AUD | h264::NAL_SPS | h264::NAL_PPS | h264::NAL_SEI)
            ),
            VideoCodec::Hevc => matches!(
                self.hevc_nal_type(),
                Some(
                    hevc::NAL_AUD
                        | hevc::NAL_VPS
                        | hevc::NAL_SPS
                        | hevc::NAL_PPS
                        | hevc::NAL_PREFIX_SEI
                )
            ),
            VideoCodec::Av1 => false,
        }
    }
}

/// Find the next Annex-B start code (`00 00 00 01` or `00 00 01`) starting at or after `from`.
///
/// Returns `Some((start_code_offset, start_code_len))` where `start_code_len` is `3` or `4`.
pub fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    if from + 3 > data.len() {
        return None;
    }

    let len = data.len();
    let mut i = from;
    while i + 3 <= len {
        if data[i] == 0x00 && data[i + 1] == 0x00 {
            if data[i + 2] == 0x01 {
                return Some((i, 3));
            }
            if i + 4 <= len && data[i + 2] == 0x00 && data[i + 3] == 0x01 {
                return Some((i, 4));
            }
        }
        i += 1;
    }

    None
}

/// Iterator over Annex-B NAL units in a byte slice.
#[derive(Debug, Clone)]
pub struct AnnexBNalIter<'a> {
    data: &'a [u8],
    next_start: Option<(usize, usize)>,
}

impl<'a> Iterator for AnnexBNalIter<'a> {
    type Item = AnnexBNal<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (sc_offset, sc_len) = self.next_start?;
            let payload_offset = sc_offset + sc_len;
            let following = find_start_code(self.data, payload_offset);
            self.next_start = following;

            let payload_end = match following {
                Some((next_sc_offset, _)) => next_sc_offset,
                None => self.data.len(),
            };

            let payload = &self.data[payload_offset..payload_end];
            if !payload.is_empty() {
                return Some(AnnexBNal {
                    start_code_offset: sc_offset,
                    start_code_len: sc_len,
                    payload_offset,
                    data: payload,
                });
            }
        }
    }
}

/// Parse an Annex-B H.264 or HEVC byte stream into an iterator of [`AnnexBNal`] slices.
pub fn iter_annex_b_nals(data: &[u8]) -> AnnexBNalIter<'_> {
    AnnexBNalIter {
        data,
        next_start: find_start_code(data, 0),
    }
}

/// Extract canonical 4-byte Annex-B parameter sets from `data`.
///
/// - For [`VideoCodec::H264`]: returns `Some(SPS + PPS)` once at least one SPS (type 7) and
///   one PPS (type 8) are present in `data`, ordered with all SPS NALs before PPS NALs.
/// - For [`VideoCodec::Hevc`]: returns `Some(VPS + SPS + PPS)` once at least one VPS (type 32),
///   SPS (type 33), and PPS (type 34) are present, ordered VPS -> SPS -> PPS.
pub fn extract_parameter_sets(codec: VideoCodec, data: &[u8]) -> Option<Bytes> {
    match codec {
        VideoCodec::H264 => {
            let mut sps_list: Vec<&[u8]> = Vec::new();
            let mut pps_list: Vec<&[u8]> = Vec::new();

            for nal in iter_annex_b_nals(data) {
                match nal.h264_nal_type() {
                    Some(h264::NAL_SPS) => sps_list.push(nal.data),
                    Some(h264::NAL_PPS) => pps_list.push(nal.data),
                    _ => {}
                }
            }

            if sps_list.is_empty() || pps_list.is_empty() {
                return None;
            }

            let cap: usize = sps_list
                .iter()
                .chain(pps_list.iter())
                .map(|n| 4 + n.len())
                .sum();
            let mut out = BytesMut::with_capacity(cap);
            for nal in sps_list.into_iter().chain(pps_list) {
                out.put_slice(&ANNEX_B_START_CODE_4);
                out.put_slice(nal);
            }
            Some(out.freeze())
        }
        VideoCodec::Hevc => {
            let mut vps_list: Vec<&[u8]> = Vec::new();
            let mut sps_list: Vec<&[u8]> = Vec::new();
            let mut pps_list: Vec<&[u8]> = Vec::new();

            for nal in iter_annex_b_nals(data) {
                match nal.hevc_nal_type() {
                    Some(hevc::NAL_VPS) => vps_list.push(nal.data),
                    Some(hevc::NAL_SPS) => sps_list.push(nal.data),
                    Some(hevc::NAL_PPS) => pps_list.push(nal.data),
                    _ => {}
                }
            }

            if vps_list.is_empty() || sps_list.is_empty() || pps_list.is_empty() {
                return None;
            }

            let cap: usize = vps_list
                .iter()
                .chain(sps_list.iter())
                .chain(pps_list.iter())
                .map(|n| 4 + n.len())
                .sum();
            let mut out = BytesMut::with_capacity(cap);
            for nal in vps_list.into_iter().chain(sps_list).chain(pps_list) {
                out.put_slice(&ANNEX_B_START_CODE_4);
                out.put_slice(nal);
            }
            Some(out.freeze())
        }
        VideoCodec::Av1 => None,
    }
}

/// Returns `true` if `data` contains a keyframe unit for `codec`.
///
/// - H.264: NAL unit type 5 (`IDR`).
/// - HEVC: NAL unit type 19 (`IDR_W_RADL`) or 20 (`IDR_N_LP`).
/// - AV1: contains an `OBU_SEQUENCE_HEADER` (type 1) or a key-frame header.
pub fn contains_keyframe(codec: VideoCodec, data: &[u8]) -> bool {
    if codec == VideoCodec::Av1 {
        return av1_obu_contains_keyframe(data);
    }
    iter_annex_b_nals(data).any(|nal| nal.is_idr(codec))
}

fn av1_obu_contains_keyframe(data: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < data.len() {
        let hdr = data[pos];
        pos += 1;
        let obu_type = (hdr >> 3) & 0x0F;
        let has_extension = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        if has_extension {
            if pos >= data.len() {
                break;
            }
            pos += 1;
        }
        let obu_size = if has_size {
            let mut val: usize = 0;
            let mut shift = 0u32;
            let mut found_end = false;
            while pos < data.len() && shift <= 28 {
                let b = data[pos];
                pos += 1;
                val |= usize::from(b & 0x7F) << shift;
                if (b & 0x80) == 0 {
                    found_end = true;
                    break;
                }
                shift += 7;
            }
            if !found_end {
                break;
            }
            val
        } else {
            data.len().saturating_sub(pos)
        };
        if obu_type == 1 {
            // OBU_SEQUENCE_HEADER precedes random-access keyframes in AV1 streams.
            return true;
        }
        if matches!(obu_type, 3 | 6) && pos < data.len() {
            // OBU_FRAME_HEADER (3) or OBU_FRAME (6): bit 7 = show_existing_frame (0),
            // bits 6..5 = frame_type (0 == KEY_FRAME).
            let b = data[pos];
            if (b & 0xE0) == 0x00 {
                return true;
            }
        }
        let Some(next) = pos.checked_add(obu_size) else {
            break;
        };
        pos = next;
    }
    false
}

/// Normalize an Annex-B bitstream so every NAL unit is prefixed with a 4-byte
/// `0x00 0x00 0x00 0x01` start code.
pub fn normalize_to_4byte_annex_b(data: &[u8]) -> Bytes {
    let mut nals = iter_annex_b_nals(data).peekable();
    let Some(first) = nals.peek().copied() else {
        return Bytes::copy_from_slice(data);
    };

    // Fast path: already starts at byte 0 with 4-byte start codes on every NAL.
    let already_canonical =
        first.start_code_offset == 0 && iter_annex_b_nals(data).all(|nal| nal.start_code_len == 4);
    if already_canonical {
        return Bytes::copy_from_slice(data);
    }

    let mut out = BytesMut::with_capacity(data.len() + 16);
    for nal in nals {
        out.put_slice(&ANNEX_B_START_CODE_4);
        out.put_slice(nal.data);
    }
    out.freeze()
}

/// Stateful parameter-set cache that accumulates SPS/PPS (H.264) or VPS/SPS/PPS (HEVC)
/// across incoming Annex-B NAL units and exposes the canonical `codec_config` record.
#[derive(Debug, Clone)]
pub struct ParameterSetCache {
    codec: VideoCodec,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    cached: Option<Bytes>,
}

impl ParameterSetCache {
    /// Create a new empty cache for the given codec.
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            vps: None,
            sps: None,
            pps: None,
            cached: None,
        }
    }

    /// Inspect an Annex-B packet and update cached parameter sets if any are present.
    /// Returns the latest complete canonical `codec_config` (if complete).
    pub fn ingest(&mut self, annex_b_data: &[u8]) -> Option<Bytes> {
        let mut changed = false;

        for nal in iter_annex_b_nals(annex_b_data) {
            match self.codec {
                VideoCodec::H264 => match nal.h264_nal_type() {
                    Some(h264::NAL_SPS) if self.sps.as_deref() != Some(nal.data) => {
                        self.sps = Some(nal.data.to_vec());
                        changed = true;
                    }
                    Some(h264::NAL_PPS) if self.pps.as_deref() != Some(nal.data) => {
                        self.pps = Some(nal.data.to_vec());
                        changed = true;
                    }
                    _ => {}
                },
                VideoCodec::Hevc => match nal.hevc_nal_type() {
                    Some(hevc::NAL_VPS) if self.vps.as_deref() != Some(nal.data) => {
                        self.vps = Some(nal.data.to_vec());
                        changed = true;
                    }
                    Some(hevc::NAL_SPS) if self.sps.as_deref() != Some(nal.data) => {
                        self.sps = Some(nal.data.to_vec());
                        changed = true;
                    }
                    Some(hevc::NAL_PPS) if self.pps.as_deref() != Some(nal.data) => {
                        self.pps = Some(nal.data.to_vec());
                        changed = true;
                    }
                    _ => {}
                },
                VideoCodec::Av1 => {}
            }
        }

        if changed {
            self.rebuild_cached();
        }

        self.cached.clone()
    }

    /// Return the cached canonical 4-byte Annex-B parameter sets if complete.
    pub fn codec_config(&self) -> Option<Bytes> {
        self.cached.clone()
    }

    fn rebuild_cached(&mut self) {
        match self.codec {
            VideoCodec::H264 => {
                if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                    let mut out = BytesMut::with_capacity(8 + sps.len() + pps.len());
                    out.put_slice(&ANNEX_B_START_CODE_4);
                    out.put_slice(sps);
                    out.put_slice(&ANNEX_B_START_CODE_4);
                    out.put_slice(pps);
                    self.cached = Some(out.freeze());
                }
            }
            VideoCodec::Hevc => {
                if let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) {
                    let mut out = BytesMut::with_capacity(12 + vps.len() + sps.len() + pps.len());
                    out.put_slice(&ANNEX_B_START_CODE_4);
                    out.put_slice(vps);
                    out.put_slice(&ANNEX_B_START_CODE_4);
                    out.put_slice(sps);
                    out.put_slice(&ANNEX_B_START_CODE_4);
                    out.put_slice(pps);
                    self.cached = Some(out.freeze());
                }
            }
            VideoCodec::Av1 => {}
        }
    }
}

/// Incremental Annex-B Access Unit assembler.
///
/// Accepts arbitrarily chunked bytes from a live Annex-B stream (such as an FFmpeg pipe)
/// and yields complete frame-level Access Units formatted with 4-byte `00 00 00 01` start codes.
#[derive(Debug)]
pub struct AnnexBAuAssembler {
    codec: VideoCodec,
    raw_buf: Vec<u8>,
    current_au: BytesMut,
    current_au_has_vcl: bool,
}

impl AnnexBAuAssembler {
    /// Create a new streaming Access Unit assembler for `codec`.
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            raw_buf: Vec::with_capacity(64 * 1024),
            current_au: BytesMut::with_capacity(64 * 1024),
            current_au_has_vcl: false,
        }
    }

    /// Feed a chunk of raw Annex-B bytes and return any completed Access Units.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        if chunk.is_empty() {
            return Vec::new();
        }
        self.raw_buf.extend_from_slice(chunk);

        let mut completed = Vec::new();
        let mut consumed = 0usize;

        while let Some((first_sc, first_len)) = find_start_code(&self.raw_buf, consumed) {
            let payload_start = first_sc + first_len;
            // We need the *next* start code to know the current NAL unit has ended.
            let Some((next_sc, _next_len)) = find_start_code(&self.raw_buf, payload_start) else {
                // Keep from `first_sc` onward for the next chunk.
                consumed = first_sc;
                break;
            };

            let payload = &self.raw_buf[payload_start..next_sc];
            if !payload.is_empty() {
                if let Some(au) = ingest_complete_nal(
                    self.codec,
                    &mut self.current_au,
                    &mut self.current_au_has_vcl,
                    payload,
                ) {
                    completed.push(au);
                }
            }
            consumed = next_sc;
        }

        if consumed > 0 {
            self.raw_buf.drain(..consumed);
        } else if self.raw_buf.len() > 3 && find_start_code(&self.raw_buf, 0).is_none() {
            // Discard leading garbage before the very first start code, keeping last 3 bytes
            // in case a start code straddles the chunk boundary.
            let keep_from = self.raw_buf.len() - 3;
            self.raw_buf.drain(..keep_from);
        }

        completed
    }

    /// Flush the final buffered NAL unit and Access Unit on stream EOF.
    pub fn finish(&mut self) -> Vec<Bytes> {
        let mut completed = Vec::new();

        if let Some((sc_off, sc_len)) = find_start_code(&self.raw_buf, 0) {
            let remaining = self.raw_buf[sc_off..].to_vec();
            self.raw_buf.clear();

            // Iterate any remaining complete NALs (usually the single final NAL).
            let mut offset = sc_len;
            let mut cur_start = sc_len;
            while let Some((next_sc, next_len)) = find_start_code(&remaining, offset) {
                let payload = &remaining[cur_start..next_sc];
                if !payload.is_empty() {
                    if let Some(au) = ingest_complete_nal(
                        self.codec,
                        &mut self.current_au,
                        &mut self.current_au_has_vcl,
                        payload,
                    ) {
                        completed.push(au);
                    }
                }
                cur_start = next_sc + next_len;
                offset = cur_start;
            }
            let last_payload = &remaining[cur_start..];
            if !last_payload.is_empty() {
                if let Some(au) = ingest_complete_nal(
                    self.codec,
                    &mut self.current_au,
                    &mut self.current_au_has_vcl,
                    last_payload,
                ) {
                    completed.push(au);
                }
            }
        } else {
            self.raw_buf.clear();
        }

        if self.current_au_has_vcl && !self.current_au.is_empty() {
            completed.push(self.current_au.split().freeze());
            self.current_au_has_vcl = false;
        } else {
            self.current_au.clear();
            self.current_au_has_vcl = false;
        }

        completed
    }
}

fn ingest_complete_nal(
    codec: VideoCodec,
    current_au: &mut BytesMut,
    current_au_has_vcl: &mut bool,
    payload: &[u8],
) -> Option<Bytes> {
    let nal = AnnexBNal {
        start_code_offset: 0,
        start_code_len: 4,
        payload_offset: 4,
        data: payload,
    };

    let starts_new_au = *current_au_has_vcl
        && (nal.is_au_prefix_non_vcl(codec) || nal.is_first_slice_of_picture(codec));

    let emitted = if starts_new_au && !current_au.is_empty() {
        *current_au_has_vcl = false;
        Some(current_au.split().freeze())
    } else {
        None
    };

    current_au.put_slice(&ANNEX_B_START_CODE_4);
    current_au.put_slice(payload);
    if nal.is_vcl(codec) {
        *current_au_has_vcl = true;
    }

    emitted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_h264_3byte_and_4byte_start_codes() {
        // 4-byte SPS, 3-byte PPS, 4-byte IDR slice, 3-byte non-IDR slice
        let stream: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1E, // SPS (type 7)
            0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80, // PPS (type 8)
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x80, // IDR (type 5)
            0x00, 0x00, 0x01, 0x41, 0x9A, 0x22, // Non-IDR (type 1)
        ];

        let nals: Vec<AnnexBNal<'_>> = iter_annex_b_nals(&stream).collect();
        assert_eq!(nals.len(), 4);

        assert_eq!(nals[0].start_code_len, 4);
        assert_eq!(nals[0].h264_nal_type(), Some(h264::NAL_SPS));
        assert_eq!(nals[0].data, &[0x67, 0x42, 0xC0, 0x1E]);

        assert_eq!(nals[1].start_code_len, 3);
        assert_eq!(nals[1].h264_nal_type(), Some(h264::NAL_PPS));
        assert_eq!(nals[1].data, &[0x68, 0xCE, 0x3C, 0x80]);

        assert_eq!(nals[2].start_code_len, 4);
        assert_eq!(nals[2].h264_nal_type(), Some(h264::NAL_IDR_SLICE));
        assert!(nals[2].is_idr(VideoCodec::H264));

        assert_eq!(nals[3].start_code_len, 3);
        assert_eq!(nals[3].h264_nal_type(), Some(h264::NAL_SLICE));
        assert!(!nals[3].is_idr(VideoCodec::H264));
    }

    #[test]
    fn extracts_h264_parameter_sets_and_detects_keyframe() {
        let keyframe_pkt: Vec<u8> = vec![
            0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, // PPS first (3-byte)
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, // SPS second (4-byte)
            0x00, 0x00, 0x01, 0x65, 0x88, 0x80, // IDR
        ];

        assert!(contains_keyframe(VideoCodec::H264, &keyframe_pkt));

        // Canonical output orders SPS before PPS with 4-byte start codes.
        let params = extract_parameter_sets(VideoCodec::H264, &keyframe_pkt)
            .expect("must extract H.264 SPS+PPS");
        assert_eq!(
            &params[..],
            &[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, // SPS
                0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, // PPS
            ]
        );

        // Non-IDR packet with no parameter sets.
        let p_frame = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x01];
        assert!(!contains_keyframe(VideoCodec::H264, &p_frame));
        assert!(extract_parameter_sets(VideoCodec::H264, &p_frame).is_none());

        // Only SPS without PPS returns None.
        let sps_only = [0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28];
        assert!(extract_parameter_sets(VideoCodec::H264, &sps_only).is_none());
    }

    #[test]
    fn extracts_hevc_vps_sps_pps_and_detects_idr_types() {
        // HEVC NAL header byte 0 = (nal_type << 1):
        // VPS (32) -> 0x40, 0x01
        // SPS (33) -> 0x42, 0x01
        // PPS (34) -> 0x44, 0x01
        // IDR_W_RADL (19) -> 0x26, 0x01
        // IDR_N_LP (20) -> 0x28, 0x01
        // TRAIL_R (1) -> 0x02, 0x01
        let hevc_keyframe: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, // VPS (32)
            0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x60, // SPS (33)
            0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x73, // PPS (34)
            0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, 0x08, // IDR_W_RADL (19)
        ];

        assert!(contains_keyframe(VideoCodec::Hevc, &hevc_keyframe));
        let params = extract_parameter_sets(VideoCodec::Hevc, &hevc_keyframe)
            .expect("must extract HEVC VPS+SPS+PPS");
        assert_eq!(
            &params[..],
            &[
                0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, // VPS
                0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x60, // SPS
                0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x73, // PPS
            ]
        );

        // IDR_N_LP (type 20) is also a keyframe.
        let idr_n_lp = [0x00, 0x00, 0x00, 0x01, 0x28, 0x01, 0xAF];
        assert!(contains_keyframe(VideoCodec::Hevc, &idr_n_lp));

        // TRAIL_R (type 1) is NOT a keyframe.
        let trail_r = [0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xD0];
        assert!(!contains_keyframe(VideoCodec::Hevc, &trail_r));

        // Missing VPS returns None.
        let missing_vps = [
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1,
        ];
        assert!(extract_parameter_sets(VideoCodec::Hevc, &missing_vps).is_none());
    }

    #[test]
    fn normalizes_mixed_start_codes_to_4byte_annex_b() {
        let mixed = [
            0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x00, 0x00, 0x00, 0x01,
            0x65, 0x88,
        ];
        let normalized = normalize_to_4byte_annex_b(&mixed);
        assert_eq!(
            &normalized[..],
            &[
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x00, 0x00,
                0x00, 0x01, 0x65, 0x88,
            ]
        );
    }

    #[test]
    fn parameter_set_cache_accumulates_across_packets() {
        let mut cache = ParameterSetCache::new(VideoCodec::H264);
        assert!(cache
            .ingest(&[0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1E])
            .is_none());
        let cfg = cache
            .ingest(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80])
            .expect("complete once PPS arrives");
        assert_eq!(cache.codec_config(), Some(cfg));
    }

    #[test]
    fn streaming_au_assembler_splits_multi_frame_and_multi_slice_stream() {
        // Frame 0: SPS + PPS + IDR slice 0 (first_mb=0 => MSB 1: 0x88) + IDR slice 1 (first_mb>0 => MSB 0: 0x20)
        // Frame 1: P slice (first_mb=0 => MSB 1: 0x9A)
        // Frame 2: SPS + PPS + IDR slice (first_mb=0 => MSB 1: 0x88)
        let stream: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1E, // SPS
            0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, // PPS (3-byte)
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x01, // IDR slice 0
            0x00, 0x00, 0x00, 0x01, 0x65, 0x20, 0x02, // IDR slice 1 (same AU)
            0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x03, // Frame 1 P-slice
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x1E, // Frame 2 SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, // Frame 2 PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x04, // Frame 2 IDR
        ];

        // Feed in tiny 5-byte chunks to exercise boundary straddling.
        let mut assembler = AnnexBAuAssembler::new(VideoCodec::H264);
        let mut aus = Vec::new();
        for chunk in stream.chunks(5) {
            aus.extend(assembler.push(chunk));
        }
        aus.extend(assembler.finish());

        assert_eq!(aus.len(), 3);
        assert!(contains_keyframe(VideoCodec::H264, &aus[0]));
        assert_eq!(iter_annex_b_nals(&aus[0]).count(), 4); // SPS, PPS, slice0, slice1
        assert!(!contains_keyframe(VideoCodec::H264, &aus[1]));
        assert_eq!(iter_annex_b_nals(&aus[1]).count(), 1); // P-slice
        assert!(contains_keyframe(VideoCodec::H264, &aus[2]));
        assert_eq!(iter_annex_b_nals(&aus[2]).count(), 3); // SPS, PPS, IDR
    }
}
