use serde::{Deserialize, Serialize};
use std::collections::HashSet;
#[cfg(not(windows))]
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChaoxingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KetangpaiConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YuketangConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Login identifier (phone number or Rain Classroom account).
    #[serde(default)]
    pub username: String,
    /// Only persisted inside the Windows DPAPI envelope when explicitly remembered.
    #[serde(skip)]
    pub password: String,
    #[serde(default)]
    pub csrftoken: String,
    #[serde(default)]
    pub sessionid: String,
    #[serde(default = "default_university_id")]
    pub university_id: String,
}

fn default_university_id() -> String {
    "3078".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub chaoxing: ChaoxingConfig,
    #[serde(default)]
    pub ketangpai: KetangpaiConfig,
    #[serde(default)]
    pub yuketang: YuketangConfig,
}

impl Default for YuketangConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            username: String::new(),
            password: String::new(),
            csrftoken: String::new(),
            sessionid: String::new(),
            university_id: default_university_id(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            chaoxing: ChaoxingConfig::default(),
            ketangpai: KetangpaiConfig::default(),
            yuketang: YuketangConfig::default(),
        }
    }
}

pub enum PlatformConfig {
    Chaoxing(ChaoxingConfig),
    Ketangpai(KetangpaiConfig),
    Yuketang(YuketangConfig),
}

pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn push_config_candidates(paths: &mut Vec<PathBuf>, start: &Path) {
    let mut dir = start.to_path_buf();
    paths.push(dir.join("config.json"));
    for _ in 0..8 {
        if !dir.pop() {
            break;
        }
        paths.push(dir.join("config.json"));
    }
}

fn config_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(env) = std::env::var_os("HOMEWORK_CONFIG") {
        paths.push(PathBuf::from(env));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            push_config_candidates(&mut paths, dir);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_config_candidates(&mut paths, &cwd);
    }
    paths.push(app_dir().join("config.json"));

    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// First existing `config.json` on the search path, if any.
pub fn resolve_config_path() -> Option<PathBuf> {
    config_candidates().into_iter().find(|p| p.is_file())
}

/// Path used for load/save: existing file, or `config.json` next to the executable.
pub fn config_path() -> PathBuf {
    resolve_config_path().unwrap_or_else(|| app_dir().join("config.json"))
}

pub fn load_config() -> AppConfig {
    load_config_checked().unwrap_or_default()
}

pub fn load_desktop_config() -> std::io::Result<(AppConfig, Option<String>)> {
    #[cfg(windows)]
    return windows_storage::load_and_migrate(&config_path());
    #[cfg(not(windows))]
    load_config_checked().map(|config| (config, None))
}

fn load_config_checked() -> std::io::Result<AppConfig> {
    let Some(path) = resolve_config_path() else {
        return Ok(AppConfig::default());
    };
    #[cfg(windows)]
    return windows_storage::read(&path).map(|(config, _encrypted)| config);
    #[cfg(not(windows))]
    serde_json::from_str(&fs::read_to_string(path)?).map_err(std::io::Error::other)
}

pub fn save_config(cfg: &AppConfig) -> std::io::Result<()> {
    let path = config_path();
    #[cfg(windows)]
    return windows_storage::save(&path, cfg);
    #[cfg(not(windows))]
    {
        let text = serde_json::to_string_pretty(cfg).map_err(std::io::Error::other)?;
        fs::write(path, text)
    }
}

#[cfg(windows)]
#[path = "config_windows.rs"]
mod windows_storage;

impl AppConfig {
    pub fn should_auto_refresh(&self) -> bool {
        if self.chaoxing.enabled
            && !self.chaoxing.user.is_empty()
            && !self.chaoxing.password.is_empty()
        {
            return true;
        }
        if self.ketangpai.enabled
            && !self.ketangpai.email.is_empty()
            && !self.ketangpai.password.is_empty()
        {
            return true;
        }
        if self.yuketang.enabled
            && !self.yuketang.csrftoken.is_empty()
            && !self.yuketang.sessionid.is_empty()
        {
            return true;
        }
        false
    }
}
