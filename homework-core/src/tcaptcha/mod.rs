//! 纯 Rust 腾讯防水墙(TCaptcha 2.0)求解器 + 长江雨课堂账号密码登录。
//! 全链路无 WebView、无浏览器自动化、无外部进程。

pub mod tdc;
pub mod vision;

use serde::{Deserialize, Serialize};

const BASE: &str = "https://turing.captcha.qcloud.com";
const APPID: &str = "2091064951";
const ENTRY: &str = "https://changjiang.yuketang.cn/web";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36";
const RSA_DER_B64: &str = "MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQCQBaPX7crEH6/jS4hRD7lZrsFRIdfwEhH30onFnrnWxiRATzP9WEneXJEZHopmzudkNS5bDp51SCnBUGGgfL/sUUrlrhV2xnTSe1jRl924ejV5rkVkiii85jp9G8eJrJN6klHs0PfYfp4EVJ8688qpi5iETtg+q4ITocyEyD1+7wIDAQAB";

#[derive(Debug, Clone)]
pub struct Ticket {
    pub ticket: String,
    pub randstr: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptchaError {
    #[error("网络请求失败: {0}")]
    Network(String),
    #[error("解析失败: {0}")]
    Parse(String),
    #[error("求解失败: {0}")]
    Solve(String),
    #[error("verify 失败 (errorCode={0})")]
    Verify(String),
    #[error("RSA 失败: {0}")]
    Rsa(String),
}

fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn http_client() -> Result<reqwest::blocking::Client, CaptchaError> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| CaptchaError::Network(format!("HTTP client build: {e}")))
}

fn resolve_captcha_url(raw: &str) -> String {
    if raw.starts_with("https://") || raw.starts_with("http://") {
        raw.to_string()
    } else if raw.starts_with("//") {
        format!("https:{raw}")
    } else {
        format!("{}/{}", BASE, raw.trim_start_matches('/'))
    }
}

