//! In-process HEVC fallback for Windows installations without a Media Foundation decoder.
//! Reuse Cliprs' MP4 sample index and feed one access unit at a time in decode order.
use crate::{
    demux::{parse_mp4_reader, DemuxedMp4},
    playback::{compute_preview_dimensions, TimedPreviewFrame},
    thumbnail::PreviewFrame,
    trim::convert_length_prefixed_to_annex_b,
};
use cliprs_common::{ClipError, Result, VideoCodec};
use rusty_h265::{Decoder, Frame};
use std::{fs::File, io::BufReader, path::Path};

pub(crate) struct HevcPreview {
    decoder: Decoder,
    mp4: DemuxedMp4,
    reader: BufReader<File>,
    index: usize,
    drained: bool,
    pub dimensions: (u32, u32),
    pub start_secs: f64,
    pub fps: f64,
    next_us: f64,
}

fn decode_error(e: rusty_h265::Error) -> ClipError {
    ClipError::Editor(format!("HEVC decode failed: {e}"))
}

// ISO/IEC 14496-15 hvcC. Parameter sets may occur only in the MP4 header.
fn configure(decoder: &mut Decoder, config: &[u8]) -> Result<()> {
    let truncated = || ClipError::Editor("Invalid HEVC decoder configuration".into());
    let mut data = config.get(23..).ok_or_else(truncated)?;
    for _ in 0..config[22] {
        let (header, tail) = data.split_at_checked(3).ok_or_else(truncated)?;
        data = tail;
        for _ in 0..u16::from_be_bytes([header[1], header[2]]) {
            let (length, tail) = data.split_at_checked(2).ok_or_else(truncated)?;
            let len = usize::from(u16::from_be_bytes([length[0], length[1]]));
            let (nal, tail) = tail.split_at_checked(len).ok_or_else(truncated)?;
            if len < 2 {
                return Err(truncated());
            }
            if matches!(nal[0] >> 1 & 63, 32..=34) {
                decoder.push_nal(nal, None).map_err(decode_error)?;
            }
            data = tail;
        }
    }
    Ok(())
}

impl HevcPreview {
    pub fn open(path: &Path, start_secs: f64, max_width: u32, fps: f64) -> Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let mp4 = parse_mp4_reader(&mut reader, size, path.to_owned())?;
        let video = &mp4.video;
        if video.codec != VideoCodec::Hevc || video.samples.is_empty() {
            return Err(ClipError::Editor("Expected a non-empty HEVC track".into()));
        }
        let dimensions = compute_preview_dimensions(video.width, video.height, max_width)?;
        if u64::from(dimensions.0) * u64::from(dimensions.1) > 4096 * 2304 {
            return Err(ClipError::Editor("HEVC preview exceeds 4K".into()));
        }
        let mut decoder = Decoder::new();
        decoder.max_luma_samples = 4096 * 2304;
        configure(&mut decoder, &video.codec_config)?;
        let next_us = start_secs * 1_000_000.0;
        let index = video
            .keyframe_indices
            .iter()
            .rev()
            .copied()
            .find(|&i| video.samples[i].pts_us <= next_us as i64)
            .unwrap_or(0);
        Ok(Self {
            decoder,
            mp4,
            reader,
            index,
            drained: false,
            dimensions,
            start_secs,
            fps,
            next_us,
        })
    }

    pub fn next_frame(&mut self) -> Result<Option<TimedPreviewFrame>> {
        self.next_frame_inner(None)
    }

    pub fn next_frame_at_or_after(
        &mut self,
        min_timestamp_secs: f64,
    ) -> Result<Option<TimedPreviewFrame>> {
        self.next_frame_inner(Some(min_timestamp_secs))
    }

    fn next_frame_inner(
        &mut self,
        min_timestamp_secs: Option<f64>,
    ) -> Result<Option<TimedPreviewFrame>> {
        if let Some(min_secs) = min_timestamp_secs {
            let min_us = (min_secs * 1_000_000.0).max(0.0);
            if min_us > self.next_us {
                self.next_us = min_us;
            }
        }
        let mut last_pre_start: Option<(Frame, i64)> = None;
        loop {
            match self.decoder.next_frame() {
                Ok(frame) => {
                    let pts = frame
                        .pts
                        .ok_or_else(|| ClipError::Editor("Missing HEVC timestamp".into()))?;
                    // Drop pre-roll and excess FPS before doing any colour conversion.
                    if (pts as f64) + 1.0 < self.next_us {
                        if self.next_us <= self.start_secs * 1_000_000.0 + 1.0
                            || min_timestamp_secs.is_some()
                        {
                            last_pre_start = Some((frame, pts));
                        }
                        continue;
                    }
                    let period = 1_000_000.0 / self.fps;
                    self.next_us += period;
                    if self.next_us <= pts as f64 {
                        self.next_us = pts as f64 + period;
                    }
                    return Ok(Some(TimedPreviewFrame {
                        timestamp_secs: pts.max(0) as f64 / 1_000_000.0,
                        frame: rgba(&frame, self.dimensions)?,
                    }));
                }
                Err(rusty_h265::Error::Again) if !self.drained => {}
                Err(rusty_h265::Error::Again | rusty_h265::Error::Eof) => {
                    // If `start_secs` was slightly past the final frame's PTS, return that final
                    // frame once instead of dropping to empty playback or jumping to frame 0.
                    if let Some((final_frame, pts)) = last_pre_start.take() {
                        let period = 1_000_000.0 / self.fps;
                        self.next_us = pts as f64 + period;
                        return Ok(Some(TimedPreviewFrame {
                            timestamp_secs: pts.max(0) as f64 / 1_000_000.0,
                            frame: rgba(&final_frame, self.dimensions)?,
                        }));
                    }
                    return Ok(None);
                }
                Err(e) => return Err(decode_error(e)),
            }
            let Some(sample) = self.mp4.video.samples.get(self.index) else {
                self.decoder.flush();
                self.drained = true;
                continue;
            };
            if sample.size > 32 * 1024 * 1024 {
                return Err(ClipError::Editor("HEVC sample exceeds 32 MiB".into()));
            }
            let raw = self.mp4.read_sample_bytes(&mut self.reader, sample)?;
            let data = convert_length_prefixed_to_annex_b(&raw, self.mp4.video.nal_length_size)?;
            self.decoder
                .push_annexb(&data, Some(sample.pts_us))
                .map_err(decode_error)?;
            self.index += 1;
        }
    }
}

