use crate::clients::UA;
use crate::models::HomeworkItem;
use chrono::{DateTime, Duration, Local, NaiveDateTime};
use futures_util::{SinkExt, StreamExt};
use reqwest::blocking::Client;
use reqwest_cookie_store::CookieStoreMutex;
use serde_json::Value;
use std::io;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::runtime::Runtime;
use tokio_tungstenite::{
    connect_async, tungstenite::client::IntoClientRequest, tungstenite::Message,
};

/// Parse API numeric fields that may be JSON numbers or numeric strings.
fn json_int(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .or_else(|| v.as_bool().map(i64::from))
}

/// Stringify an ID field that may arrive as a JSON number or string.
///
/// The login WebSocket sends `UserID` as a bare number (e.g. `54804515`), so
/// `as_str()` alone yields `None`; the `/pc/web_login` body would then carry a
/// null `UserID` and fail to issue a session.
fn value_to_id_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_timestamp_positive(v: Option<&Value>) -> bool {
    json_int(v).is_some_and(|n| n > 0)
}

/// Student submission state for learn-log homework (`actype=5` activities).
///
/// Aligns with [Raincourse `WorkStatus`](https://github.com/aglorice/Raincourse/blob/master/utils/schema.py):
/// `0`/`1` = not submitted, `2`/`3` = graded, `5` = committed, `6` = absent.
///
/// `status == 5` alone is not enough: partial answers are autosaved with `status` 5 but no
/// final submit timestamp (web UI treats submission as `!!problem.user.submit_time`).
fn yuketang_is_submitted(act: &Value) -> bool {
    match json_int(act.get("status")) {
        Some(2 | 3) => true,
        Some(5) => yuketang_has_final_submit(act),
        _ => false,
    }
}

fn yuketang_has_final_submit(act: &Value) -> bool {
    if act.get("is_submitted").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    for key in ["submit_time", "submitTime", "commit_time", "commitTime"] {
        if json_timestamp_positive(act.get(key)) {
            return true;
        }
    }
    if let Some(user) = act.get("user") {
        if json_timestamp_positive(user.get("submit_time"))
            || json_timestamp_positive(user.get("submitTime"))
        {
            return true;
        }
    }
    false
}

pub struct YuketangClient {
    csrftoken: String,
    sessionid: String,
    university_id: String,
    client: Client,
    jar: Arc<CookieStoreMutex>,
    logged_in: bool,
}

impl YuketangClient {
    const PLATFORM: &'static str = "长江雨课堂";
    pub const SESSION_EXPIRED_MSG: &'static str = "凭证已过期，请重新登录";
    pub const LOGIN_URL: &'static str = "https://changjiang.yuketang.cn/web";

    pub fn new(csrftoken: &str, sessionid: &str, university_id: &str) -> Self {
        let jar = Arc::new(CookieStoreMutex::default());
        let client = Client::builder()
            .user_agent(UA)
            .https_only(true)
            .timeout(StdDuration::from_secs(15))
            .cookie_provider(Arc::clone(&jar))
            .build()
            .expect("http client");
        let logged_in = !csrftoken.is_empty() && !sessionid.is_empty();
        Self {
            csrftoken: csrftoken.to_string(),
            sessionid: sessionid.to_string(),
            university_id: university_id.to_string(),
            client,
            jar,
            logged_in,
        }
    }

    pub fn csrftoken(&self) -> &str {
        &self.csrftoken
    }

    pub fn sessionid(&self) -> &str {
        &self.sessionid
    }

    pub fn university_id(&self) -> &str {
        &self.university_id
    }

    pub fn is_logged_in(&self) -> bool {
        self.logged_in
    }

    /// Fetch the deployment's `university_id` for the current custom-host portal.
    ///
    /// Regional/cloud deployments (e.g. `changjiang.yuketang.cn`) scope the
    /// login to a tenant `university_id` rather than the main-site flow, so the
    /// value is discovered before the `/pc/web_login` exchange.
    fn fetch_university_id(&self) -> Option<String> {
        let now = Local::now().timestamp_millis();
        let url = format!(
            "https://changjiang.yuketang.cn/edu_admin/get_custom_university_info/?current=1&_={now}"
        );
        let resp = self.client.get(url).send().ok()?;
        let data: Value = resp.json().ok()?;
        data.pointer("/data/university_id")
            .map(|v| v.to_string().trim_matches('"').to_string())
            .filter(|s| !s.is_empty() && s != "null")
    }

