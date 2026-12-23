//! PulseAudio and PipeWire's PulseAudio compatibility server via parec.
use crate::{
    clock::TrackPtsTracker,
    devices::{default_fallback_device_list, parse_pactl_devices, AudioDeviceList},
    AudioCaptureBackend, AudioPcmFrame, AudioTrackKind, AudioTrackSettings, Result,
    SharedMediaClock,
};
use cliprs_common::linux_pipe::MediaPipe;
use std::{process::Command, time::Duration};

fn run_pactl(args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("pactl");
    cliprs_common::force_english_locale(&mut cmd);
    let out = cmd.args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Enumerate PulseAudio / PipeWire sinks and non-monitor sources via `pactl`, falling back
/// to default pseudo-devices if `pactl` is unavailable or returns no entries.
pub(crate) fn enumerate_audio_devices() -> Result<AudioDeviceList> {
    let sinks = run_pactl(&["list", "short", "sinks"]);
    let sources = run_pactl(&["list", "short", "sources"]);
    let default_sink = run_pactl(&["get-default-sink"]);
    let default_source = run_pactl(&["get-default-source"]);

    let (Some(sinks), Some(sources)) = (sinks, sources) else {
        return Ok(default_fallback_device_list());
    };

    let mut list = parse_pactl_devices(
        &sinks,
        &sources,
        default_sink.as_deref(),
        default_source.as_deref(),
    );
    let fallback = default_fallback_device_list();
    if list.render_devices.is_empty() {
        list.render_devices = fallback.render_devices;
    }
    if list.capture_devices.is_empty() {
        list.capture_devices = fallback.capture_devices;
    }
    Ok(list)
}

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
    fn start(&mut self, rate: u32, channels: u16, settings: &AudioTrackSettings) -> Result<()> {
        let source = match self.kind {
            AudioTrackKind::GameSystem | AudioTrackKind::Microphone => {
                crate::devices::resolve_pulse_device(self.kind, settings.device_id.as_deref())
            }
            AudioTrackKind::VoiceChat => {
                return Err(cliprs_common::ClipError::PlatformUnsupported(
                    "Per-process audio requires Windows".into(),
                ))
            }
        };
        let mut cmd = Command::new("parec");
        cliprs_common::force_english_locale(&mut cmd);
        cmd.args([
            "--raw",
            "--format=float32le",
            "--latency-msec=20",
            "--device",
            &source,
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
        let (Some(stream), Some(tracker)) = (&mut self.stream, &mut self.tracker) else {
            return Ok(None);
        };
        let Some(data) = stream.read(timeout)? else {
            return Ok(None);
        };
        let pts_us = tracker.next_pts_us(data.len() / 4 / usize::from(self.channels));
        let samples = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| f32::from_le_bytes(b))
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
