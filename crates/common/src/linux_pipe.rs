//! Bounded, interruptible reader for raw Linux video and audio streams.
use crate::{ClipError, Result};
use std::{
    io::Read,
    process::{Child, Command, Stdio},
    sync::{
        mpsc::{sync_channel, Receiver, RecvTimeoutError, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_STDERR_BYTES: usize = 16 * 1024;

pub struct MediaPipe {
    child: Child,
    frames: Receiver<Vec<u8>>,
    reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    dimensions: Option<Receiver<(u32, u32)>>,
}

impl MediaPipe {
    pub fn spawn(cmd: &mut Command, size: usize, capacity: usize) -> Result<Self> {
        Self::start(cmd, Some(size), capacity)
    }

    pub fn portal(cmd: &mut Command) -> Result<Self> {
        Self::start(cmd, None, 2)
    }

    pub fn dimensions(&mut self) -> Option<(u32, u32)> {
        self.dimensions.take()?.try_recv().ok()
    }

    fn stderr_summary(&self) -> Option<String> {
        let raw = self.stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
        let text = String::from_utf8_lossy(&raw);
        let summary = text
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())?
            .to_string();
        Some(summary.chars().take(240).collect())
    }

    fn start(cmd: &mut Command, size: Option<usize>, capacity: usize) -> Result<Self> {
        if size.is_some_and(|n| n == 0 || n > 256 * 1024 * 1024) {
            return Err(ClipError::Capture("Invalid media frame size".into()));
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_sink = Arc::clone(&stderr_buf);
        let stderr_reader = thread::Builder::new()
            .name("cliprs-media-pipe-err".into())
            .spawn(move || {
                let mut reader = stderr.take(MAX_STDERR_BYTES as u64);
                let mut chunk = [0u8; 1024];
                while let Ok(n) = reader.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    stderr_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend_from_slice(&chunk[..n]);
                }
            })?;

        let (tx, frames) = sync_channel(capacity.max(1));
        let (sizes, dimensions) = sync_channel(1);
        let mut pipe = Self {
            dimensions: size.is_none().then_some(dimensions),
            child,
            frames,
            reader: None,
            stderr_reader: Some(stderr_reader),
            stderr_buf,
        };
        pipe.reader = Some(
            thread::Builder::new()
                .name("cliprs-media-pipe".into())
                .spawn(move || {
                    let size = match size {
                        Some(n) => n,
                        None => {
                            let mut header = [0; 8];
                            if stdout.read_exact(&mut header).is_err() {
                                return;
                            }
                            let w = u32::from_le_bytes(header[..4].try_into().unwrap());
                            let h = u32::from_le_bytes(header[4..].try_into().unwrap());
                            if !(2..=16384).contains(&w)
                                || !(2..=16384).contains(&h)
                                || w * h > 67108864
                            {
                                return;
                            }
                            if sizes.send((w, h)).is_err() {
                                return;
                            }
                            w as usize * h as usize * 4
                        }
                    };
                    loop {
                        let mut data = vec![0; size];
                        if stdout.read_exact(&mut data).is_err() {
                            break;
                        }
                        if matches!(tx.try_send(data), Err(TrySendError::Disconnected(_))) {
                            break;
                        }
                    }
                })?,
        );
        Ok(pipe)
    }

    pub fn read(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        match self.frames.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                // Give stderr reader a brief moment to finish draining the exit diagnostic.
                if let Some(err_thread) = self.stderr_reader.take() {
                    let _ = self.child.try_wait();
                    let _ = err_thread.join();
                }
                let msg = match self.stderr_summary() {
                    Some(detail) => format!("Linux capture process exited: {detail}"),
                    None => "Linux capture process exited".to_string(),
                };
                Err(ClipError::Capture(msg))
            }
        }
    }
}

impl Drop for MediaPipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr_reader) = self.stderr_reader.take() {
            let _ = stderr_reader.join();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn media_pipe_surfaces_stderr_on_exit() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "echo 'Screen sharing cancelled or refused' >&2; exit 1",
        ]);
        let mut pipe = MediaPipe::portal(&mut cmd).expect("spawn sh");
        let err = loop {
            match pipe.read(Duration::from_millis(200)) {
                Ok(None) => continue,
                Ok(Some(_)) => panic!("unexpected frame"),
                Err(err) => break err,
            }
        };
        assert!(
            err.to_string()
                .contains("Screen sharing cancelled or refused"),
            "expected stderr detail in error, got: {err}"
        );
    }

    #[test]
    fn media_pipe_reads_fixed_size_frame() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf 'abcd'"]);
        let mut pipe = MediaPipe::spawn(&mut cmd, 4, 2).expect("spawn sh");
        let frame = pipe
            .read(Duration::from_secs(2))
            .expect("read ok")
            .expect("frame bytes");
        assert_eq!(frame, b"abcd");
    }
}
