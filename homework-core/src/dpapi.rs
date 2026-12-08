//! Current-user Windows DPAPI helpers.

#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[link(name = "Crypt32")]
extern "system" {
    fn CryptProtectData(
        data_in: *const DataBlob,
        description: *const u16,
        optional_entropy: *const DataBlob,
        reserved: *mut std::ffi::c_void,
        prompt: *mut std::ffi::c_void,
        flags: u32,
        data_out: *mut DataBlob,
    ) -> i32;

    fn CryptUnprotectData(
        data_in: *const DataBlob,
        description: *mut *mut u16,
        optional_entropy: *const DataBlob,
        reserved: *mut std::ffi::c_void,
        prompt: *mut std::ffi::c_void,
        flags: u32,
        data_out: *mut DataBlob,
    ) -> i32;
}

#[link(name = "Kernel32")]
extern "system" {
    fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

pub(crate) fn protect(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
    use std::{ffi::c_void, ptr};
    if data.len() > u32::MAX as usize {
        return Err("credential payload is too large".into());
    }
    let input = DataBlob {
        cb_data: data.len() as u32,
        pb_data: data.as_ptr() as *mut u8,
    };
    let entropy = DataBlob {
        cb_data: entropy.len() as u32,
        pb_data: entropy.as_ptr() as *mut u8,
    };
    let mut output = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            ptr::null(),
            &entropy,
            ptr::null_mut(),
            ptr::null_mut(),
            0x1, // CRYPTPROTECT_UI_FORBIDDEN
            &mut output,
        )
    };
    if ok == 0 {
        return Err(format!(
            "Windows DPAPI encryption failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if output.pb_data.is_null() || output.cb_data == 0 {
        if !output.pb_data.is_null() {
            unsafe { LocalFree(output.pb_data.cast::<c_void>()) };
        }
        return Err("Windows DPAPI returned an empty encrypted payload".into());
    }
    let result =
        unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec() };
    unsafe { LocalFree(output.pb_data.cast::<c_void>()) };
    Ok(result)
}

pub(crate) fn unprotect(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
    use std::{ffi::c_void, ptr};
    if data.len() > u32::MAX as usize {
        return Err("encrypted credential payload is too large".into());
    }
    let input = DataBlob {
        cb_data: data.len() as u32,
        pb_data: data.as_ptr() as *mut u8,
    };
    let entropy = DataBlob {
        cb_data: entropy.len() as u32,
        pb_data: entropy.as_ptr() as *mut u8,
    };
    let mut output = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            ptr::null_mut(),
            &entropy,
            ptr::null_mut(),
            ptr::null_mut(),
            0x1, // CRYPTPROTECT_UI_FORBIDDEN
            &mut output,
        )
    };
    if ok == 0 {
        return Err(format!(
            "Windows DPAPI decryption failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if output.pb_data.is_null() || output.cb_data == 0 {
        if !output.pb_data.is_null() {
            unsafe { LocalFree(output.pb_data.cast::<c_void>()) };
        }
        return Err("Windows DPAPI returned an empty decrypted payload".into());
    }
    let plaintext =
        unsafe { std::slice::from_raw_parts_mut(output.pb_data, output.cb_data as usize) };
    let result = plaintext.to_vec();
    wipe_bytes(plaintext);
    unsafe { LocalFree(output.pb_data.cast::<c_void>()) };
    Ok(result)
}

pub(crate) fn wipe_bytes(value: &mut [u8]) {
    for byte in value {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}
