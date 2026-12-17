//! 当前交互式桌面会话（虚拟机内）的文本剪贴板读写，不涉及宿主机剪贴板。

use std::time::Duration;

use windows_sys::Win32::Foundation::{GlobalFree, HANDLE};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

use crate::protocol::{ErrorCode, MAX_CLIPBOARD_GET_CHARS};
use crate::sanitize::sanitize_untrusted_text;

pub struct ClipboardText {
    pub text: String,
    pub truncated: bool,
}

fn open_with_retry() -> Result<(), ErrorCode> {
    for attempt in 0..12 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return Ok(());
        }
        if attempt < 11 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Err(ErrorCode::ClipboardBusy)
}

pub fn get_text() -> Result<ClipboardText, ErrorCode> {
    open_with_retry()?;
    let outcome = (|| -> Result<ClipboardText, ErrorCode> {
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT as u32) };
        if handle.is_null() {
            return Ok(ClipboardText {
                text: String::new(),
                truncated: false,
            });
        }
        let ptr = unsafe { GlobalLock(handle) };
        if ptr.is_null() {
            return Err(ErrorCode::ClipboardUnavailable);
        }
        let bytes = unsafe { GlobalSize(handle) };
        let units = bytes / 2;
        let raw = if units == 0 {
            String::new()
        } else {
            let slice = unsafe { std::slice::from_raw_parts(ptr as *const u16, units) };
            let len = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
            String::from_utf16_lossy(&slice[..len])
        };
        unsafe {
            GlobalUnlock(handle);
        }
        let truncated = raw.chars().count() > MAX_CLIPBOARD_GET_CHARS;
        let text = sanitize_untrusted_text(&raw, MAX_CLIPBOARD_GET_CHARS);
        Ok(ClipboardText { text, truncated })
    })();
    unsafe {
        CloseClipboard();
    }
    outcome
}

pub fn set_text(text: &str) -> Result<u32, ErrorCode> {
    open_with_retry()?;
    let outcome = (|| -> Result<u32, ErrorCode> {
        if unsafe { EmptyClipboard() } == 0 {
            return Err(ErrorCode::ClipboardUnavailable);
        }
        if text.is_empty() {
            return Ok(0);
        }
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let bytes = wide
            .len()
            .checked_mul(2)
            .ok_or(ErrorCode::ClipboardUnavailable)?;
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
        if hmem.is_null() {
            return Err(ErrorCode::ClipboardUnavailable);
        }
        let ptr = unsafe { GlobalLock(hmem) };
        if ptr.is_null() {
            unsafe {
                GlobalFree(hmem);
            }
            return Err(ErrorCode::ClipboardUnavailable);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr as *mut u16, wide.len());
            GlobalUnlock(hmem);
        }
        let stored: HANDLE = unsafe { SetClipboardData(CF_UNICODETEXT as u32, hmem) };
        if stored.is_null() {
            unsafe {
                GlobalFree(hmem);
            }
            return Err(ErrorCode::ClipboardUnavailable);
        }
        Ok(text.chars().count() as u32)
    })();
    unsafe {
        CloseClipboard();
    }
    outcome
}