    /// Authenticate with the phone number / Rain Classroom password flow.
    ///
    /// The password is used only for this call and is never written to AppConfig.
    #[cfg(feature = "desktop-tcaptcha")]
    pub fn login_password(&mut self, username: &str, password: &str) -> io::Result<bool> {
        self.login_password_with_progress(username, password, &|_| {})
    }

    /// Same flow with a callback that reports the current stage to the UI.
    #[cfg(feature = "desktop-tcaptcha")]
    pub fn login_password_with_progress(
        &mut self,
        username: &str,
        password: &str,
        progress: &dyn Fn(&str),
    ) -> io::Result<bool> {
        let username = username.trim();
        if username.is_empty() || password.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "请输入手机号/账号和雨课堂登录密码",
            ));
        }

        let result = crate::tcaptcha::login_password_with_progress(username, password, &|stage| {
            progress(stage)
        })
        .map_err(io::Error::other)?;
        if !result.success {
            let detail = if result.msg.trim().is_empty() {
                format!("服务端状态码 {}", result.status_code)
            } else {
                result.msg.trim().to_string()
            };
            crate::hw_log!("[长江雨课堂] 账号密码登录失败：{detail}");
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, detail));
        }
        if result.csrftoken.is_empty() || result.sessionid.is_empty() {
            crate::hw_log!("[长江雨课堂] 登录成功响应未包含完整会话凭证");
            return Err(io::Error::other("登录响应缺少会话凭证"));
        }

        self.csrftoken = result.csrftoken;
        self.sessionid = result.sessionid;
        self.university_id = self
            .fetch_university_id()
            .filter(|s| s.parse::<i64>().is_ok_and(|n| n > 0))
            .unwrap_or_else(|| self.university_id.clone());
        self.logged_in = true;
        crate::hw_log!("[长江雨课堂] 手机号密码登录成功，凭证已就绪");
        Ok(true)
    }

    fn api_headers(&self, classroom_id: &str) -> Vec<(&'static str, String)> {
        let cookie = if classroom_id.is_empty() {
            format!(
                "csrftoken={}; sessionid={}; university_id={}; platform_id=3",
                self.csrftoken, self.sessionid, self.university_id
            )
        } else {
            format!(
                "csrftoken={}; sessionid={}; classroom_id={}; classroomId={}; university_id={}; platform_id=3",
                self.csrftoken, self.sessionid, classroom_id, classroom_id, self.university_id
            )
        };
        let mut headers = vec![
            ("X-Csrftoken", self.csrftoken.clone()),
            ("xtbz", "ykt".to_string()),
            ("xt-agent", "web".to_string()),
            ("Referer", "https://changjiang.yuketang.cn/".to_string()),
            ("Cookie", cookie),
        ];
        if !classroom_id.is_empty() {
            headers.push(("classroom-id", classroom_id.to_string()));
        }
        headers
    }

    pub fn login_qrcode<F>(&mut self, on_qrcode: F) -> io::Result<bool>
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        self.login_qrcode_with_cancel(on_qrcode, || false)
    }

    pub fn login_qrcode_with_cancel<F, C>(&mut self, on_qrcode: F, cancelled: C) -> io::Result<bool>
    where
        F: Fn(&str) + Send + Sync + 'static,
        C: Fn() -> bool,
    {
        if cancelled() {
            return Ok(false);
        }
        let rt = Runtime::new().map_err(io::Error::other)?;
        let login_data = rt.block_on(async {
            let mut request = "wss://changjiang.yuketang.cn/wsapp/"
                .into_client_request()
                .map_err(io::Error::other)?;
            request.headers_mut().insert(
                "Origin",
                "https://changjiang.yuketang.cn"
                    .parse()
                    .expect("static origin"),
            );
            let connect = tokio::time::timeout(StdDuration::from_secs(15), connect_async(request));
            tokio::pin!(connect);
            let (ws, _) = loop {
                if cancelled() {
                    return Ok(None);
                }
                if let Ok(result) =
                    tokio::time::timeout(StdDuration::from_millis(250), &mut connect).await
                {
                    break result
                        .map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::TimedOut,
                                "连接雨课堂超时，请检查网络后重试",
                            )
                        })?
                        .map_err(|_| {
                            io::Error::other("无法连接雨课堂扫码服务，请检查网络或使用官网")
                        })?;
                }
            };
            let (mut write, mut read) = ws.split();

            write
                .send(Message::Text(
                    serde_json::json!({
                        "op": "requestlogin",
                        "role": "web",
                        "version": 1.4,
                        "type": "qrcode",
                        "from": "web",
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .map_err(|_| io::Error::other("发送扫码登录请求失败，请重试"))?;

            let deadline = tokio::time::Instant::now() + StdDuration::from_secs(120);
            let qr_deadline = tokio::time::Instant::now() + StdDuration::from_secs(15);
            let mut has_qr = false;
            loop {
                if cancelled() {
                    return Ok(None);
                }
                let remaining = (if has_qr { deadline } else { qr_deadline })
                    .saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    let message = if has_qr {
                        "二维码已过期，请重新生成并在微信中确认"
                    } else {
                        "雨课堂未返回二维码，请重试或打开官网"
                    };
                    return Err(io::Error::new(io::ErrorKind::TimedOut, message));
                }
                let Ok(msg) =
                    tokio::time::timeout(remaining.min(StdDuration::from_millis(250)), read.next())
                        .await
                else {
                    continue;
                };
                let text = match msg {
                    // The server periodically sends Ping/Pong/Binary keep-alive
                    // frames; ignore them and keep waiting for the scan rather
                    // than treating them as a failure. Reply to Ping so the
                    // connection stays open.
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = write.send(Message::Pong(payload)).await;
                        continue;
                    }
                    Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Frame(_))) => continue,
                    // Close frame, stream end, or a transport error: stop.
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        return Err(io::Error::other("雨课堂扫码连接已断开，请重新生成二维码"));
                    }
                };
                let Ok(data) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(url) = data
                    .get("qrcode")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    has_qr = true;
                    on_qrcode(url);
                }
                if let Some(login) = QrLoginResult::from_message(&data)? {
                    return Ok(Some(login));
                }
            }
        })?;
        let Some(login_data) = login_data else {
            return Ok(false);
        };
        if cancelled() {
            return Ok(false);
        }

        self.university_id = self
            .fetch_university_id()
            .filter(|s| s.parse::<i64>().is_ok_and(|n| n > 0))
            .unwrap_or_else(|| self.university_id.clone());
        if cancelled() {
            return Ok(false);
        }

        // The WeChat scan login session is issued by `/pc/web_login`, which
        // exchanges the WebSocket `UserID`/`Auth` for csrftoken/sessionid
        // cookies. The cloud portal's `wx-qr-login` component posts exactly
        // this body (`host_name` + `no_loading` included). By contrast,
        // `verify-origin-system-bind` only reports `bind_status` for the
        // account-binding/registration flow and never sets credentials, so it
        // cannot complete a scan login.
        let body = serde_json::json!({
            "UserID": login_data.user_id,
            "Auth": login_data.auth,
            "host_name": "changjiang.yuketang.cn",
            "no_loading": true,
        });
        let resp = self
            .client
            .post("https://changjiang.yuketang.cn/pc/web_login")
            .header("Content-Type", "application/json")
            .header("Origin", "https://changjiang.yuketang.cn")
            .header("Referer", "https://changjiang.yuketang.cn/")
            .body(body.to_string())
            .send()
            .map_err(|_| io::Error::other("扫码后未能连接雨课堂获取会话，请检查网络后重试"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(io::Error::other(format!(
                "雨课堂未签发会话（HTTP {status}），请重新扫码"
            )));
        }
        self.load_cookies_from_response(&resp);

        if self.csrftoken.is_empty() || self.sessionid.is_empty() {
            self.load_cookies_from_jar();
        }
        if self.csrftoken.is_empty() || self.sessionid.is_empty() {
            return Err(io::Error::other(
                "扫码已确认，但雨课堂未返回完整会话，请重新扫码",
            ));
        }
        if cancelled() {
            return Ok(false);
        }
        self.logged_in = true;
        Ok(true)
    }

    /// Read csrftoken/sessionid out of the `/pc/web_login` response's
    /// `Set-Cookie` headers.
    ///
    /// The cloud deployment issues credentials with domain/path attributes that
    /// reqwest's cookie jar scopes away from the request URL, so the jar can end
    /// up empty. Parsing the raw headers captures every cookie regardless of
    /// attributes.
    fn load_cookies_from_response(&mut self, resp: &reqwest::blocking::Response) {
        for value in resp.headers().get_all(reqwest::header::SET_COOKIE) {
            let Ok(text) = value.to_str() else {
                continue;
            };
            let Some(pair) = text.split(';').next() else {
                continue;
            };
            let Some((name, val)) = pair.split_once('=') else {
                continue;
            };
            match name.trim() {
                "csrftoken" => self.csrftoken = val.trim().to_string(),
                "sessionid" => self.sessionid = val.trim().to_string(),
                "university_id" => self.university_id = val.trim().to_string(),
                _ => {}
            }
        }
    }

    /// Read csrftoken/sessionid/university_id out of the shared cookie jar.
    ///
    /// `reqwest::Response::cookies()` only exposes the final hop's `Set-Cookie`
    /// headers, so credentials issued during a 302 redirect are lost. Iterating
    /// the store directly captures every cookie set across the redirect chain,
    /// regardless of each cookie's path/domain attributes.
    fn load_cookies_from_jar(&mut self) {
        let Ok(store) = self.jar.lock() else {
            return;
        };
        for cookie in store.iter_unexpired() {
            match cookie.name() {
                "csrftoken" => self.csrftoken = cookie.value().to_string(),
                "sessionid" => self.sessionid = cookie.value().to_string(),
                "university_id" => self.university_id = cookie.value().to_string(),
                _ => {}
            }
        }
    }

    fn parse_timestamp(ts: Option<&Value>) -> Option<NaiveDateTime> {
        let raw = ts?
            .as_i64()
            .or_else(|| ts.and_then(|v| v.as_str()?.parse().ok()))?;
        let val = if raw > 1_000_000_000_000 {
            raw / 1000
        } else {
            raw
        };
        DateTime::from_timestamp(val, 0).map(|dt| dt.with_timezone(&Local).naive_local())
    }

    fn check_http_status(status: reqwest::StatusCode) -> io::Result<()> {
        if status == reqwest::StatusCode::UNAUTHORIZED {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                Self::SESSION_EXPIRED_MSG,
            ))
        } else if !status.is_success() {
            Err(io::Error::other(format!(
                "雨课堂请求失败（HTTP {}）",
                status.as_u16()
            )))
        } else {
            Ok(())
        }
    }

    fn check_api_body(data: &Value) -> io::Result<()> {
        match json_int(data.get("errcode")) {
            Some(code) if code == 401 || (401000..402000).contains(&code) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                Self::SESSION_EXPIRED_MSG,
            )),
            Some(code) if code != 0 => Err(io::Error::other(format!("雨课堂返回错误（{code}）"))),
            _ => Ok(()),
        }
    }

    /// Check that the newly exchanged cookies can actually read the course list,
    /// including for a valid user with no active classes.
    pub fn verify_session(&self) -> io::Result<()> {
        self.get_courses().map(|_| ())
    }

    fn get_courses(&self) -> io::Result<Vec<YktCourse>> {
        let url = "https://changjiang.yuketang.cn/v2/api/web/courses/list?identity=2";
        let mut req = self.client.get(url);
        for (k, v) in self.api_headers("") {
            req = req.header(k, v);
        }
        let resp = req.send().map_err(io::Error::other)?;
        Self::check_http_status(resp.status())?;
        let data: Value = resp.json().map_err(io::Error::other)?;
        Self::check_api_body(&data)?;
        let now = Local::now().naive_local();
        let mut courses = Vec::new();
        let list = data
            .pointer("/data/list")
            .and_then(|v| v.as_array())
            .ok_or_else(|| io::Error::other("雨课堂课程列表格式异常"))?;
        for item in list {
            let course_info = item.get("course");
            let classroom_id = item
                .get("classroom_id")
                .map(|v| v.to_string().trim_matches('"').to_string())
                .filter(|s| !s.is_empty());
            let (Some(course_info), Some(classroom_id)) = (course_info, classroom_id) else {
                continue;
            };
            if let Some(end_time) = item.get("end_time").or_else(|| course_info.get("end_time")) {
                if let Some(end_dt) = Self::parse_timestamp(Some(end_time)) {
                    if end_dt < now {
                        continue;
                    }
                }
            }
            if let Some(course_time) = item.get("time") {
                if let Some(start_dt) = Self::parse_timestamp(Some(course_time)) {
                    if (now - start_dt).num_days() > 180 {
                        continue;
                    }
                }
            }
            let course_name = course_info
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("未知课程")
                .to_string();
            courses.push(YktCourse {
                course_name,
                classroom_id,
            });
        }
        crate::hw_log!("[长江雨课堂] 获取到 {} 门课程", courses.len());
        Ok(courses)
    }

    pub fn get_homework(&self) -> io::Result<Vec<HomeworkItem>> {
        self.fetch_homework(false)
    }

    /// Treat a partial result as a failure so a sync client can retain its cache.
    pub fn get_homework_for_sync(&self) -> io::Result<Vec<HomeworkItem>> {
        self.fetch_homework(true)
    }

    fn fetch_homework(&self, require_complete: bool) -> io::Result<Vec<HomeworkItem>> {
        let mut homework = Vec::new();
        let results = crate::clients::parallel_map(
            self.get_courses()?,
            |course| -> io::Result<Vec<HomeworkItem>> {
                let mut homework = Vec::new();
                let url = format!(
                "https://changjiang.yuketang.cn/v2/api/web/logs/learn/{}?actype=5&page=0&offset=50&sort=-1",
                course.classroom_id
            );
                let mut req = self.client.get(&url);
                for (k, v) in self.api_headers(&course.classroom_id) {
                    req = req.header(k, v);
                }
                let resp = match req.send() {
                    Ok(r) => r,
                    Err(e) if require_complete => return Err(io::Error::other(e)),
                    Err(e) => {
                        crate::hw_log!(
                            "[长江雨课堂] 获取课程 '{}' 作业时出错: {e}",
                            course.course_name
                        );
                        return Ok(Vec::new());
                    }
                };
                if let Err(e) = Self::check_http_status(resp.status()) {
                    if require_complete {
                        return Err(e);
                    }
                    return Ok(Vec::new());
                }
                let data: Value = match resp.json() {
                    Ok(v) => v,
                    Err(e) if require_complete => return Err(io::Error::other(e)),
                    Err(e) => {
                        crate::hw_log!(
                            "[长江雨课堂] 获取课程 '{}' 作业时出错: {e}",
                            course.course_name
                        );
                        return Ok(Vec::new());
                    }
                };
                if let Err(e) = Self::check_api_body(&data) {
                    return if require_complete {
                        Err(e)
                    } else {
                        Ok(Vec::new())
                    };
                }
                let Some(activities) = data.pointer("/data/activities").and_then(Value::as_array)
                else {
                    return if require_complete {
                        Err(io::Error::other("雨课堂作业列表格式异常"))
                    } else {
                        Ok(Vec::new())
                    };
                };
                for act in activities {
                    let submitted = yuketang_is_submitted(act);
                    let title = act
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("未知作业")
                        .to_string();
                    let courseware_id = act
                        .get("courseware_id")
                        .map(|v| v.to_string().trim_matches('"').to_string())
                        .unwrap_or_default();
                    let mut deadline = Self::parse_timestamp(act.get("end_time"))
                        .or_else(|| Self::parse_timestamp(act.get("close_time")))
                        .or_else(|| Self::parse_timestamp(act.get("deadline")));
                    if deadline.is_none() {
                        if let (Some(begin), Some(duration)) = (
                            Self::parse_timestamp(act.get("begin_time")),
                            act.get("duration").and_then(|v| v.as_i64()),
                        ) {
                            deadline = begin.checked_add_signed(Duration::seconds(duration));
                        }
                    }
                    if submitted
                        && deadline
                            .map(|d| d < Local::now().naive_local())
                            .unwrap_or(false)
                    {
                        continue;
                    }
                    let url = if courseware_id.is_empty() {
                        format!(
                            "https://changjiang.yuketang.cn/v2/web/studentLog/{}",
                            course.classroom_id
                        )
                    } else {
                        format!(
                            "https://changjiang.yuketang.cn/v2/web/trans/{}/{}?status=1",
                            course.classroom_id, courseware_id
                        )
                    };
                    homework.push(HomeworkItem {
                        title,
                        course: course.course_name.clone(),
                        deadline,
                        platform: Self::PLATFORM.to_string(),
                        submitted,
                        url,
                    });
                }
                Ok(homework)
            },
        );
        for result in results {
            homework.extend(result?);
        }
        crate::hw_log!("[长江雨课堂] 共获取到 {} 项作业", homework.len());
        Ok(homework)
    }
}

