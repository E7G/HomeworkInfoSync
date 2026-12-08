//! Copy credentials on the UI thread without adding them to Windows clipboard history.
use std::{mem::size_of, ptr, thread, time::Duration};
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;

const CF_UNICODETEXT: u32 = 13;

pub fn copy_credential(text: &str) -> Option<()> {
    if text.is_empty() || text.contains('\0') {
        return None;
    }
    // Called from a clicked control: this thread owns the active CPUI window.
    let owner = unsafe { GetActiveWindow() };
    if owner.is_null() {
        return None;
    }

    let units = text.encode_utf16().count().checked_add(1)?;
    let unicode = GlobalMem::new(units.checked_mul(size_of::<u16>())?)?;
    let output = unsafe { GlobalLock(unicode.0) }.cast::<u16>();
    if output.is_null() {
        return None;
    }
    // The allocation is zero-filled, so the last u16 is already the terminator.
    for (index, unit) in text.encode_utf16().enumerate() {
        unsafe { output.add(index).write(unit) };
    }
    unsafe { GlobalUnlock(unicode.0) };

    let excluded =
        unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    if excluded == 0 {
        return None;
    }
    let marker = GlobalMem::new(1)?;
    for attempt in 0..5 {
        // A non-null HWND is required so EmptyClipboard gives us ownership.
        if unsafe { OpenClipboard(owner) } != 0 {
            let _clipboard = ClipboardGuard;
            if unsafe { EmptyClipboard() } == 0 {
                return None;
            }
            marker.set(excluded)?;
            return unicode.set(CF_UNICODETEXT);
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    None
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

struct GlobalMem(HGLOBAL);

impl GlobalMem {
    fn new(bytes: usize) -> Option<Self> {
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes) };
        (!memory.is_null()).then_some(Self(memory))
    }

    fn set(mut self, format: u32) -> Option<()> {
        if unsafe { SetClipboardData(format, self.0) }.is_null() {
            return None;
        }
        // Windows owns the allocation after a successful SetClipboardData.
        self.0 = ptr::null_mut();
        Some(())
    }
}

impl Drop for GlobalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}
