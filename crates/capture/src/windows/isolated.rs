//! WGC can terminate its process inside CreateForMonitor. Keep every WGC call in
//! a disposable child. Only metadata crosses the pipes; pixels stay on the GPU.
use super::{D3D11CaptureDevice, WgcCaptureBackend};
use cliprs_common::{CaptureBackend, CaptureConfig, ClipError, FramePayload, Result};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError};
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource};
use windows_core::Interface;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(super) enum WorkerError {
    Permanent(ClipError),
    Session(ClipError),
}

impl WorkerError {
    pub(super) fn is_permanent(&self) -> bool {
        matches!(self, Self::Permanent(_))
    }

    pub(super) fn into_clip_error(self) -> ClipError {
        match self {
            Self::Permanent(e) | Self::Session(e) => e,
        }
    }
}

struct Shared {
    tex: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
}

impl Shared {
    fn new(tex: Option<ID3D11Texture2D>) -> Result<Self> {
        let tex = tex.ok_or_else(|| ClipError::Capture("missing shared texture".into()))?;
        Ok(Self {
            mutex: tex.cast()?,
            tex,
        })
    }

    fn locked<T>(&self, key: u64, f: impl FnOnce(&ID3D11Texture2D) -> Result<T>) -> Result<T> {
        // AcquireSync returns positive WAIT_TIMEOUT/WAIT_ABANDONED codes which
        // the projected Result<()> treats as success. Only S_OK grants ownership.
        let hr = unsafe { (self.mutex.vtable().AcquireSync)(self.mutex.as_raw(), key, 1000) };
        if hr.0 != 0 {
            return Err(ClipError::Capture(format!("shared texture lock: {hr:?}")));
        }
        let result = f(&self.tex);
        unsafe {
            self.mutex.ReleaseSync(1 - key)?;
        }
        result
    }
}

pub fn run_wgc_worker() -> Result<()> {
    use windows::Win32::System::Diagnostics::Debug::{
        SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX,
    };
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
    let mut input = io::stdin().lock();
    let mut line = String::new();
    input.read_line(&mut line)?;
    let config: CaptureConfig = serde_json::from_str(&line)?;
    let gpu = D3D11CaptureDevice::new()?;
    let mut wgc = WgcCaptureBackend::with_device(gpu.handle())?;
    wgc.start(&config)?;
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "READY {}",
        serde_json::to_string(&wgc.current_target_name())?
    )?;
    let mut shared = None;
    let mut size = (0, 0);
    loop {
        out.flush()?;
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let Some(frame) = wgc.next_frame(Duration::from_millis(200))? else {
            writeln!(out, "IDLE")?;
            continue;
        };
        let FramePayload::D3D11Texture(src) = frame.payload else {
            return Err(ClipError::Capture("expected GPU frame".into()));
        };
        if size != (frame.width, frame.height) {
            size = (frame.width, frame.height);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            let mut tex = None;
            unsafe {
                src.texture().GetDesc(&mut desc);
                desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32;
                gpu.device().CreateTexture2D(&desc, None, Some(&mut tex))?;
            }
            let surface = Shared::new(tex)?;
            let handle = unsafe { surface.tex.cast::<IDXGIResource>()?.GetSharedHandle()? };
            writeln!(out, "SURFACE {}", handle.0 as usize)?;
            shared = Some(surface);
        }
        shared.as_ref().unwrap().locked(0, |tex| {
            unsafe {
                gpu.context().CopyResource(tex, src.texture());
            }
            Ok(())
        })?;
        writeln!(
            out,
            "FRAME [{},{}]",
            frame.timestamp_us,
            wgc.dropped_frame_count()
        )?;
    }
    wgc.stop()
}