struct QrLoginResult {
    user_id: String,
    auth: String,
}

impl QrLoginResult {
    fn from_message(data: &Value) -> io::Result<Option<Self>> {
        if data.get("subscribe_status").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let user_id = data.get("UserID").and_then(value_to_id_string);
        let auth = data
            .get("Auth")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        match (user_id, auth) {
            (Some(user_id), Some(auth)) => Ok(Some(Self {
                user_id,
                auth: auth.to_owned(),
            })),
            _ => Err(io::Error::other(
                "扫码已确认，但雨课堂未返回授权信息，请重试",
            )),
        }
    }
}

struct YktCourse {
    course_name: String,
    classroom_id: String,
}

pub fn render_qr_png(url: &str) -> io::Result<Vec<u8>> {
    use image::Luma;
    use qrcode::QrCode;
    let code = QrCode::new(url.as_bytes()).map_err(io::Error::other)?;
    let image = code.render::<Luma<u8>>().min_dimensions(200, 200).build();
    let mut buf = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(io::Error::other)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_expiry_is_distinct_from_service_failure() {
        assert_eq!(
            YuketangClient::check_http_status(reqwest::StatusCode::UNAUTHORIZED)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            YuketangClient::check_api_body(&json!({"errcode": "401002"}))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            YuketangClient::check_http_status(reqwest::StatusCode::TOO_MANY_REQUESTS)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
        assert_eq!(
            YuketangClient::check_api_body(&json!({"errcode": 500001, "errmsg": "Unavailable"}))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
        assert!(
            YuketangClient::check_api_body(&json!({"errcode": 0, "data": {"list": []}})).is_ok()
        );
    }

    #[test]
    fn scan_needs_a_confirmed_message_with_an_authorization_grant() {
        assert!(
            QrLoginResult::from_message(&json!({"subscribe_status": false}))
                .unwrap()
                .is_none()
        );
        assert!(
            QrLoginResult::from_message(&json!({"subscribe_status": true, "UserID": 12})).is_err()
        );
        assert!(QrLoginResult::from_message(
            &json!({"subscribe_status": true, "UserID": 12, "Auth": "test-grant"})
        )
        .unwrap()
        .is_some());
    }

    #[test]
    #[ignore = "contacts the official QR service without authenticating"]
    fn official_qr_can_be_rendered_before_user_confirmation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let rendered = Arc::new(AtomicBool::new(false));
        let callback_flag = Arc::clone(&rendered);
        let mut client = YuketangClient::new("", "", "");
        let result = client
            .login_qrcode_with_cancel(
                move |payload| {
                    if render_qr_png(payload).is_ok() {
                        callback_flag.store(true, Ordering::Relaxed);
                    }
                },
                || rendered.load(Ordering::Relaxed),
            )
            .expect("official QR bootstrap");
        assert!(!result);
        assert!(rendered.load(Ordering::Relaxed));
    }

    #[test]
    fn status_not_submitted_is_pending() {
        assert!(!yuketang_is_submitted(&json!({ "status": 0 })));
        assert!(!yuketang_is_submitted(&json!({ "status": 1 })));
    }

    #[test]
    fn status_graded_is_submitted() {
        assert!(yuketang_is_submitted(&json!({ "status": 2 })));
        assert!(yuketang_is_submitted(&json!({ "status": 3 })));
    }

    #[test]
    fn status_five_without_submit_time_is_partial() {
        let partial = json!({ "status": 5, "title": "quiz" });
        assert!(!yuketang_is_submitted(&partial));
    }

    #[test]
    fn status_five_with_submit_time_is_submitted() {
        let done = json!({ "status": 5, "submit_time": 1_700_000_000_000_i64 });
        assert!(yuketang_is_submitted(&done));
    }

    #[test]
    fn status_five_with_is_submitted_flag() {
        let done = json!({ "status": 5, "is_submitted": true });
        assert!(yuketang_is_submitted(&done));
    }

    #[test]
    fn status_absent_is_pending() {
        assert!(!yuketang_is_submitted(&json!({ "status": 6 })));
    }
}
