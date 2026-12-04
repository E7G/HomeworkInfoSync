//! Per-Windows-user encrypted storage for the Rain Classroom password.
//! The encrypted blob is protected by Windows DPAPI and never written in plaintext.
use std::fs;
use std::path::PathBuf;

const MAGIC: &[u8; 8] = b"HWSYTK01";
const ENTROPY: &[u8] = b"HomeworkSync/Yuketang/credentials/v1";

fn credential_path() -> Result<PathBuf, String> {
    let root = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "Windows LOCALAPPDATA is unavailable".to_string())?;
    Ok(PathBuf::from(root)
        .join("HomeworkSync")
        .join("yuketang-credentials.dpapi"))
}

pub fn load() -> Result<Option<(String, String)>, String> {
    let path = credential_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let encrypted = fs::read(&path).map_err(|e| format!("cannot read saved credentials: {e}"))?;
    let mut plaintext = unprotect(&encrypted)?;
    let decoded = decode(&plaintext);
    wipe_bytes(&mut plaintext);
    decoded.map(Some)
}

pub fn clear() -> Result<(), String> {
    let path = credential_path()?;
    if path.exists() {
        fs::remove_file(&path)
            .map_err(|e| format!("cannot remove previous saved credentials: {e}"))?;
    }
    Ok(())
}

pub fn save(username: &str, password: &str) -> Result<(), String> {
    let mut plaintext = encode(username, password)?;
    let encrypted = protect(&plaintext);
    wipe_bytes(&mut plaintext);
    let encrypted = encrypted?;

    let path = credential_path()?;
    let parent = path
        .parent()
        .ok_or_else(|| "invalid credential storage path".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("cannot create credential storage: {e}"))?;

    let temp = path.with_extension(format!("dpapi.{}.tmp", std::process::id()));
    fs::write(&temp, encrypted).map_err(|e| format!("cannot write encrypted credentials: {e}"))?;
    match fs::rename(&temp, &path) {
        Ok(()) => Ok(()),
        Err(first_error) => {
            // Windows rename does not replace an existing destination.
            if path.exists() {
                fs::remove_file(&path)
                    .map_err(|e| format!("cannot replace saved credentials: {e}"))?;
                fs::rename(&temp, &path)
                    .map_err(|e| format!("cannot finalize saved credentials: {e}"))
            } else {
                let _ = fs::remove_file(&temp);
                Err(format!("cannot finalize saved credentials: {first_error}"))
            }
        }
    }
}

pub fn wipe_string(value: &mut String) {
    // Best-effort clearing of the temporary login copy after the request.
    unsafe {
        for byte in value.as_bytes_mut() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    value.clear();
}

fn wipe_bytes(value: &mut [u8]) {
    for byte in value {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn encode(username: &str, password: &str) -> Result<Vec<u8>, String> {
    let user = username.as_bytes();
    let pass = password.as_bytes();
    let user_len = u32::try_from(user.len()).map_err(|_| "username is too long")?;
    let pass_len = u32::try_from(pass.len()).map_err(|_| "password is too long")?;
    let mut bytes = Vec::with_capacity(MAGIC.len() + 8 + user.len() + pass.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&user_len.to_le_bytes());
    bytes.extend_from_slice(&pass_len.to_le_bytes());
    bytes.extend_from_slice(user);
    bytes.extend_from_slice(pass);
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<(String, String), String> {
    if bytes.len() < MAGIC.len() + 8 || &bytes[..MAGIC.len()] != MAGIC {
        return Err("saved credentials have an unknown format".into());
    }
    let user_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let pass_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let user_end = 16usize
        .checked_add(user_len)
        .ok_or("invalid credential lengths")?;
    let pass_end = user_end
        .checked_add(pass_len)
        .ok_or("invalid credential lengths")?;
    if pass_end != bytes.len() {
        return Err("saved credentials are truncated or malformed".into());
    }
    let username = String::from_utf8(bytes[16..user_end].to_vec())
        .map_err(|_| "saved username is not valid UTF-8")?;
    let password = String::from_utf8(bytes[user_end..pass_end].to_vec())
        .map_err(|_| "saved password is not valid UTF-8")?;
    Ok((username, password))
}

#[cfg(windows)]
#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[cfg(windows)]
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

#[cfg(windows)]
#[link(name = "Kernel32")]
extern "system" {
    fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

#[cfg(windows)]
fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
    use std::{ffi::c_void, ptr};
    if data.len() > u32::MAX as usize {
        return Err("credential payload is too large".into());
    }
    let input = DataBlob {
        cb_data: data.len() as u32,
        pb_data: data.as_ptr() as *mut u8,
    };
    let entropy = DataBlob {
        cb_data: ENTROPY.len() as u32,
        pb_data: ENTROPY.as_ptr() as *mut u8,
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

#[cfg(windows)]
fn unprotect(data: &[u8]) -> Result<Vec<u8>, String> {
    use std::{ffi::c_void, ptr};
    if data.len() > u32::MAX as usize {
        return Err("encrypted credential payload is too large".into());
    }
    let input = DataBlob {
        cb_data: data.len() as u32,
        pb_data: data.as_ptr() as *mut u8,
    };
    let entropy = DataBlob {
        cb_data: ENTROPY.len() as u32,
        pb_data: ENTROPY.as_ptr() as *mut u8,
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
    let result =
        unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec() };
    unsafe { LocalFree(output.pb_data.cast::<c_void>()) };
    Ok(result)
}

#[cfg(not(windows))]
fn protect(_data: &[u8]) -> Result<Vec<u8>, String> {
    Err("encrypted credential storage is currently supported on Windows only".into())
}

#[cfg(not(windows))]
fn unprotect(_data: &[u8]) -> Result<Vec<u8>, String> {
    Err("encrypted credential storage is currently supported on Windows only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_payload_round_trips_unicode_and_newlines() {
        let original = ("手机号账号".to_string(), "p@ss\nword-密码".to_string());
        let encoded = encode(&original.0, &original.1).unwrap();
        assert_eq!(decode(&encoded).unwrap(), original);
    }

    #[test]
    fn rejects_truncated_payloads() {
        assert!(decode(b"HWSYTK01").is_err());
        assert!(decode(b"HWSYTK01\x01\x00\x00\x00\x02\x00\x00\x00x").is_err());
    }
}

#[cfg(windows)]
#[test]
fn windows_dpapi_round_trips_for_current_user() {
    let mut original = b"HomeworkSync DPAPI test".to_vec();
    let encrypted = protect(&original).unwrap();
    assert_ne!(encrypted, original);
    let mut decrypted = unprotect(&encrypted).unwrap();
    assert_eq!(decrypted, original);
    wipe_bytes(&mut original);
    wipe_bytes(&mut decrypted);
}
