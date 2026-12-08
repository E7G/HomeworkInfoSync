//! Desktop and CLI share a JSON config. Only non-secret options remain readable.
use super::AppConfig;
use crate::dpapi::{protect, unprotect, wipe_bytes};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const ENTROPY: &[u8] = b"HomeworkSync/credentials/v1";
const LEGACY_ENTROPY: &[u8] = b"HomeworkSync/Yuketang/credentials/v1";

#[derive(Serialize, Deserialize)]
struct StoredConfig {
    #[serde(flatten)]
    options: AppConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    windows_credentials_v1: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Credentials {
    chaoxing_user: String,
    chaoxing_password: String,
    ketangpai_email: String,
    ketangpai_password: String,
    yuketang_username: String,
    yuketang_password: String,
    yuketang_csrftoken: String,
    yuketang_sessionid: String,
}

impl Credentials {
    fn take(cfg: &mut AppConfig) -> Self {
        Self {
            chaoxing_user: std::mem::take(&mut cfg.chaoxing.user),
            chaoxing_password: std::mem::take(&mut cfg.chaoxing.password),
            ketangpai_email: std::mem::take(&mut cfg.ketangpai.email),
            ketangpai_password: std::mem::take(&mut cfg.ketangpai.password),
            yuketang_username: std::mem::take(&mut cfg.yuketang.username),
            yuketang_password: std::mem::take(&mut cfg.yuketang.password),
            yuketang_csrftoken: std::mem::take(&mut cfg.yuketang.csrftoken),
            yuketang_sessionid: std::mem::take(&mut cfg.yuketang.sessionid),
        }
    }

    fn restore(self, cfg: &mut AppConfig) {
        cfg.chaoxing.user = self.chaoxing_user;
        cfg.chaoxing.password = self.chaoxing_password;
        cfg.ketangpai.email = self.ketangpai_email;
        cfg.ketangpai.password = self.ketangpai_password;
        cfg.yuketang.username = self.yuketang_username;
        cfg.yuketang.password = self.yuketang_password;
        cfg.yuketang.csrftoken = self.yuketang_csrftoken;
        cfg.yuketang.sessionid = self.yuketang_sessionid;
    }
}

pub(super) fn read(path: &Path) -> io::Result<(AppConfig, bool)> {
    let text = fs::read_to_string(path)?;
    let mut stored: StoredConfig = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "配置文件格式无效"))?;
    let Some(ciphertext) = stored.windows_credentials_v1 else {
        return Ok((stored.options, false));
    };
    let encrypted = STANDARD.decode(ciphertext).map_err(io::Error::other)?;
    let mut plaintext = unprotect(&encrypted, ENTROPY).map_err(io::Error::other)?;
    let decoded = serde_json::from_slice::<Credentials>(&plaintext);
    wipe_bytes(&mut plaintext);
    // Do not include fragment(s) of decrypted credentials in error messages.
    decoded
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "加密凭据格式不受支持"))?
        .restore(&mut stored.options);
    Ok((stored.options, true))
}

pub(super) fn save(path: &Path, config: &AppConfig) -> io::Result<()> {
    // Never replace a damaged or foreign-user credential envelope with defaults.
    match read(path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = config.clone();
    let secrets = Credentials::take(&mut options);
    let mut plaintext = serde_json::to_vec(&secrets).map_err(io::Error::other)?;
    drop(secrets);
    let encrypted = protect(&plaintext, ENTROPY);
    wipe_bytes(&mut plaintext);
    let payload = serde_json::to_vec_pretty(&StoredConfig {
        options,
        windows_credentials_v1: Some(STANDARD.encode(encrypted.map_err(io::Error::other)?)),
    })
    .map_err(io::Error::other)?;
    write_atomic(path, &payload)
}

fn write_atomic(path: &Path, payload: &[u8]) -> io::Result<()> {
    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);
    let temp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let written = file.write_all(payload).and_then(|_| file.sync_all());
    drop(file);
    let result = written.and_then(|_| {
        if let Ok(metadata) = fs::metadata(path) {
            let mut permissions = metadata.permissions();
            if permissions.readonly() {
                permissions.set_readonly(false);
                fs::set_permissions(path, permissions)?;
            }
        }
        // std::fs::rename replaces the existing destination on Windows.
        fs::rename(&temp, path)
    });
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn legacy_path() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("HomeworkSync")
            .join("yuketang-credentials.dpapi"),
    )
}