fn target_chars(instruction: &str) -> Vec<char> {
    let after = instruction
        .split_once('：')
        .map(|(_, rest)| rest)
        .or_else(|| instruction.split_once(':').map(|(_, rest)| rest))
        .unwrap_or(instruction);
    after
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
struct PowCfg {
    prefix: String,
    md5: String,
}
#[derive(Debug, Clone, Deserialize)]
struct CommCfg {
    pow_cfg: PowCfg,
}
#[derive(Debug, Clone, Deserialize)]
struct Prehandle {
    sess: String,
    data: serde_json::Value,
}

fn parse_jsonp(raw: &str) -> Result<serde_json::Value, CaptchaError> {
    let t = raw.trim();
    let body = if let Some(open) = t.find('(') {
        if t.ends_with(')') || t.ends_with(");") {
            let end = t.rfind(')').unwrap();
            &t[open + 1..end]
        } else {
            t
        }
    } else {
        t
    };
    serde_json::from_str(body)
        .map_err(|e| CaptchaError::Parse(format!("{} — body={}", e, &body[..body.len().min(120)])))
}

fn prehandle(client: &reqwest::blocking::Client) -> Result<(Prehandle, String), CaptchaError> {
    let url = format!(
        "{}/cap_union_prehandle?aid={}&protocol=https&accver=1&showtype=popup&ua=PC&noheader=1&clientype=2&lang=zh-cn&entry_url={}&subsid=1&callback=_aq_x",
        BASE, APPID, pct(ENTRY)
    );
    let raw = client
        .get(&url)
        .header("User-Agent", UA)
        .header("Referer", ENTRY)
        .send()
        .map_err(|e| CaptchaError::Network(format!("prehandle GET: {e}")))?
        .text()
        .map_err(|e| CaptchaError::Network(format!("prehandle body: {e}")))?;
    let v = parse_jsonp(&raw)?;
    let pre: Prehandle =
        serde_json::from_value(v.clone()).map_err(|e| CaptchaError::Parse(e.to_string()))?;
    let tdc_path = v
        .pointer("/data/comm_captcha_cfg/tdc_path")
        .and_then(|x| x.as_str())
        .ok_or_else(|| CaptchaError::Parse("缺少 tdc_path".into()))?
        .to_string();
    Ok((pre, tdc_path))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// md5(prefix + n) 必须在服务端给定的迭代上限内命中目标摘要。
/// 逐字节比较摘要、复用缓冲区并多线程并行，比逐次字符串分配 + hex 编码快两个数量级。
fn solve_pow(cfg: &PowCfg) -> Result<String, CaptchaError> {
    use md5::{Digest, Md5};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let raw = cfg.md5.as_bytes();
    if raw.len() != 32 {
        return Err(CaptchaError::Solve(format!("PoW 目标 MD5 格式异常: {}", cfg.md5)));
    }
    let mut target = [0u8; 16];
    for i in 0..16 {
        let hi = hex_val(raw[i * 2])
            .ok_or_else(|| CaptchaError::Solve("PoW 目标 MD5 含非法字符".into()))?;
        let lo = hex_val(raw[i * 2 + 1])
            .ok_or_else(|| CaptchaError::Solve("PoW 目标 MD5 含非法字符".into()))?;
        target[i] = hi << 4 | lo;
    }

    const LIMIT: u64 = 2_000_000;
    let found = AtomicU64::new(u64::MAX);
    let stop = AtomicBool::new(false);
    let prefix = cfg.prefix.as_bytes();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 16) as u64;
    std::thread::scope(|scope| {
        for t in 0..threads {
            let (found, stop, target) = (&found, &stop, &target);
            scope.spawn(move || {
                let mut buf = Vec::with_capacity(prefix.len() + 20);
                buf.extend_from_slice(prefix);
                let base = buf.len();
                let mut h = Md5::new();
                let mut digits = [0u8; 20];
                let mut n = t;
                while n < LIMIT && !stop.load(Ordering::Relaxed) {
                    buf.truncate(base);
                    let mut x = n;
                    let mut i = digits.len();
                    loop {
                        i -= 1;
                        digits[i] = b'0' + (x % 10) as u8;
                        x /= 10;
                        if x == 0 {
                            break;
                        }
                    }
                    buf.extend_from_slice(&digits[i..]);
                    h.update(&buf);
                    if &h.finalize_reset()[..] == &target[..] {
                        found.store(n, Ordering::Relaxed);
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                    n += threads;
                }
            });
        }
    });

    let n = found.load(Ordering::Relaxed);
    if n == u64::MAX {
        Err(CaptchaError::Solve("PoW 超出迭代上限".into()))
    } else {
        Ok(format!("{}{}", cfg.prefix, n))
    }
}

/// 进度回调：登录各阶段的中文提示，直接展示在桌面 GUI。
pub type ProgressFn<'a> = dyn Fn(&str) + 'a;

/// 求解防水墙，失败时最多重新获取 3 次挑战。
pub fn solve() -> Result<Ticket, CaptchaError> {
    solve_with_progress(&|_| {})
}

pub fn solve_with_progress(progress: &ProgressFn<'_>) -> Result<Ticket, CaptchaError> {
    let mut last_error = None;
    for attempt in 0..3 {
        if attempt > 0 {
            progress(&format!("验证码校验未通过，正在重试（{}/3）…", attempt + 1));
            std::thread::sleep(std::time::Duration::from_millis(350 * attempt as u64));
        }
        match solve_once(progress) {
            Ok(ticket) => return Ok(ticket),
            Err(error @ CaptchaError::Parse(_)) | Err(error @ CaptchaError::Rsa(_)) => {
                return Err(error);
            }
            Err(error) => {
                last_error = Some(error);
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(
                        350 * (attempt + 1) as u64,
                    ));
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| CaptchaError::Solve("验证码求解失败".into())))
}

fn solve_once(progress: &ProgressFn<'_>) -> Result<Ticket, CaptchaError> {
    progress("正在连接腾讯防水墙…");
    let client = http_client()?;
    let (pre, tdc_path) = prehandle(&client)?;
    let cfg: CommCfg = serde_json::from_value(
        pre.data
            .get("comm_captcha_cfg")
            .cloned()
            .ok_or_else(|| CaptchaError::Parse("缺少 cfg".into()))?,
    )
    .map_err(|e| CaptchaError::Parse(e.to_string()))?;
    let dyn_info = pre
        .data
        .get("dyn_show_info")
        .ok_or_else(|| CaptchaError::Parse("缺少 dyn_show_info".into()))?;
    let instruction = dyn_info
        .get("instruction")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CaptchaError::Parse("缺少 instruction".into()))?;
    let show_type = dyn_info
        .get("show_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let data_types = dyn_info
        .pointer("/bg_elem_cfg/click_cfg/data_type")
        .and_then(|v| v.as_array());
    let has_pos = data_types.is_some_and(|items| {
        items
            .iter()
            .any(|v| v.as_str() == Some("DynAnswerType_POS"))
    });
    let has_uc = data_types
        .is_some_and(|items| items.iter().any(|v| v.as_str() == Some("DynAnswerType_UC")));
    let has_fg = dyn_info
        .get("fg_elem_list")
        .and_then(|v| v.as_array())
        .is_some_and(|items| !items.is_empty());
    let is_slide = dyn_info.get("fg_binding_list").is_some();
    let is_image_select = show_type == "click_image_uncheck" || has_uc;
    let is_word_click = has_pos
        && instruction.starts_with("请依次点击")
        && dyn_info.get("ins_elem_cfg").is_none()
        && !has_fg
        && !is_slide
        && !is_image_select;
    if !is_word_click {
        let kind = if is_image_select {
            "image_select"
        } else if is_slide {
            "slide"
        } else if has_fg {
            "icon_click"
        } else {
            "unknown"
        };
        return Err(CaptchaError::Solve(format!(
            "本次验证码类型为 {kind}，当前纯 Rust 求解器暂不支持此类型"
        )));
    }
    let img_url = dyn_info
        .pointer("/bg_elem_cfg/img_url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CaptchaError::Parse("缺少 img_url".into()))?;
    let targets = target_chars(instruction);
    if targets.is_empty() {
        return Err(CaptchaError::Solve(
            "验证码指令中没有可识别的目标文字".into(),
        ));
    }

    progress("正在生成浏览器指纹…");
    let tdc_url = resolve_captcha_url(&tdc_path);
    let tdc_src = client
        .get(&tdc_url)
        .header("User-Agent", UA)
        .header("Referer", "https://turing.captcha.gtimg.com/")
        .send()
        .map_err(|e| CaptchaError::Network(format!("TDC GET: {e}")))?
        .text()
        .map_err(|e| CaptchaError::Network(format!("TDC response body: {e}")))?;
    let fp = tdc::collect(&tdc_src).map_err(|e| CaptchaError::Solve(format!("TDC: {}", e)))?;

    progress("正在识别验证码文字…");
    let img_url = resolve_captcha_url(img_url);
    let img_bytes = client
        .get(&img_url)
        .header("User-Agent", UA)
        .header("Referer", "https://turing.captcha.gtimg.com/")
        .send()
        .map_err(|e| CaptchaError::Network(format!("captcha image GET: {e}")))?
        .bytes()
        .map_err(|e| CaptchaError::Network(format!("captcha image body: {e}")))?;
    let coords = vision::locate_chars(&img_bytes, &targets)
        .map_err(|e| CaptchaError::Solve(format!("OCR: {}", e)))?;

    progress("正在校验验证码答案…");
    let pow_answer = solve_pow(&cfg.pow_cfg)?;
    let ans: Vec<serde_json::Value> = coords.iter().enumerate()
        .map(|(i, (x, y))| serde_json::json!({"elem_id": i+1, "type": "DynAnswerType_POS", "data": format!("{},{}", x, y)})).collect();
    let body = format!(
        "ans={}&sess={}&pow_answer={}&pow_calc_time=350&collect={}&tlg={}&eks={}",
        pct(&serde_json::to_string(&ans).unwrap()),
        pct(&pre.sess),
        pct(&pow_answer),
        pct(&fp.collect),
        fp.collect.len(),
        pct(&fp.eks)
    );
    let resp: serde_json::Value = client
        .post(format!("{}/cap_union_new_verify", BASE))
        .header("User-Agent", UA)
        .header("Referer", ENTRY)
        .header("Origin", "https://changjiang.yuketang.cn")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .map_err(|e| CaptchaError::Network(format!("verify POST: {e}")))?
        .json()
        .map_err(|e| CaptchaError::Network(format!("verify body: {e}")))?;
    let code = resp
        .get("errorCode")
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string())
        })
        .unwrap_or_else(|| "-1".to_string());
    if code != "0" {
        return Err(CaptchaError::Verify(code));
    }
    Ok(Ticket {
        ticket: resp
            .get("ticket")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        randstr: resp
            .get("randstr")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

/// RSA-PKCS#1-v1.5 加密密码，返回 Base64。
pub fn rsa_encrypt_password(password: &str) -> Result<String, CaptchaError> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use rand::rngs::OsRng;
    use rsa::{pkcs8::DecodePublicKey, Pkcs1v15Encrypt, RsaPublicKey};

    let der = STANDARD
        .decode(RSA_DER_B64)
        .map_err(|e| CaptchaError::Rsa(format!("公钥 Base64: {e}")))?;
    let key = RsaPublicKey::from_public_key_der(&der)
        .map_err(|e| CaptchaError::Rsa(format!("公钥解析: {e}")))?;
    let encrypted = key
        .encrypt(&mut OsRng, Pkcs1v15Encrypt, password.as_bytes())
        .map_err(|e| CaptchaError::Rsa(format!("密码加密: {e}")))?;
    Ok(STANDARD.encode(encrypted))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginResult {
    pub success: bool,
    pub status_code: i64,
    pub msg: String,
    pub csrftoken: String,
    pub sessionid: String,
}
pub fn login_password(uname: &str, password: &str) -> Result<LoginResult, CaptchaError> {
    login_password_with_progress(uname, password, &|_| {})
}

pub fn login_password_with_progress(
    uname: &str,
    password: &str,
    progress: &ProgressFn<'_>,
) -> Result<LoginResult, CaptchaError> {
    progress("正在获取防水墙票据…");
    let ticket = solve_with_progress(progress)?;
    progress("正在加密密码并提交登录…");
    let kind = if uname.contains('@') { "E" } else { "PP" };
    let body = serde_json::json!({
        "type": kind, "name": uname,
        "pwd": rsa_encrypt_password(password)?,
        "ticket": ticket.ticket, "randstr": ticket.randstr, "hcaptcha_token": "",
    });
    let resp = http_client()?
        .post("https://changjiang.yuketang.cn/pc/login/verify_pwd_login/")
        .header("Content-Type", "application/json")
        .header("User-Agent", UA)
        .header("Referer", ENTRY)
        .header("Origin", "https://changjiang.yuketang.cn")
        .header("X-Requested-With", "XMLHttpRequest")
        .body(body.to_string())
        .send()
        .map_err(|e| CaptchaError::Network(e.to_string()))?;
    let mut csrftoken = String::new();
    let mut sessionid = String::new();
    for hv in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = hv.to_str() {
            if let Some(pair) = s.split(';').next() {
                if let Some((k, v)) = pair.split_once('=') {
                    match k.trim() {
                        "csrftoken" => csrftoken = v.trim().into(),
                        "sessionid" => sessionid = v.trim().into(),
                        _ => {}
                    }
                }
            }
        }
    }
    let http_status = resp.status().as_u16();
    let data: serde_json::Value = resp
        .json()
        .map_err(|e| CaptchaError::Network(format!("登录响应解析失败: {e}")))?;
    let success = data
        .get("success")
        .map(|v| v.as_bool().unwrap_or_else(|| v.as_i64() == Some(1)))
        .unwrap_or(false);
    let status_code = data
        .get("status_code")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(http_status as i64);
    Ok(LoginResult {
        success,
        status_code,
        msg: data
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        csrftoken,
        sessionid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jsonp_callback() {
        let value = parse_jsonp(r#"_aq_x({"errorCode":0,"ticket":"abc"});"#).unwrap();
        assert_eq!(value["errorCode"], 0);
        assert_eq!(value["ticket"], "abc");
    }

    #[test]
    fn parses_plain_json() {
        let value = parse_jsonp(r#"{"sess":"s","data":{}}"#).unwrap();
        assert_eq!(value["sess"], "s");
    }

    #[test]
    fn resolves_relative_and_protocol_relative_urls() {
        assert_eq!(
            resolve_captcha_url("/1/template/tdc.js"),
            "https://turing.captcha.qcloud.com/1/template/tdc.js"
        );
        assert_eq!(
            resolve_captcha_url("//cdn.example.test/tdc.js"),
            "https://cdn.example.test/tdc.js"
        );
        assert_eq!(
            resolve_captcha_url("https://cdn.example.test/tdc.js"),
            "https://cdn.example.test/tdc.js"
        );
    }

    #[test]
    fn extracts_only_target_cjk_characters() {
        assert_eq!(target_chars("请依次点击：猫 狗 鱼"), vec!['猫', '狗', '鱼']);
        assert_eq!(target_chars("Click: A B"), Vec::<char>::new());
    }

    #[test]
    fn rsa_encrypts_to_1024_bit_ciphertext() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let encrypted = rsa_encrypt_password("test-password").unwrap();
        assert_eq!(STANDARD.decode(encrypted).unwrap().len(), 128);
    }
}
