use crate::cache::{load_homework_cache, save_homework_cache};
use crate::clients::{ChaoxingClient, KetangpaiClient, YuketangClient};
use crate::config::{load_config, save_config, AppConfig};
use crate::log::{begin_capture, end_capture};
use crate::models::HomeworkItem;
use std::{io, sync::mpsc, thread, time::Instant};

pub type ProgressCallback = Box<dyn Fn(usize, usize, &str) + Send>;
pub const PLATFORMS: [&str; 3] = ["超星", "课堂派", "长江雨课堂"];

pub struct FetchResult {
    pub items: Vec<HomeworkItem>,
    pub log: String,
    pub yuketang_session_expired: bool,
}

#[derive(Clone, Debug)]
pub struct PlatformUpdate {
    pub platform: &'static str,
    pub items: Vec<HomeworkItem>,
    pub message: String,
    pub failed: bool,
    pub skipped: bool,
    pub elapsed_ms: u128,
}

enum Outcome {
    Disabled,
    Success(Vec<HomeworkItem>),
    Failed(io::Error),
}

fn fetch_platform(i: usize, c: &AppConfig) -> io::Result<Outcome> {
    let items = match i {
        0 if c.chaoxing.enabled => {
            let c = &c.chaoxing;
            if c.user.is_empty() || c.password.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "请配置账号",
                ));
            }
            let mut client = ChaoxingClient::new(&c.user, &c.password);
            if !client.login()? {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "登录失败"));
            }
            client.get_homework()?
        }
        1 if c.ketangpai.enabled => {
            let c = &c.ketangpai;
            if c.email.is_empty() || c.password.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "请配置账号",
                ));
            }
            let mut client = KetangpaiClient::new(&c.email, &c.password);
            if !client.login()? {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "登录失败"));
            }
            client.get_homework_for_sync()?
        }
        2 if c.yuketang.enabled => {
            let c = &c.yuketang;
            let client = YuketangClient::new(&c.csrftoken, &c.sessionid, &c.university_id);
            if !client.is_logged_in() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "请扫码登录",
                ));
            }
            client.get_homework_for_sync()?
        }
        _ => return Ok(Outcome::Disabled),
    };
    Ok(Outcome::Success(items))
}

pub fn fetch_all_homework(progress: Option<ProgressCallback>) -> FetchResult {
    let mut done = 0;
    if let Some(cb) = &progress {
        cb(0, 3, "并行获取作业...");
    }
    fetch_streaming(load_config(), load_homework_cache().0, |u| {
        done += 1;
        if let Some(cb) = &progress {
            cb(done, 3, &u.message);
        }
    })
}

/// Publish each platform as soon as it finishes. Failed sources retain their previous
/// snapshot; successful empty results replace it. Disabled sources are removed.
pub fn fetch_streaming(
    config: AppConfig,
    mut all: Vec<HomeworkItem>,
    mut publish: impl FnMut(PlatformUpdate),
) -> FetchResult {
    let (tx, rx) = mpsc::channel();
    let mut log = String::new();
    let mut expired = false;
    let mut any_success = false;
    thread::scope(|scope| {
        for i in 0..PLATFORMS.len() {
            let tx = tx.clone();
            let c = &config;
            scope.spawn(move || {
                let start = Instant::now();
                begin_capture();
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fetch_platform(i, c)))
                        .unwrap_or_else(|_| Err(io::Error::other("同步线程异常")))
                        .unwrap_or_else(Outcome::Failed);
                let _ = tx.send((i, outcome, end_capture(), start.elapsed().as_millis()));
            });
        }
        drop(tx);
        for (i, result, detail, elapsed_ms) in rx {
            let platform = PLATFORMS[i];
            log.push_str(&detail);
            let (failed, skipped, message) = match result {
                Outcome::Disabled => {
                    all.retain(|h| h.platform != platform);
                    (false, true, "未启用".to_string())
                }
                Outcome::Success(items) => {
                    any_success = true;
                    let count = items.len();
                    all.retain(|h| h.platform != platform);
                    all.extend(items);
                    (false, false, format!("已更新 · {count} 项"))
                }
                Outcome::Failed(e) => {
                    expired |= i == 2 && e.kind() == io::ErrorKind::PermissionDenied;
                    (true, false, format!("同步失败，保留缓存：{e}"))
                }
            };
            all.sort_by_key(|h| h.deadline_sort_key());
            log.push_str(&format!("[{platform}] {message} ({elapsed_ms} ms)\n"));
            publish(PlatformUpdate {
                platform,
                items: all
                    .iter()
                    .filter(|h| h.platform == platform)
                    .cloned()
                    .collect(),
                message: format!("{platform} · {message}"),
                failed,
                skipped,
                elapsed_ms,
            });
        }
    });
    if any_success || !config.should_auto_refresh() {
        if let Err(e) = save_homework_cache(&all) {
            log.push_str(&format!("缓存保存失败：{e}\n"));
        }
    }
    FetchResult {
        items: all,
        log,
        yuketang_session_expired: expired,
    }
}

pub fn save_yuketang_session(
    config: &mut AppConfig,
    csrftoken: &str,
    sessionid: &str,
    university_id: &str,
) -> io::Result<()> {
    config.yuketang.csrftoken = csrftoken.to_string();
    config.yuketang.sessionid = sessionid.to_string();
    if !university_id.is_empty() {
        config.yuketang.university_id = university_id.to_string();
    }
    config.yuketang.enabled = true;
    save_config(config)
}