pub(super) struct Worker {
    child: Child,
    lines: Receiver<String>,
    shared: Option<Shared>,
    pub label: Option<String>,
    pub queue_drops: u64,
    last_reply: std::time::Instant,
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        for _ in 0..20 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Worker {
    #[cfg(test)]
    pub(super) fn simulate_crash(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    pub fn start(config: &CaptureConfig) -> std::result::Result<Self, WorkerError> {
        let (tx, lines) = bounded(4);
        let exe = std::env::current_exe().map_err(|e| WorkerError::Permanent(e.into()))?;
        #[cfg(test)]
        let exe = std::env::var_os("CLIPRS_TEST_EXE")
            .map(std::path::PathBuf::from)
            .unwrap_or(exe);
        let child = Command::new(exe)
            .arg("--internal-wgc-worker")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| WorkerError::Permanent(e.into()))?;
        let mut worker = Self {
            child,
            lines,
            shared: None,
            label: None,
            queue_drops: 0,
            last_reply: std::time::Instant::now(),
        };
        let stdout = worker.child.stdout.take().ok_or_else(|| {
            WorkerError::Permanent(ClipError::Capture("WGC stdout missing".into()))
        })?;
        std::thread::Builder::new()
            .name("wgc-pipe".into())
            .spawn(move || {
                for line in BufReader::new(stdout)
                    .lines()
                    .map_while(std::result::Result::ok)
                {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| WorkerError::Permanent(e.into()))?;
        let config_json = serde_json::to_string(config)
            .map_err(|e| WorkerError::Session(ClipError::Capture(format!("WGC config: {e}"))))?;
        let stdin = worker.child.stdin.as_mut().ok_or_else(|| {
            WorkerError::Permanent(ClipError::Capture("WGC stdin missing".into()))
        })?;
        writeln!(stdin, "{config_json}").map_err(|e| WorkerError::Permanent(e.into()))?;
        let msg = worker.receive(Duration::from_secs(5))?.ok_or_else(|| {
            WorkerError::Permanent(ClipError::Capture("WGC startup timed out".into()))
        })?;
        let label = msg
            .strip_prefix("READY ")
            .ok_or_else(|| WorkerError::Permanent(ClipError::Capture(msg.clone())))?;
        worker.label = serde_json::from_str(label).map_err(|e| {
            WorkerError::Permanent(ClipError::Capture(format!("WGC ready label: {e}")))
        })?;
        worker.ack()?;
        Ok(worker)
    }

    fn ack(&mut self) -> std::result::Result<(), WorkerError> {
        let stdin =
            self.child.stdin.as_mut().ok_or_else(|| {
                WorkerError::Permanent(ClipError::Capture("WGC stdin closed".into()))
            })?;
        stdin
            .write_all(b"\n")
            .map_err(|e| WorkerError::Permanent(e.into()))?;
        Ok(())
    }

    fn receive(&mut self, timeout: Duration) -> std::result::Result<Option<String>, WorkerError> {
        match self.lines.recv_timeout(timeout) {
            Ok(line) => {
                self.last_reply = std::time::Instant::now();
                if line.starts_with("ERROR ") {
                    return Err(WorkerError::Session(ClipError::Capture(line)));
                }
                Ok(Some(line))
            }
            Err(RecvTimeoutError::Timeout)
                if self.last_reply.elapsed() < Duration::from_secs(3) =>
            {
                Ok(None)
            }
            Err(RecvTimeoutError::Timeout) => Err(WorkerError::Permanent(ClipError::Capture(
                "WGC worker unresponsive".into(),
            ))),
            Err(RecvTimeoutError::Disconnected) => {
                Err(WorkerError::Permanent(ClipError::Capture(format!(
                    "WGC worker disconnected: {:?}",
                    self.child.try_wait().ok().flatten()
                ))))
            }
        }
    }

    pub fn next(
        &mut self,
        gpu: &D3D11CaptureDevice,
        timeout: Duration,
    ) -> std::result::Result<Option<cliprs_common::CapturedFrame>, WorkerError> {
        let Some(msg) = self.receive(timeout)? else {
            return Ok(None);
        };
        if msg == "IDLE" {
            self.ack()?;
            return Ok(None);
        }
        if let Some(raw) = msg.strip_prefix("SURFACE ") {
            let handle: usize = serde_json::from_str(raw).map_err(|e| {
                WorkerError::Session(ClipError::Capture(format!("WGC surface: {e}")))
            })?;
            let mut tex = None;
            unsafe {
                gpu.device()
                    .OpenSharedResource(HANDLE(handle as *mut _), &mut tex)
                    .map_err(|e| WorkerError::Session(e.into()))?;
            }
            self.shared = Some(Shared::new(tex).map_err(WorkerError::Session)?);
            return Ok(None);
        }
        let stamp = msg
            .strip_prefix("FRAME ")
            .ok_or_else(|| WorkerError::Session(ClipError::Capture(msg.clone())))?;
        let (timestamp_us, drops): (i64, u64) = serde_json::from_str(stamp)
            .map_err(|e| WorkerError::Session(ClipError::Capture(format!("WGC timestamp: {e}"))))?;
        self.queue_drops = drops;
        let surface = self.shared.as_ref().ok_or_else(|| {
            WorkerError::Session(ClipError::Capture("WGC missing surface".into()))
        })?;
        let (tex, width, height) = surface
            .locked(1, |src| gpu.copy_surface_to_gpu_texture(src))
            .map_err(WorkerError::Session)?;
        self.ack()?;
        Ok(Some(cliprs_common::CapturedFrame {
            timestamp_us,
            width,
            height,
            payload: FramePayload::D3D11Texture(cliprs_common::D3D11TextureHandle::new(tex)),
        }))
    }
}