// Cliprs encodes NV12 video. Convert limited-range BT.709 directly at preview
// resolution, avoiding a full-resolution RGBA allocation on each frame.
fn rgba(frame: &Frame, (width, height): (u32, u32)) -> Result<PreviewFrame> {
    let p = &frame.picture;
    let (left, top, w, h) = p.crop;
    if p.chroma_format_idc != 1 || w == 0 || h == 0 || left + w > p.width() || top + h > p.height()
    {
        return Err(ClipError::Editor("Expected an HEVC 4:2:0 frame".into()));
    }
    if p.bit_depth_luma < 8 || p.bit_depth_chroma < 8 {
        return Err(ClipError::Editor(format!(
            "Unsupported HEVC bit depth ({}/{})",
            p.bit_depth_luma, p.bit_depth_chroma
        )));
    }
    let luma_shift = p.bit_depth_luma - 8;
    let chroma_shift = p.bit_depth_chroma - 8;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    let channel = |v: i32| ((v + 128) >> 8).clamp(0, 255) as u8;
    for row in 0..height as usize {
        let y = top + row * h / height as usize;
        let luma = p.planes[0].row(y);
        let cb = p.planes[1].row(y / 2);
        let cr = p.planes[2].row(y / 2);
        for col in 0..width as usize {
            let x = left + col * w / width as usize;
            let l = 298 * ((luma[x] >> luma_shift) as i32 - 16);
            let u = (cb[x / 2] >> chroma_shift) as i32 - 128;
            let v = (cr[x / 2] >> chroma_shift) as i32 - 128;
            rgba.extend_from_slice(&[
                channel(l + 459 * v),
                channel(l - 55 * u - 136 * v),
                channel(l + 541 * u),
                255,
            ]);
        }
    }
    Ok(PreviewFrame {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncated_hvcc_is_rejected() {
        let mut header = vec![0; 23];
        header[22] = 1;
        header.extend_from_slice(&[0xA0, 0, 1, 0, 4, 64]);
        for len in 0..=header.len() {
            assert!(configure(&mut Decoder::new(), &header[..len]).is_err());
        }
    }

    #[test]
    #[ignore = "set CLIPRS_TEST_HEVC to a two-second 320x180 15fps HEVC test pattern"]
    fn standalone_hevc_preview() {
        let path = std::path::PathBuf::from(std::env::var_os("CLIPRS_TEST_HEVC").unwrap());
        assert!(cliprs_common::find_ffmpeg().is_none());
        let mut decoder = HevcPreview::open(&path, 0., 160, 15.).unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = decoder.next_frame().unwrap() {
            assert_eq!((frame.frame.width, frame.frame.height), (160, 90));
            assert_eq!(frame.frame.rgba.len(), 160 * 90 * 4);
            frames.push(frame);
        }
        assert_eq!(frames.len(), 30);
        assert!(frames
            .windows(2)
            .all(|pair| pair[0].timestamp_secs < pair[1].timestamp_secs));
        assert_ne!(frames[0].frame.rgba, frames[1].frame.rgba);
        for index in [0, 3, 16, 29] {
            let mut seek = HevcPreview::open(&path, index as f64 / 15., 160, 15.).unwrap();
            let decoded = seek.next_frame().unwrap().unwrap();
            assert_eq!(decoded.timestamp_secs, frames[index].timestamp_secs);
            assert!(decoded.frame == frames[index].frame);
        }
        let preview = crate::extract_preview_frame_rgba(&path, 0.2, 160).unwrap();
        assert_eq!((preview.width, preview.height), (160, 90));
        let mut stream =
            crate::playback::ContinuousVideoDecoder::open(&path, 0.2, 160, 15.).unwrap();
        assert!(stream.next_frame().unwrap().is_some());
    }
}
