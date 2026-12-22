//! Bounded, interruptible reader for raw Linux video and audio streams.
use crate::{ClipError, Result};
use std::{
    io::Read,
    process::{Child, Command, Stdio},
    sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, TrySendError},
    thread::{self, JoinHandle},
    time::Duration,
};

pub struct MediaPipe {
    child: Child,
    frames: Receiver<Vec<u8>>,
    reader: Option<JoinHandle<()>>,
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

    fn start(cmd: &mut Command, size: Option<usize>, capacity: usize) -> Result<Self> {
        if size.is_some_and(|n| n == 0 || n > 256 * 1024 * 1024) {
            return Err(ClipError::Capture("Invalid media frame size".into()));
        }
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).spawn()?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let (tx, frames) = sync_channel(capacity);
        let (sizes, dimensions) = sync_channel(1);
        let mut pipe = Self {
            dimensions: size.is_none().then_some(dimensions),
            child,
            frames,
            reader: None,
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
    pub fn read(&self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        match self.frames.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                Err(ClipError::Capture("Linux capture process exited".into()))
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
    }
}