pub(super) fn load_and_migrate(path: &Path) -> io::Result<(AppConfig, Option<String>)> {
    load_and_migrate_from(path, legacy_path().as_deref())
}

fn load_and_migrate_from(
    path: &Path,
    legacy: Option<&Path>,
) -> io::Result<(AppConfig, Option<String>)> {
    let (mut cfg, encrypted, has_config) = match read(path) {
        Ok((cfg, encrypted)) => (cfg, encrypted, true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (AppConfig::default(), false, false),
        Err(e) => return Err(e),
    };
    if encrypted {
        return Ok((cfg, None));
    }
    let mut imported = false;
    let mut notice = None;
    if let Some(legacy) = legacy {
        match read_legacy(legacy) {
            Ok(Some((username, mut password))) => {
                if cfg.yuketang.username.is_empty() || cfg.yuketang.username == username {
                    cfg.yuketang.username = username;
                    cfg.yuketang.password = std::mem::take(&mut password);
                    imported = true;
                }
                // SAFETY: zero bytes form valid UTF-8.
                wipe_bytes(unsafe { password.as_bytes_mut() });
            }
            Ok(None) => {}
            Err(e) => {
                notice = Some(format!("未能读取旧雨课堂密码，旧加密文件已保留：{e}"));
            }
        }
    }
    if !has_config && !imported {
        return Ok((cfg, notice));
    }
    if let Err(e) = save(path, &cfg) {
        return Ok((cfg, Some(format!("凭据迁移失败，原配置已保留：{e}"))));
    }
    if let Some(legacy) = legacy.filter(|_| imported) {
        if let Err(e) = fs::remove_file(legacy) {
            return Ok((cfg, Some(format!("凭据已迁移，但旧加密文件未能清理：{e}"))));
        }
    }
    Ok((cfg, notice))
}

fn read_legacy(path: &Path) -> io::Result<Option<(String, String)>> {
    let encrypted = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut plaintext = unprotect(&encrypted, LEGACY_ENTROPY).map_err(io::Error::other)?;
    let decoded = decode_legacy(&plaintext);
    wipe_bytes(&mut plaintext);
    decoded.map(Some)
}

fn decode_legacy(bytes: &[u8]) -> io::Result<(String, String)> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "旧凭据格式无效");
    if bytes.len() < 16 || &bytes[..8] != b"HWSYTK01" {
        return Err(malformed());
    }
    let user_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let pass_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let split = 16usize.checked_add(user_len).ok_or_else(malformed)?;
    if split.checked_add(pass_len) != Some(bytes.len()) {
        return Err(malformed());
    }
    let user = std::str::from_utf8(&bytes[16..split]).map_err(|_| malformed())?;
    let pass = std::str::from_utf8(&bytes[split..]).map_err(|_| malformed())?;
    Ok((user.to_owned(), pass.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "homework-config-test-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn legacy(path: &Path, account: &str, password: &str) {
        let mut bytes = b"HWSYTK01".to_vec();
        bytes.extend_from_slice(&(account.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(password.len() as u32).to_le_bytes());
        bytes.extend_from_slice(account.as_bytes());
        bytes.extend_from_slice(password.as_bytes());
        fs::write(path, protect(&bytes, LEGACY_ENTROPY).unwrap()).unwrap();
    }

    #[test]
    fn migrates_and_restores_all_secrets_and_can_forget_password() {
        let dir = TestDir::new();
        let path = dir.0.join("config.json");
        let old = dir.0.join("yuketang-credentials.dpapi");
        let mut cfg = AppConfig::default();
        cfg.chaoxing.enabled = true;
        cfg.chaoxing.user = "test-chaoxing-user".into();
        cfg.chaoxing.password = "test-chaoxing-password".into();
        cfg.ketangpai.email = "test-ketangpai@example.test".into();
        cfg.ketangpai.password = "test-ketangpai-password".into();
        cfg.yuketang.sessionid = "test-rain-session".into();
        cfg.yuketang.csrftoken = "test-rain-csrf".into();
        cfg.yuketang.university_id = "1234".into();
        fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
        legacy(&old, "test-rain-user", "test-密码\n!");

        let (_, notice) = load_and_migrate_from(&path, Some(&old)).unwrap();
        assert!(notice.is_none());
        assert!(!old.exists());
        let (mut loaded, encrypted) = read(&path).unwrap();
        assert!(encrypted && loaded.chaoxing.enabled);
        assert_eq!(loaded.yuketang.university_id, "1234");
        assert_eq!(loaded.yuketang.username, "test-rain-user");
        assert_eq!(loaded.yuketang.password, "test-密码\n!");
        assert_eq!(loaded.chaoxing.user, cfg.chaoxing.user);
        assert_eq!(loaded.chaoxing.password, cfg.chaoxing.password);
        assert_eq!(loaded.ketangpai.email, cfg.ketangpai.email);
        assert_eq!(loaded.ketangpai.password, cfg.ketangpai.password);
        assert_eq!(loaded.yuketang.sessionid, cfg.yuketang.sessionid);
        assert_eq!(loaded.yuketang.csrftoken, cfg.yuketang.csrftoken);
        assert!(!fs::read_to_string(&path).unwrap().contains("test-"));
        loaded.yuketang.password.clear();
        save(&path, &loaded).unwrap();
        let (loaded, _) = read(&path).unwrap();
        assert!(loaded.yuketang.password.is_empty());
        assert_eq!(loaded.yuketang.sessionid, cfg.yuketang.sessionid);
    }

    #[test]
    fn does_not_attach_legacy_password_to_a_different_account() {
        let dir = TestDir::new();
        let path = dir.0.join("config.json");
        let old = dir.0.join("yuketang-credentials.dpapi");
        fs::write(&path, r#"{"yuketang":{"username":"new-account"}}"#).unwrap();
        legacy(&old, "old-account", "old-password");
        let (cfg, _) = load_and_migrate_from(&path, Some(&old)).unwrap();
        assert_eq!(cfg.yuketang.username, "new-account");
        assert!(cfg.yuketang.password.is_empty());
        assert!(old.exists());
    }

    #[test]
    fn recovers_a_legacy_password_even_when_config_is_missing() {
        let dir = TestDir::new();
        let path = dir.0.join("config.json");
        let old = dir.0.join("yuketang-credentials.dpapi");
        let (_, notice) = load_and_migrate_from(&path, Some(&old)).unwrap();
        assert!(notice.is_none());
        assert!(!path.exists());
        legacy(&old, "test-account", "test-password");
        let (_, notice) = load_and_migrate_from(&path, Some(&old)).unwrap();
        assert!(notice.is_none());
        let (cfg, encrypted) = read(&path).unwrap();
        assert!(encrypted);
        assert_eq!(cfg.yuketang.username, "test-account");
        assert_eq!(cfg.yuketang.password, "test-password");
        assert!(!old.exists());
    }

    #[test]
    fn does_not_overwrite_undecryptable_config() {
        let dir = TestDir::new();
        let path = dir.0.join("config.json");
        let broken = r#"{"windows_credentials_v1":"QUJD"}"#;
        fs::write(&path, broken).unwrap();
        assert!(save(&path, &AppConfig::default()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }
}
