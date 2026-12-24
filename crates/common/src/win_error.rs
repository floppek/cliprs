//! English-forced Windows HRESULT / `windows_core::Error` formatting.
//!
//! Avoids leaking localized OS messages (e.g. Polish or German text) into English logs and UI
//! banners when Media Foundation or WGC APIs return errors.

use windows::Win32::Foundation::HLOCAL;
use windows::Win32::System::Diagnostics::Debug::{
    FormatMessageW, FORMAT_MESSAGE_ALLOCATE_BUFFER, FORMAT_MESSAGE_FROM_SYSTEM,
    FORMAT_MESSAGE_IGNORE_INSERTS,
};
use windows_core::{Error as WinError, PWSTR};

/// US English language ID (`MAKELANGID(LANG_ENGLISH, SUBLANG_ENGLISH_US)`).
const LANG_EN_US: u32 = 0x0409;

/// Format a raw Windows `HRESULT` using US English system messages when available.
///
/// Always includes the hexadecimal code (`0xXXXXXXXX`). Falls back to just the hex code
/// when `FormatMessageW` has no English message for the code.
pub fn format_windows_hresult_en(hr: i32) -> String {
    let code = hr as u32;
    let mut raw_ptr: *mut u16 = std::ptr::null_mut();

    // SAFETY: `FORMAT_MESSAGE_ALLOCATE_BUFFER` instructs Windows to allocate the UTF-16 output
    // buffer via `LocalAlloc` and store its pointer in `raw_ptr`, cast as `PWSTR`.
    let len = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_ALLOCATE_BUFFER
                | FORMAT_MESSAGE_FROM_SYSTEM
                | FORMAT_MESSAGE_IGNORE_INSERTS,
            None,
            code,
            LANG_EN_US,
            PWSTR((&mut raw_ptr as *mut *mut u16).cast()),
            0,
            None,
        )
    };

    if len == 0 || raw_ptr.is_null() {
        return format!("HRESULT(0x{code:08X})");
    }

    // SAFETY: `FormatMessageW` succeeded with `len` UTF-16 code units at `raw_ptr`.
    let text = unsafe {
        let slice = std::slice::from_raw_parts(raw_ptr, len as usize);
        let decoded = String::from_utf16_lossy(slice);
        let _ = windows::Win32::Foundation::LocalFree(Some(HLOCAL(raw_ptr.cast())));
        decoded
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("HRESULT(0x{code:08X})")
    } else {
        format!("{trimmed} (0x{code:08X})")
    }
}

/// Format a `windows_core::Error` using US English system messages when available.
pub fn format_windows_error_en(err: &WinError) -> String {
    format_windows_hresult_en(err.code().0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_e_fail_in_english_with_hex_code() {
        let formatted = format_windows_hresult_en(0x8000_4005u32 as i32);
        assert!(
            formatted.contains("0x80004005"),
            "expected hex code in '{formatted}'"
        );
        assert!(
            formatted.to_ascii_lowercase().contains("unspecified")
                || formatted.starts_with("HRESULT("),
            "expected English message or HRESULT fallback, got '{formatted}'"
        );
    }

    #[test]
    fn formats_unknown_hresult_with_hex_fallback() {
        let formatted = format_windows_hresult_en(0xC00D_6D76u32 as i32);
        assert!(
            formatted.contains("0xC00D6D76"),
            "expected hex code in '{formatted}'"
        );
    }
}
