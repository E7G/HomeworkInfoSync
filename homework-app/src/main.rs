#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod credentials;

use cpui::{App, Appearance, BaseColor, Bitmap, Color, Options, Theme, Ui, Waker};
use homework_core::{
    fetch_streaming, homework_headline_counts, load_config, load_homework_cache, render_qr_png,
    save_config, save_yuketang_session, AppConfig, FetchResult, HomeworkItem, PlatformUpdate,
    Urgency, YuketangClient, PLATFORMS,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

enum Event {
    Platform(PlatformUpdate),
    Done(FetchResult),
    Qr(Vec<u8>),
    Login(Result<Option<AppConfig>, String>),
    PasswordLogin(Result<Option<AppConfig>, String>),
    LoginProgress(String),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum RainSession {
    Missing,
    Unverified,
    Verified,
    Expired,
}

impl RainSession {
    fn from_config(config: &AppConfig) -> Self {
        if config.yuketang.sessionid.is_empty() || config.yuketang.csrftoken.is_empty() {
            Self::Missing
        } else {
            Self::Unverified
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Missing => "未登录",
            Self::Unverified => "已保存会话 · 待验证",
            Self::Verified => "已登录",
            Self::Expired => "会话已失效 · 请重新登录",
        }
    }
}
const FILTERS: [(&str, &str); 4] = [
    ("pending", "待提交"),
    ("all", "全部"),
    ("done", "已提交"),
    ("overdue", "已过期"),
];
const REFRESH_INTERVAL: Duration = Duration::from_secs(300);
struct Dashboard {
    items: Vec<HomeworkItem>,
    config: AppConfig,
    draft: AppConfig,
    page: usize,
    filter: &'static str,
    platform: usize,
    search: String,
    status: String,
    sources: [String; 3],
    failures: [bool; 3],
    finished: usize,
    last_sync: String,
    log: String,
    rx: Option<Receiver<Event>>,
    syncing: bool,
    qr_cancel: Option<Arc<AtomicBool>>,
    qr: Option<Bitmap>,
    qr_status: String,
    rain_session: RainSession,
    password: String,
    remember_password: bool,
    login_started: Option<Instant>,
    first: bool,
    last_attempt: Instant,
    appearance: Appearance,
    auto: bool,
}
impl Dashboard {
    fn new() -> Self {
        let (items, stamp) = load_homework_cache();
        let mut config = load_config();
        let saved_credentials = credentials::load().ok().flatten();
        if let Some((username, _)) = &saved_credentials {
            if config.yuketang.username.is_empty() {
                config.yuketang.username = username.clone();
            }
        }
        let rain_session = RainSession::from_config(&config);
        std::thread::spawn(homework_core::tcaptcha::vision::warmup);
        Self {
            items,
            draft: config.clone(),
            config,
            page: 0,
            filter: "pending",
            platform: 0,
            search: String::new(),
            status: "准备就绪".into(),
            sources: std::array::from_fn(|_| "等待同步".into()),
            failures: [false; 3],
            finished: 0,
            last_sync: stamp
                .map(|x| format!("缓存 {}", x.format("%m-%d %H:%M")))
                .unwrap_or_else(|| "尚无缓存".into()),
            log: String::new(),
            rx: None,
            syncing: false,
            qr_cancel: None,
            qr: None,
            qr_status: String::new(),
            rain_session,
            password: saved_credentials
                .map(|(_, password)| password)
                .unwrap_or_default(),
            remember_password: false,
            login_started: None,
            first: true,
            last_attempt: Instant::now(),
            appearance: Appearance::System,
            auto: true,
        }
    }
    fn refresh(&mut self, wake: Waker) {
        if self.rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.syncing = true;
        self.finished = 0;
        self.failures = [false; 3];
        self.sources = std::array::from_fn(|_| "同步中…".into());
        self.status = "正在并行同步".into();
        self.last_attempt = Instant::now();
        let config = self.config.clone();
        let cached = self.items.clone();
        thread::spawn(move || {
            let result = fetch_streaming(config, cached, |u| {
                let _ = tx.send(Event::Platform(u));
                wake.wake();
            });
            let _ = tx.send(Event::Done(result));
            wake.wake();
        });
    }
    fn poll(&mut self) -> bool {
        let mut events = Vec::new();
        let mut disconnected = false;
        let mut sync_after_login = false;
        if let Some(rx) = &self.rx {
            loop {
                match rx.try_recv() {
                    Ok(e) => events.push(e),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for e in events {
            match e {
                Event::LoginProgress(stage) => {
                    self.qr_status = stage;
                }
                Event::Platform(u) => {
                    self.items.retain(|h| h.platform != u.platform);
                    self.items.extend(u.items);
                    self.items.sort_by_key(|h| h.deadline_sort_key());
                    if let Some(i) = PLATFORMS.iter().position(|p| *p == u.platform) {
                        self.failures[i] = u.failed;
                        if i == 2 && !u.failed && !u.skipped {
                            self.rain_session = RainSession::Verified;
                        }
                        self.sources[i] = if u.failed {
                            "失败 · 保留缓存".into()
                        } else if u.skipped {
                            "未启用".into()
                        } else {
                            format!("已更新 · {} ms", u.elapsed_ms)
                        };
                    }
                    self.finished += 1;
                    self.status = format!("同步中 · {}/3", self.finished);
                }
                Event::Done(r) => {
                    self.items = r.items;
                    self.log = r.log;
                    self.syncing = false;
                    self.rx = None;
                    self.status = if self.failures.iter().any(|x| *x) {
                        "部分同步失败 · 已保留缓存".into()
                    } else {
                        "同步完成".into()
                    };
                    if self.config.should_auto_refresh() && !self.failures.iter().any(|x| *x) {
                        self.last_sync = "本次会话 · 刚刚同步".into();
                    } else if self.failures.iter().any(|x| *x) {
                        self.last_sync = "部分数据可能来自缓存".into();
                    }
                    if r.yuketang_session_expired && self.rain_session != RainSession::Missing {
                        self.rain_session = RainSession::Expired;
                        self.qr_status = "雨课堂会话已失效，已有作业缓存仍保留。".into();
                    }
                }
                Event::Qr(png) => {
                    if self
                        .qr_cancel
                        .as_ref()
                        .is_some_and(|flag| !flag.load(Ordering::Relaxed))
                    {
                        self.qr = Bitmap::from_png(&png).ok();
                        self.qr_status = if self.qr.is_some() {
                            "请用微信或雨课堂 App 扫码，并在手机上确认。".into()
                        } else {
                            "二维码显示失败，请取消后重试。".into()
                        };
                    }
                }
                Event::Login(result) | Event::PasswordLogin(result) => {
                    self.login_started = None;
                    self.qr_cancel = None;
                    self.qr = None;
                    self.rx = None;
                    match result {
                        Ok(Some(c)) => {
                            self.draft.yuketang = c.yuketang.clone();
                            self.config = c;
                            self.rain_session = RainSession::Verified;
                            self.qr_status = "会话已验证并保存，正在同步作业。".into();
                            sync_after_login = true;
                        }
                        Ok(None) => self.qr_status = "扫码已取消，原有会话和缓存未更改。".into(),
                        Err(e) => self.qr_status = e,
                    }
                }
            }
        }
        if disconnected && self.rx.is_some() {
            self.rx = None;
            self.syncing = false;
            if self.qr_cancel.take().is_some() {
                self.qr = None;
                self.qr_status = "登录任务异常退出，请重试。".into();
            }
            self.status = "后台任务已结束".into();
        }
        sync_after_login
    }
    fn login(&mut self, wake: Waker) {
        if self.rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.qr_cancel = Some(Arc::clone(&cancel));
        self.qr = None;
        self.qr_status = "正在连接雨课堂，获取登录二维码…".into();
        let mut cfg = self.config.clone();
        thread::spawn(move || {
            let mut client = YuketangClient::new("", "", &cfg.yuketang.university_id);
            let qr_tx = tx.clone();
            let qr_wake = wake.clone();
            let cancelled = || cancel.load(Ordering::Relaxed);
            let result = (|| {
                if !client
                    .login_qrcode_with_cancel(
                        move |url| {
                            if let Ok(png) = render_qr_png(url) {
                                let _ = qr_tx.send(Event::Qr(png));
                                qr_wake.wake();
                            }
                        },
                        cancelled,
                    )
                    .map_err(|e| e.to_string())?
                {
                    return Ok(None);
                }
                let verification = client.verify_session();
                if cancelled() {
                    return Ok(None);
                }
                verification.map_err(|e| format!("扫码完成，但未能验证课程访问：{e}"))?;
                save_yuketang_session(
                    &mut cfg,
                    client.csrftoken(),
                    client.sessionid(),
                    client.university_id(),
                )
                .map_err(|e| format!("会话验证通过，但保存配置失败：{e}"))?;
                Ok(Some(cfg))
            })();
            let _ = tx.send(Event::Login(result));
            wake.wake();
        });
    }

    fn login_password(&mut self, wake: Waker) {
        if self.rx.is_some() {
            return;
        }
        let username = self.draft.yuketang.username.trim().to_string();
        let password = self.password.clone();
        let remember = self.remember_password;
        if username.is_empty() || password.is_empty() {
            self.qr_status = "请输入手机号/账号和登录密码。".into();
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.login_started = Some(Instant::now());
        self.qr_status = "正在准备登录…".into();
        let mut cfg = self.config.clone();
        let progress_tx = tx.clone();
        let progress_wake = wake.clone();
        let started = Instant::now();
        thread::spawn(move || {
            let mut password = password;
            let result = (|| {
                let mut client = YuketangClient::new("", "", &cfg.yuketang.university_id);
                client
                    .login_password_with_progress(&username, &password, &|stage| {
                        let _ = progress_tx.send(Event::LoginProgress(stage.to_string()));
                        let _ = started;
                        progress_wake.wake();
                    })
                    .map_err(|e| e.to_string())?;
                client.verify_session().map_err(|e| format!("登录成功但会话验证失败：{e}"))?;
                save_yuketang_session(
                    &mut cfg,
                    client.csrftoken(),
                    client.sessionid(),
                    client.university_id(),
                )
                .map_err(|e| format!("会话验证通过但保存失败：{e}"))?;
                cfg.yuketang.username = username.clone();
                if remember {
                    credentials::save(&username, &password)
                        .map_err(|e| format!("会话已保存，但记住密码失败：{e}"))?;
                } else {
                    let _ = credentials::clear();
                }
                credentials::wipe_string(&mut password);
                Ok(Some(cfg))
            })();
            let _ = tx.send(Event::PasswordLogin(result));
            wake.wake();
        });
    }

    fn sidebar(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let (_, pending, _, _) = homework_headline_counts(&self.items);
        let mut page = self.page;
        ui.column()
            .w(200)
            .h_fill()
            .p(14)
            .gap(8)
            .bg(t.surface)
            .children(|ui| {
                ui.row().w_fill().items_center().gap(10).children(|ui| {
                    ui.column()
                        .size(36, 36)
                        .rounded_md()
                        .bg(t.accent)
                        .center()
                        .children(|ui| {
                            ui.icon(cpui::IconName::ClipboardCheck)
                                .size(21)
                                .text_color(Color::hex(0xffffff));
                        });
                    ui.column().gap(2).children(|ui| {
                        ui.text("Homework").font_bold().text_size(17);
                        ui.text("作业同步").muted().text_sm();
                    });
                });
                ui.sidebar_label("工作区");
                ui.sidebar_item(&mut page, 0, "作业总览")
                    .icon(cpui::IconName::Clipboard)
                    .badge(pending);
                ui.sidebar_item(&mut page, 1, "平台设置")
                    .icon(cpui::IconName::Settings);
                ui.sidebar_item(&mut page, 2, "同步日志")
                    .icon(cpui::IconName::FileText);
                ui.separator();
                ui.sidebar_label("同步平台");
                for (i, label) in ["全部平台", "超星 / 学习通", "课堂派", "长江雨课堂"]
                    .into_iter()
                    .enumerate()
                {
                    let n = self
                        .items
                        .iter()
                        .filter(|h| {
                            (i == 0 || h.platform == PLATFORMS[i - 1])
                                && !h.submitted
                                && !h.is_overdue()
                        })
                        .count();
                    let mut selected = if page == 0 { self.platform } else { usize::MAX };
                    if ui.sidebar_item(&mut selected, i, label).badge(n).changed() {
                        self.platform = i;
                        page = 0;
                    }
                }
                ui.spacer();
                ui.column()
                    .w_fill()
                    .p(10)
                    .gap(8)
                    .rounded_md()
                    .bg(t.background)
                    .children(|ui| {
                        ui.text("平台连接").font_semibold().text_sm();
                        for (i, label) in ["超星", "课堂派", "雨课堂"].into_iter().enumerate()
                        {
                            let enabled = [
                                self.config.chaoxing.enabled,
                                self.config.ketangpai.enabled,
                                self.config.yuketang.enabled,
                            ][i];
                            let (status, color) = if self.failures[i] {
                                ("异常", t.danger)
                            } else if !enabled {
                                ("未启用", t.muted_foreground)
                            } else if self.sources[i].starts_with("已更新") {
                                ("已更新", Color::hex(0x16a34a))
                            } else if self.syncing {
                                ("同步中", t.accent)
                            } else {
                                ("已配置", t.muted_foreground)
                            };
                            ui.row().w_fill().items_center().children(|ui| {
                                ui.text(label).text_sm();
                                ui.spacer();
                                ui.text(status).text_sm().text_color(color);
                            });
                        }
                        if self.syncing {
                            ui.progress(self.finished as f64 / 3.0);
                        }
                    });
                ui.separator();
                ui.checkbox(&mut self.auto, "自动同步");
                if ui
                    .select(
                        &mut self.appearance,
                        &[
                            (Appearance::System, "跟随系统"),
                            (Appearance::Light, "浅色模式"),
                            (Appearance::Dark, "深色模式"),
                        ],
                    )
                    .w_fill()
                    .changed()
                {
                    ui.set_appearance(self.appearance);
                }
            });
        self.page = page;
    }
    fn dashboard(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let (_, pending, urgent, done) = homework_headline_counts(&self.items);
        let overdue = self
            .items
            .iter()
            .filter(|h| !h.submitted && h.is_overdue())
            .count();
        ui.row().w_fill().gap(12).children(|ui| {
            for (label, n, color) in [
                ("待提交", pending, t.accent),
                ("6 小时内", urgent, t.danger),
                ("已提交", done, Color::hex(0x16a34a)),
                ("已过期", overdue, t.muted_foreground),
            ] {
                ui.column()
                    .w_fill()
                    .p(14)
                    .gap(6)
                    .rounded_lg()
                    .border(1, t.border)
                    .bg(t.surface)
                    .children(|ui| {
                        ui.text(label).muted().text_sm();
                        ui.text(n).text_size(27).font_semibold().text_color(color);
                    });
            }
        });
        ui.column()
            .fill()
            .bg(t.surface)
            .rounded_lg()
            .border(1, t.border)
            .p(14)
            .gap(10)
            .children(|ui| {
                ui.row().w_fill().items_center().gap(10).children(|ui| {
                    ui.heading(if self.platform == 0 {
                        "全部作业"
                    } else {
                        PLATFORMS[self.platform - 1]
                    });
                    ui.spacer();
                    ui.text_input(&mut self.search)
                        .placeholder("搜索作业、课程")
                        .w(200);
                });
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    for (key, label) in FILTERS {
                        if (if self.filter == key {
                            ui.button(label).primary()
                        } else {
                            ui.button(label).ghost()
                        })
                        .small()
                        .clicked()
                        {
                            self.filter = key;
                        }
                    }
                });
                let search = self.search.to_lowercase();
                let mut rows: Vec<_> = self
                    .items
                    .iter()
                    .filter(|h| {
                        (self.platform == 0 || h.platform == PLATFORMS[self.platform - 1])
                            && (search.is_empty()
                                || h.title.to_lowercase().contains(&search)
                                || h.course.to_lowercase().contains(&search))
                            && match self.filter {
                                "pending" => !h.submitted && !h.is_overdue(),
                                "done" => h.submitted,
                                "overdue" => !h.submitted && h.is_overdue(),
                                _ => true,
                            }
                    })
                    .collect();
                rows.sort_by_key(|h| h.deadline_sort_key());
                ui.row()
                    .w_fill()
                    .items_center()
                    .px(8)
                    .gap(10)
                    .children(|ui| {
                        ui.text(format!("作业名称 · {} 项", rows.len()))
                            .muted()
                            .text_sm()
                            .w_fill();
                        ui.text("截止时间").muted().text_sm().w(138);
                        ui.text("状态").muted().text_sm().w(88);
                        ui.text("操作").muted().text_sm().w(64);
                    });
                ui.separator();
                if rows.is_empty() {
                    ui.column().fill().center().gap(12).children(|ui| {
                        ui.icon(cpui::IconName::ClipboardCheck)
                            .size(36)
                            .text_color(t.muted_foreground);
                        ui.heading(if self.syncing {
                            "正在获取最新作业…"
                        } else {
                            "暂无符合条件的作业"
                        });
                        ui.text("可切换筛选条件，或检查平台登录设置。").muted();
                    });
                } else {
                    ui.list(rows.len()).row_height(76).fill().show(|ui, i| {
                        let h = rows[i];
                        let color = if h.submitted {
                            Color::hex(0x16a34a)
                        } else {
                            match h.urgency() {
                                Urgency::Overdue | Urgency::Urgent => t.danger,
                                Urgency::Soon => t.accent,
                                _ => t.muted_foreground,
                            }
                        };
                        ui.column().fill().gap(0).children(|ui| {
                            ui.row()
                                .w_fill()
                                .h(73)
                                .items_center()
                                .px(8)
                                .gap(10)
                                .children(|ui| {
                                    ui.column().w_fill().gap(5).children(|ui| {
                                        ui.text(&h.title).font_semibold().w_fill().truncate();
                                        ui.text(format!("{} · {}", h.platform, h.course))
                                            .muted()
                                            .text_sm()
                                            .w_fill()
                                            .truncate();
                                    });
                                    ui.column().w(138).gap(5).children(|ui| {
                                        ui.text(h.deadline_display()).text_sm();
                                        ui.text(h.remain_text().unwrap_or_default())
                                            .muted()
                                            .text_sm();
                                    });
                                    ui.column().w(88).children(|ui| {
                                        ui.text(if h.submitted {
                                            "已提交"
                                        } else {
                                            h.urgency().label()
                                        })
                                        .font_medium()
                                        .text_sm()
                                        .text_color(color);
                                    });
                                    ui.column().w(64).children(|ui| {
                                        if !h.url.is_empty() {
                                            if ui
                                                .button("打开")
                                                .icon_end(cpui::IconName::ArrowUpRight)
                                                .small()
                                                .ghost()
                                                .clicked()
                                            {
                                                open_link(&h.url);
                                            }
                                        } else {
                                            ui.text("—").muted().text_sm();
                                        }
                                    });
                                });
                            ui.separator();
                        });
                    });
                }
            });
    }

    fn settings(&mut self, ui: &mut Ui<'_>) {
        ui.scroll().fill().gap(12).children(|ui| {
            ui.card().children(|ui| {
                ui.heading("超星 / 学习通");
                ui.checkbox(&mut self.draft.chaoxing.enabled, "启用超星");
                ui.text_input(&mut self.draft.chaoxing.user)
                    .placeholder("账号")
                    .w_fill();
                ui.text_input(&mut self.draft.chaoxing.password)
                    .placeholder("密码")
                    .password()
                    .w_fill();
            });
            ui.card().children(|ui| {
                ui.heading("课堂派");
                ui.checkbox(&mut self.draft.ketangpai.enabled, "启用课堂派");
                ui.text_input(&mut self.draft.ketangpai.email)
                    .placeholder("邮箱 / 账号")
                    .w_fill();
                ui.text_input(&mut self.draft.ketangpai.password)
                    .placeholder("密码")
                    .password()
                    .w_fill();
            });
            ui.card().children(|ui| {
                ui.heading("长江雨课堂");
                ui.checkbox(&mut self.draft.yuketang.enabled, "启用雨课堂");
                ui.text(self.rain_session.label()).muted();
                ui.text_input(&mut self.draft.yuketang.username)
                    .placeholder("手机号 / 雨课堂账号")
                    .w_fill();
                ui.text_input(&mut self.password)
                    .placeholder("雨课堂登录密码")
                    .password()
                    .w_fill();
                ui.checkbox(&mut self.remember_password, "记住密码（DPAPI 加密保存）");
                if ui
                    .button("账号密码登录")
                    .primary()
                    .disabled(self.rx.is_some())
                    .clicked()
                {
                    self.login_password(ui.waker());
                }
                if ui
                    .button("微信扫码登录")
                    .primary()
                    .disabled(self.rx.is_some())
                    .clicked()
                {
                    self.login(ui.waker());
                }
                if let Some(cancel) = &self.qr_cancel {
                    if ui.button("取消扫码").disabled(cancel.load(Ordering::Relaxed)).clicked() {
                        cancel.store(true, Ordering::Relaxed);
                        self.qr = None;
                        self.qr_status = "正在取消…".into();
                    }
                }
                if let Some(qr) = &self.qr {
                    ui.image(qr).size(220, 220);
                }
                if let Some(started) = self.login_started {
                    ui.text(format!(
                        "{} · 用时 {:.1} 秒",
                        self.qr_status,
                        started.elapsed().as_secs_f32()
                    ))
                    .muted();
                } else {
                    ui.text(&self.qr_status).muted();
                }
                ui.text("账号密码登录无需 WebView：内置防水墙求解与 RSA 加密，成功后自动保存会话。首次使用需加载识别模型，稍后会自动缓存加速。")
                    .muted()
                    .text_sm();
            });
            if ui
                .button("保存配置并同步")
                .primary()
                .disabled(self.rx.is_some())
                .clicked()
            {
                match save_config(&self.draft) {
                    Ok(()) => {
                        if self.config.chaoxing.user != self.draft.chaoxing.user {
                            self.items.retain(|h| h.platform != PLATFORMS[0]);
                        }
                        if self.config.ketangpai.email != self.draft.ketangpai.email {
                            self.items.retain(|h| h.platform != PLATFORMS[1]);
                        }
                        if self.config.yuketang.sessionid != self.draft.yuketang.sessionid {
                            self.items.retain(|h| h.platform != PLATFORMS[2]);
                        }
                        self.config = self.draft.clone();
                        self.page = 0;
                        self.refresh(ui.waker());
                    }
                    Err(e) => self.status = format!("保存失败：{e}"),
                }
            }
            ui.text(homework_core::config_path().display())
                .muted()
                .text_sm();
        });
    }
}
impl App for Dashboard {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if self.poll() {
            self.refresh(ui.waker());
        }
        if self.first {
            self.first = false;
            let wake = ui.waker();
            thread::spawn(move || loop {
                thread::sleep(Duration::from_secs(30));
                wake.wake();
            });
            if self.config.should_auto_refresh() {
                self.refresh(ui.waker());
            }
        }
        if self.auto
            && self.rx.is_none()
            && self.config.should_auto_refresh()
            && self.last_attempt.elapsed() >= REFRESH_INTERVAL
        {
            self.refresh(ui.waker());
        }
        let t = ui.theme();
        ui.row().fill().gap(0).children(|ui| {
            self.sidebar(ui);
            ui.column().fill().p(22).gap(16).children(|ui| {
                ui.row().w_fill().items_center().gap(12).children(|ui| {
                    ui.column().w_fill().gap(5).children(|ui| {
                        ui.title(["作业总览", "平台设置", "同步日志"][self.page.min(2)]);
                        ui.text(
                            [
                                "专注当前任务，掌握所有课程的截止时间。",
                                "管理各平台账号和登录凭证。",
                                "查看每个平台的请求状态及同步耗时。",
                            ][self.page.min(2)],
                        )
                        .muted()
                        .text_sm();
                    });
                    if ui
                        .button(if self.syncing {
                            "同步中…"
                        } else {
                            "立即同步"
                        })
                        .primary()
                        .disabled(self.rx.is_some())
                        .clicked()
                    {
                        self.refresh(ui.waker());
                    }
                });
                match self.page {
                    0 => self.dashboard(ui),
                    1 => self.settings(ui),
                    _ => {
                        ui.column()
                            .fill()
                            .p(16)
                            .gap(12)
                            .rounded_lg()
                            .bg(t.surface)
                            .border(1, t.border)
                            .children(|ui| {
                                ui.heading("本次同步记录");
                                ui.separator();
                                ui.scroll().fill().gap(6).children(|ui| {
                                    if self.log.is_empty() {
                                        ui.text("暂无同步日志").muted();
                                    }
                                    for line in self.log.lines() {
                                        ui.text(line).text_sm().w_fill();
                                    }
                                });
                            });
                    }
                }
                ui.row().w_fill().items_center().gap(10).children(|ui| {
                    ui.icon(if self.syncing {
                        cpui::IconName::Cloud
                    } else {
                        cpui::IconName::Check
                    })
                    .size(14)
                    .text_color(t.accent);
                    ui.text(&self.status).text_sm().muted();
                    ui.spacer();
                    ui.text(&self.last_sync).text_sm().muted();
                });
            });
        });
    }
}
fn open_link(url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    #[cfg(windows)]
    {
        use std::{ffi::OsStr, os::windows::ffi::OsStrExt};

        // Use the ShellExecuteEx API directly instead of starting rundll32.exe.
        // SEE_MASK_NO_CONSOLE prevents a console window if the registered URL
        // handler happens to be a console-subsystem application.
        #[repr(C)]
        struct ShellExecuteInfoW {
            cb_size: u32,
            f_mask: u32,
            hwnd: *mut std::ffi::c_void,
            lp_verb: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show: i32,
            h_inst_app: *mut std::ffi::c_void,
            lp_id_list: *mut std::ffi::c_void,
            lp_class: *const u16,
            hkey_class: *mut std::ffi::c_void,
            dw_hot_key: u32,
            h_icon: *mut std::ffi::c_void,
            h_process: *mut std::ffi::c_void,
        }

        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
        }

        let verb: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let file: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
        let mut info = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: 0x0000_8400, // SEE_MASK_NO_CONSOLE | SEE_MASK_FLAG_NO_UI
            hwnd: std::ptr::null_mut(),
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: std::ptr::null(),
            lp_directory: std::ptr::null(),
            n_show: 1, // SW_SHOWNORMAL
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            h_icon: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };

        unsafe {
            let _ = ShellExecuteExW(&mut info);
        }
    }
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
}
fn main() -> Result<(), cpui::Error> {
    let accent = Color::hex(0x4169e1);
    let tune = |t: Theme| {
        t.with_base_color(BaseColor::Slate)
            .with_accent(accent)
            .with_radius(8.0)
    };
    cpui::run(
        Options::new("Homework Sync")
            .size(1120, 740)
            .min_size(880, 560)
            .themes(tune(Theme::light()), tune(Theme::dark())),
        Dashboard::new(),
    )
}
