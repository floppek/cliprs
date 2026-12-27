//! Free space on the actual destination volume, including new output directories.
use crate::{ClipError, Result};
use std::path::Path;

pub const LOW_SPACE: u64 = 1024 * 1024 * 1024;

pub fn available(folder: &Path) -> Option<u64> {
    let path = std::path::absolute(folder).ok()?;
    for ancestor in path.ancestors() {
        match ancestor.try_exists() {
            Ok(true) => return fs2::available_space(ancestor).ok(),
            Ok(false) => continue,
            Err(_) => return None,
        }
    }
    None
}

pub fn check_export(output: &Path, estimate: u64) -> Result<()> {
    // Network filesystems can lack free-space reporting. Let the writer
    // handle those rather than disabling export altogether.
    let folder = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    check_bytes(available(folder), estimate)
}

fn check_bytes(free: Option<u64>, estimate: u64) -> Result<()> {
    let required = estimate.saturating_add(1024 * 1024);
    if let Some(bytes) = free.filter(|b| *b < required) {
        return Err(ClipError::Io(std::io::Error::new(std::io::ErrorKind::StorageFull,format!(
            "Not enough space. Need about {} MiB, {} MiB free. Free space or change the clips folder.",
            required.div_ceil(1024*1024),bytes/(1024*1024)))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_space_before_creating_output() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("not-created");
        assert!(available(&folder).is_some());
        assert!(check_export(&folder.join("clip.mp4"), u64::MAX).is_err());
        assert!(!folder.exists());
        assert!(check_bytes(None, 10).is_ok());
        assert!(check_bytes(Some(1024 * 1024 + 10), 10).is_ok());
        assert!(check_bytes(Some(10), 10)
            .unwrap_err()
            .to_string()
            .contains("change the clips folder"));
    }
}
