//! PulseAudio and PipeWire's PulseAudio compatibility server via parec.
use crate::{
    clock::TrackPtsTracker, AudioCaptureBackend, AudioPcmFrame, AudioTrackKind, AudioTrackSettings,
    Result, SharedMediaClock,
};
use cliprs_common::linux_pipe::MediaPipe;
use std::{process::Command, time::Duration};

pub struct PulseSource {
    kind: AudioTrackKind,
    clock: SharedMediaClock,
    tracker: Option<TrackPtsTracker>,
    stream: Option<MediaPipe>,
    rate: u32,
    channels: u16,
}
impl PulseSource {
    pub fn new(kind: AudioTrackKind, clock: SharedMediaClock) -> Self {
        Self {
            kind,
            clock,
            tracker: None,
            stream: None,
            rate: 0,
            channels: 0,
        }
    }
}
impl AudioCaptureBackend for PulseSource {
    fn name(&self) -> &str {
        "pulse-parec"
    }
    fn track_id(&self) -> u8 {
        self.kind.default_track_id()
    }
    fn track_kind(&self) -> AudioTrackKind {
        self.kind
    }
    fn start(&mut self, rate: u32, channels: u16, _: &AudioTrackSettings) -> Result<()> {
        let source = match self.kind {
            AudioTrackKind::GameSystem => "@DEFAULT_MONITOR@",
            AudioTrackKind::Microphone => "@DEFAULT_SOURCE@",
            AudioTrackKind::VoiceChat => {
                return Err(cliprs_common::ClipError::PlatformUnsupported(
                    "Per-process audio requires Windows".into(),
                ))
            }
        };
        let mut cmd = Command::new("parec");
        cmd.args([
            "--raw",
            "--format=float32le",
            "--latency-msec=20",
            "--device",
            source,
            "--rate",
            &rate.to_string(),
            "--channels",
            &channels.to_string(),
        ]);
        let bytes = (rate as usize / 100) * usize::from(channels) * 4;
        self.stream = Some(MediaPipe::spawn(&mut cmd, bytes, 8)?);
        self.rate = rate;
        self.channels = channels;
        self.tracker = Some(TrackPtsTracker::new(self.clock.clone(), rate));
        Ok(())
    }
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<AudioPcmFrame>> {
        let (Some(stream), Some(tracker)) = (&self.stream, &mut self.tracker) else {
            return Ok(None);
        };
        let Some(data) = stream.read(timeout)? else {
            return Ok(None);
        };
        let pts_us = tracker.next_pts_us(data.len() / 4 / usize::from(self.channels));
        let samples = data
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        Ok(Some(AudioPcmFrame {
            track_id: self.track_id(),
            kind: self.kind,
            pts_us,
            sample_rate: self.rate,
            channels: self.channels,
            samples,
        }))
    }
    fn is_running(&self) -> bool {
        self.stream.is_some()
    }
    fn stop(&mut self) -> Result<()> {
        self.stream = None;
        Ok(())
    }
}
