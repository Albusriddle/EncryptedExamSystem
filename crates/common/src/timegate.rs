//! 网络时间门禁（S-2）。
//!
//! 设计要点：
//!
//! 1. **多源取中位数**：并发请求多个 HTTPS 时间源，任一单点被劫持都无法
//!    独自决定结果。
//! 2. **fail-closed**：成功源少于 2 个、或各源分歧超过阈值，一律拒绝放行。
//!    宁可误锁，不可误放——这是考试系统的正确默认值。
//!
//!    注意中位数的纠错能力**有上限**：只有当那个坏源与其它源的偏差仍在
//!    `spread_limit` 之内时，中位数才会把它「吃掉」；任一源偏差超过上限，
//!    整体直接拒绝（`SourcesDisagree`），不会剔除离群源后重算。这是有意的：
//!    剔除逻辑本身就需要一个「谁对」的判据，而唯一可信的判据恰恰是我们要建立的东西。
//!    代价是某个源长时间漂移会让门禁一直失败——安全方向正确，可用性上算单点。
//! 3. **不信任本机时钟**：只把本机时间当作参考，偏差过大时给出警告，
//!    但判定完全基于网络时间。
//! 4. **可注入**：`TimeSource` 是 trait，单元测试用假时间源，不碰网络。
//!
//! ## 为什么用 WinHTTP 而不是 ureq/reqwest
//!
//! 那两个库的 TLS 后端（ring / aws-lc-rs）需要 C 编译器与完整 UCRT 头文件，
//! 在只装了部分 VS Build Tools 的机器上会编译失败。WinHTTP 是 Windows 自带
//! 组件：零 C 编译依赖、证书校验由系统负责、二进制不膨胀。
//! 非 Windows 平台用 curl 兜底（CI 在 Linux 上跑）。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::Deserialize;

use crate::model::TimeConfig;

/// 时间获取错误。
#[derive(Debug, thiserror::Error)]
pub enum TimeError {
    #[error("可用的时间源不足（成功 {ok} 个，至少需要 {need} 个）")]
    NotEnoughSources { ok: usize, need: usize },
    #[error("各时间源分歧过大（{spread} 秒 > {limit} 秒），疑似网络劫持")]
    SourcesDisagree { spread: u64, limit: u64 },
    #[error("全部时间源均失败: {0}")]
    AllFailed(String),
}

/// 单个时间源。
pub trait TimeSource: Send + Sync {
    /// 返回该源报告的当前 Unix 时间戳（秒）。
    fn now_unix(&self) -> Result<u64, String>;
    /// 用于日志的名称。
    fn name(&self) -> &str;
}

/// 通过 HTTPS 响应头 `Date` 取时。
///
/// 选 HTTPS 而非 NTP 的原因：校园网/机房普遍屏蔽 UDP 123，
/// 而 443 只要"能上网"就通。
pub struct HttpsDateSource {
    pub url: String,
    pub name: String,
    pub timeout: Duration,
}

impl HttpsDateSource {
    pub fn new(url: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            name: name.into(),
            timeout: Duration::from_secs(3),
        }
    }
}

impl TimeSource for HttpsDateSource {
    fn now_unix(&self) -> Result<u64, String> {
        let date = fetch_date_header(&self.url, self.timeout)
            .map_err(|e| format!("{} 请求失败: {e}", self.name))?;
        parse_http_date(&date).ok_or_else(|| format!("{} Date 头无法解析: {date}", self.name))
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// 默认三源：只要"能上网"就通的国内大站（HTTPS 443，不用 UDP 123）。
///
/// **学生端与服务端共用同一份**。以前学生端在自己的 `workflow.rs` 里私有一份，
/// 服务端再抄一份的话，两侧的取时口径会悄悄分叉：同一台机器在两端算出不同的
/// "现在"，排查时会以为是时钟问题而不是配置问题。
pub fn default_sources() -> Vec<Box<dyn TimeSource>> {
    vec![
        Box::new(HttpsDateSource::new("https://www.baidu.com", "baidu")),
        Box::new(HttpsDateSource::new("https://www.aliyun.com", "aliyun")),
        Box::new(HttpsDateSource::new("https://www.tencent.com", "tencent")),
    ]
}

/// 这个 HTTP 状态码能不能作为「可信时间来源」。
///
/// 只认 2xx：3xx（未跟随的跳转）、4xx、5xx 的 `Date` 头可能来自反向代理 / CDN 的错误页，
/// 把它当时间源等于让中间设备替我决定门禁。与 `fetch_body`（签名令牌）的判定保持一致。
fn accept_status(code: u16) -> bool {
    (200..300).contains(&code)
}

/// curl 兜底分支的参数。
///
/// **必须带 `-A`**：实测 `https://www.aliyun.com` 对 curl 的默认 UA 直接返回 403，
/// 而「只认 2xx」之后该源会整条失效——Linux/CI 上三源变两源，2 源容差只有 10 秒，
/// fail-closed 的概率明显上升。Windows 分支的 `WinHttpOpen` 已经带同一个 agent 串，
/// 这里保持同口径，避免两平台「能取到几个源」不一样。
///
/// 抽成函数是为了能单测参数拼装（而不是只能整条命令跑真网络）。
#[cfg_attr(windows, allow(dead_code))] // Windows 走 WinHTTP，不用 curl
fn curl_args(url: &str, timeout: Duration) -> Vec<String> {
    vec![
        "-fsSI".to_string(),
        "-A".to_string(),
        "EncryptedExamSystem/0.1".to_string(),
        "--max-time".to_string(),
        timeout.as_secs().to_string(),
        url.to_string(),
    ]
}

/// 发一个 HTTPS GET，只取 `Date` 响应头。
#[cfg(windows)]
fn fetch_date_header(url: &str, timeout: Duration) -> Result<String, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let agent = wide("EncryptedExamSystem/0.1");
        let session = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if session.is_null() {
            return Err(format!("WinHttpOpen 失败（错误码 {}）", GetLastError()));
        }
        // 确保会话句柄在任何返回路径上都被关闭。
        let _guard = SessionGuard(session);

        let ms = timeout.as_millis().min(u32::MAX as u128) as i32;
        WinHttpSetTimeouts(session, ms, ms, ms, ms);

        // 拆分 URL：https://host/path
        let rest = url
            .strip_prefix("https://")
            .ok_or_else(|| format!("只支持 https:// 开头的地址: {url}"))?;
        let (host, path) = match rest.split_once('/') {
            Some((h, p)) => (h, format!("/{p}")),
            None => (rest, "/".to_string()),
        };

        let host_w = wide(host);
        let path_w = wide(&path);
        let connect = WinHttpConnect(session, host_w.as_ptr(), 443, 0);
        if connect.is_null() {
            return Err(format!("WinHttpConnect 失败（错误码 {}）", GetLastError()));
        }
        let _connect_guard = HandleGuard(connect);

        let request = WinHttpOpenRequest(
            connect,
            wide("GET").as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err(format!(
                "WinHttpOpenRequest 失败（错误码 {}）",
                GetLastError()
            ));
        }
        let _req_guard = HandleGuard(request);

        if WinHttpSendRequest(request, std::ptr::null(), 0, std::ptr::null_mut(), 0, 0, 0) == 0 {
            return Err(format!(
                "WinHttpSendRequest 失败（错误码 {}）",
                GetLastError()
            ));
        }
        if WinHttpReceiveResponse(request, std::ptr::null_mut()) == 0 {
            return Err(format!(
                "WinHttpReceiveResponse 失败（错误码 {}）",
                GetLastError()
            ));
        }

        // 先核状态码再读 Date：4xx/5xx 的响应通常也带 Date 头，但那是代理/CDN 的时钟。
        let mut status: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status as *mut u32).cast(),
            &mut status_len,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(format!("读取 HTTP 状态码失败（错误码 {}）", GetLastError()));
        }
        let status = u16::try_from(status).unwrap_or(u16::MAX);
        if !accept_status(status) {
            return Err(format!("时间服务 HTTP {status}"));
        }

        // 先查缓冲区大小，再读。
        let mut size: u32 = 0;
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_DATE,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
        );
        if size == 0 {
            return Err("响应中没有 Date 头".into());
        }
        let mut buf: Vec<u16> = vec![0; (size as usize / 2) + 1];
        if WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_DATE,
            std::ptr::null(),
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(format!("读取 Date 头失败（错误码 {}）", GetLastError()));
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16(&buf[..end]).map_err(|e| format!("Date 头解码失败: {e}"))
    }
}

#[cfg(windows)]
struct SessionGuard(*mut core::ffi::c_void);
#[cfg(windows)]
impl Drop for SessionGuard {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0) };
    }
}

#[cfg(windows)]
struct HandleGuard(*mut core::ffi::c_void);
#[cfg(windows)]
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0) };
    }
}

/// 非 Windows：用 curl 兜底（CI 在 Linux 上跑）。
#[cfg(not(windows))]
fn fetch_date_header(url: &str, timeout: Duration) -> Result<String, String> {
    // `-f`：HTTP ≥ 400 直接非零退出，避免把错误页的 Date 当时间（与 Windows 分支口径一致）。
    // `-A` 见 [`curl_args`] 的注释：不带 UA 时 aliyun 会回 403。
    let out = std::process::Command::new("curl")
        .args(curl_args(url, timeout))
        .output()
        .map_err(|e| format!("无法执行 curl: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "curl 退出码 {:?}：{}",
            out.status.code(),
            stderr.trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // `-f` 只拦 ≥400；3xx（没跟随时）仍算成功，所以再核一次状态行。
    let status = text
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let proto = parts.next()?;
            if !proto.starts_with("HTTP/") {
                return None;
            }
            parts.next()?.parse::<u16>().ok()
        })
        .ok_or_else(|| "curl 输出里没有状态行".to_string())?;
    if !accept_status(status) {
        return Err(format!("时间服务 HTTP {status}"));
    }
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("date:")
            && let Some(v) = line.get(5..)
        {
            let _ = rest;
            return Ok(v.trim().to_string());
        }
        if line
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("date:"))
        {
            return Ok(line.get(5..).unwrap_or("").trim().to_string());
        }
    }
    Err("响应中没有 Date 头".into())
}

/// 读取 HTTPS 响应正文（签名时间令牌用）。
#[cfg(windows)]
fn fetch_body(url: &str, timeout: Duration) -> Result<String, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let agent = wide("EncryptedExamSystem/0.1");
        let session = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if session.is_null() {
            return Err(format!("WinHttpOpen 失败（错误码 {}）", GetLastError()));
        }
        let _guard = SessionGuard(session);
        let ms = timeout.as_millis().min(u32::MAX as u128) as i32;
        WinHttpSetTimeouts(session, ms, ms, ms, ms);

        let rest = url
            .strip_prefix("https://")
            .ok_or_else(|| format!("只支持 https:// 开头的地址: {url}"))?;
        let (host, path) = match rest.split_once('/') {
            Some((h, p)) => (h, format!("/{p}")),
            None => (rest, "/".to_string()),
        };
        let host_w = wide(host);
        let path_w = wide(&path);
        let connect = WinHttpConnect(session, host_w.as_ptr(), 443, 0);
        if connect.is_null() {
            return Err(format!("WinHttpConnect 失败（错误码 {}）", GetLastError()));
        }
        let _connect_guard = HandleGuard(connect);
        let request = WinHttpOpenRequest(
            connect,
            wide("GET").as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err(format!(
                "WinHttpOpenRequest 失败（错误码 {}）",
                GetLastError()
            ));
        }
        let _req_guard = HandleGuard(request);
        if WinHttpSendRequest(request, std::ptr::null(), 0, std::ptr::null_mut(), 0, 0, 0) == 0 {
            return Err(format!(
                "WinHttpSendRequest 失败（错误码 {}）",
                GetLastError()
            ));
        }
        if WinHttpReceiveResponse(request, std::ptr::null_mut()) == 0 {
            return Err(format!(
                "WinHttpReceiveResponse 失败（错误码 {}）",
                GetLastError()
            ));
        }
        let mut status: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        let status_ok = WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status as *mut u32).cast(),
            &mut status_len,
            std::ptr::null_mut(),
        );
        if status_ok == 0 {
            return Err(format!("读取 HTTP 状态码失败（错误码 {}）", GetLastError()));
        }
        // 与 fetch_date_header 共用同一判定（`accept_status`）：两处各写一份的话，
        // 将来改「3xx 算不算成功」必漏一处。
        if !accept_status(status as u16) {
            return Err(format!("时间服务 HTTP {status}"));
        }
        let mut body = Vec::new();
        loop {
            let mut buf = [0u8; 4096];
            let mut read: u32 = 0;
            if WinHttpReadData(
                request,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read,
            ) == 0
            {
                return Err(format!("读取响应失败（错误码 {}）", GetLastError()));
            }
            if read == 0 {
                break;
            }
            body.extend_from_slice(&buf[..read as usize]);
            if body.len() > 1_000_000 {
                return Err("时间令牌响应过大".into());
            }
        }
        String::from_utf8(body).map_err(|e| format!("响应不是 UTF-8: {e}"))
    }
}

#[cfg(not(windows))]
fn fetch_body(url: &str, timeout: Duration) -> Result<String, String> {
    let out = std::process::Command::new("curl")
        .args([
            "-fsSL",
            "--max-filesize",
            "1000000",
            "--max-time",
            &timeout.as_secs().to_string(),
            url,
        ])
        .output()
        .map_err(|e| format!("启动 curl 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl 请求失败: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("响应不是 UTF-8: {e}"))
}

#[derive(Deserialize)]
struct SignedToken {
    t: u64,
    n: String,
    sig: String,
}

/// 验证服务端返回的令牌正文（独立函数便于单元测试）。
pub fn verify_signed_token(config: &TimeConfig, body: &str, nonce: &str) -> Result<u64, String> {
    let token: SignedToken =
        serde_json::from_str(body).map_err(|e| format!("时间令牌 JSON 无法解析: {e}"))?;
    if token.n != nonce {
        return Err("时间令牌 nonce 不匹配（疑似重放）".into());
    }
    let pub_raw = base64::engine::general_purpose::STANDARD
        .decode(&config.pubkey)
        .map_err(|_| "时间令牌公钥不是合法 base64".to_string())?;
    let pub_arr: [u8; 32] = pub_raw
        .as_slice()
        .try_into()
        .map_err(|_| "时间令牌公钥长度不是 32 字节".to_string())?;
    let key = VerifyingKey::from_bytes(&pub_arr).map_err(|e| format!("时间令牌公钥无效: {e}"))?;
    let sig_raw = base64::engine::general_purpose::STANDARD
        .decode(&token.sig)
        .map_err(|_| "时间令牌签名不是合法 base64".to_string())?;
    let sig =
        Signature::from_slice(&sig_raw).map_err(|_| "时间令牌签名长度不是 64 字节".to_string())?;
    key.verify(format!("{}:{}", token.t, token.n).as_bytes(), &sig)
        .map_err(|_| "时间令牌签名验证失败".to_string())?;
    // `t` 由时间令牌服务给出，但「服务本身正确」不在协议保证范围内
    // （私钥持有者/被控服务可以签任意值）。极端值会让下游时间格式化
    // 溢出：debug 构建直接 panic、release 静默回绕成离谱时间。
    // 这里按「现实中的考场时间」限幅，超出即拒绝（门禁 fail-closed）。
    if !(MIN_TOKEN_UNIX..MAX_TOKEN_UNIX).contains(&token.t) {
        return Err(format!(
            "时间令牌的时间 t={} 超出允许范围（{} ~ {}，即 2000–2100 年）",
            token.t, MIN_TOKEN_UNIX, MAX_TOKEN_UNIX
        ));
    }
    Ok(token.t)
}

/// 签名时间令牌允许的时间下限：2000-01-01T00:00:00Z。
const MIN_TOKEN_UNIX: u64 = 946_684_800;
/// 签名时间令牌允许的时间上限：2100-01-01T00:00:00Z（开区间）。
const MAX_TOKEN_UNIX: u64 = 4_102_444_800;

fn make_nonce() -> String {
    // 16 字节 = 32 位 hex，与协议文档/服务端示例一致。
    hex::encode(&crate::crypto::random_key()[..16])
}

/// 获取并验证签名时间令牌。签名覆盖 `"{t}:{nonce}"`。
pub fn fetch_signed_time(config: &TimeConfig) -> Result<NetworkTime, String> {
    config.validate()?;
    let nonce = make_nonce();
    let sep = if config.url.contains('?') { '&' } else { '?' };
    let url = format!("{}{}nonce={}", config.url, sep, nonce);
    let body = fetch_body(&url, Duration::from_secs(3))?;
    let t = verify_signed_token(config, &body, &nonce)?;

    let local = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let skew = local as i64 - t as i64;
    if skew.unsigned_abs() > config.max_skew {
        eprintln!(
            "⚠ 本机时钟与签名时间相差 {skew} 秒（配置允许 {} 秒）",
            config.max_skew
        );
    }
    Ok(NetworkTime {
        unix: t,
        sources: 1,
        spread: 0,
        local_skew_secs: skew,
    })
}

/// 解析 HTTP `Date` 头（RFC 7231 IMF-fixdate）。
///
/// **必须带 `GMT`（或 `UTC`）时区标记**：`Date` 头来自网络、是不可信输入。
/// 旧实现只取日/月/年/时分秒、从不看第 5 段，于是
/// `Sun, 06 Nov 1994 08:49:37 +0800` 会被当成 GMT 解释——真实时间差 8 小时，
/// 三源里只要有一个源/中间设备返回非 GMT 写法，就会把门禁拉向误锁（可用性）
/// 或掩盖真实的分歧（安全方向仍 fail-closed，但口径不一致）。
fn parse_http_date(s: &str) -> Option<u64> {
    let s = s.trim();
    let rest = s.split_once(", ").map(|(_, r)| r).unwrap_or(s);
    let parts: Vec<&str> = rest.split_whitespace().collect();
    // IMF-fixdate 精确形状：`06 Nov 1994 08:49:37 GMT`（去掉可选的 `Sun, `）。
    // 多一段/少一段都不接受：多余字段可能正是 `+0800` 这类非法时区。
    if parts.len() != 5 {
        return None;
    }
    // 时区标记只认 GMT/UTC。RFC 7231 允许 obs-date 的 `UTC` 变体；
    // 其余写法（`+0800`、`CST`、缺失）一律拒绝。
    if parts[4] != "GMT" && parts[4] != "UTC" {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    // 范围校验必须做：`Date` 头来自网络，是**不可信输入**。
    // 没有校验时 `days_from_civil(y, m, d) * 86400` 会溢出（debug 构建直接 panic，
    // release 静默回绕成离谱时间戳），而 `Feb 31` 这类非法日期会被悄悄算成 3 月 3 日。
    // 口径与 `parse_rfc3339` 保持一致：非法日历日期直接拒绝。
    if !(1..=9999).contains(&year) {
        return None;
    }
    if !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let time: Vec<&str> = parts[3].split(':').collect();
    if time.len() != 3 {
        return None;
    }
    let (h, m, sec): (u64, u64, u64) = (
        time[0].parse().ok()?,
        time[1].parse().ok()?,
        time[2].parse().ok()?,
    );
    // 秒允许 60（闰秒）：HTTP-date 是 GMT 时间，闰秒那一刻会写成 23:59:60。
    if h > 23 || m > 59 || sec > 60 {
        return None;
    }
    let seconds_of_day = h
        .checked_mul(3600)?
        .checked_add(m.checked_mul(60)?)?
        .checked_add(sec)?;
    days_from_civil(year, month, day)
        .checked_mul(86400)?
        .checked_add(seconds_of_day)
}

/// 某年某月的天数（含闰年规则）。
fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// 公历日期 → 距 1970-01-01 的天数（Howard Hinnant 算法）。
fn days_from_civil(y: i64, m: i64, d: i64) -> u64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days as u64
}

/// 当前时间的判定结果。
#[derive(Debug, Clone)]
pub struct NetworkTime {
    /// 中位数时间（Unix 秒）
    pub unix: u64,
    /// 参与计算的源数量
    pub sources: usize,
    /// 各源最大分歧（秒）
    pub spread: u64,
    /// 与本机时钟的偏差（秒，带符号）
    pub local_skew_secs: i64,
}

/// 聚合多个时间源。
///
/// `min_sources` 是放行所需的最少成功源数（建议 2）。
/// 可用源数量决定了分歧容差。
///
/// - **3 个及以上**：中位数可以吸收一个偏差**不超过容差**的源，容差放宽到调用方给的上限
///   （正常是 60 秒）。注意「吸收」≠「剔除」：任一源与其它源的分歧超过容差时，
///   整体仍然返回 `SourcesDisagree`（fail-closed），不会先剔除离群源再重算。
/// - **2 个**：`ok[len/2]` 取的是较大的那个，等于直接采信"更晚"的时间，
///   任何分歧都会全量进入结果——只允许 10 秒。实测正常网络下三源分歧为 0 秒，
///   所以这个上限不会误伤。
///
/// 之所以不用"两个源取平均"：平均同样会被单个坏源拉动，而且方向不可控；
/// 宁可让 2 源时更容易 fail-closed（学生重试一次通常就能凑齐 3 源）。
pub fn spread_limit(ok_sources: usize, max_spread: u64) -> u64 {
    const TWO_SOURCE_MAX_SPREAD: u64 = 10;
    if ok_sources <= 2 {
        max_spread.min(TWO_SOURCE_MAX_SPREAD)
    } else {
        max_spread
    }
}

/// `max_spread` 是允许的最大分歧（建议 60 秒）。
///
/// 实际生效的上限还取决于**可用源数量**（见 [`spread_limit`]）：
/// 2 个源时中位数退化成"较大的那个"，任何一个源的偏差都会原样进结果，
/// 所以只能容忍极小分歧。
pub fn fetch_network_time(
    sources: &[Box<dyn TimeSource>],
    min_sources: usize,
    max_spread: u64,
) -> Result<NetworkTime, TimeError> {
    fetch_network_time_with_policy(
        sources,
        FetchPolicy {
            min_sources,
            max_spread,
            rounds: 1,
        },
    )
}

/// 取时策略。
#[derive(Debug, Clone, Copy)]
pub struct FetchPolicy {
    pub min_sources: usize,
    pub max_spread: u64,
    /// 最多采几轮（1 = 不重试）。
    ///
    /// 只有"可用源不足"时才继续下一轮，且**只重查失败的那些源**——
    /// 已经成功的源不再查询，重试成本因此只有一次超时（约 3 秒）。
    /// 考场 Wi-Fi 抖一下就整场考不了，代价远高于这 3 秒。
    pub rounds: u32,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            min_sources: 2,
            max_spread: 60,
            rounds: 2,
        }
    }
}

/// 并发取一次时（每个源一个线程）。
///
/// 串行取 3 个源时，最坏要等 3×3 秒才失败；并发之后单轮最坏 3 秒。
/// 线程崩溃（源内部 panic）按该源失败处理，不影响其它源。
fn sample_parallel(
    sources: &[Box<dyn TimeSource>],
    pending: &[usize],
) -> Vec<(usize, Result<u64, String>)> {
    std::thread::scope(|scope| {
        let handles: Vec<(usize, _)> = pending
            .iter()
            .map(|&i| (i, scope.spawn(move || sources[i].now_unix())))
            .collect();
        handles
            .into_iter()
            .map(|(i, h)| (i, h.join().unwrap_or_else(|_| Err("取时线程崩溃".into()))))
            .collect()
    })
}

/// 带重试的取时。
pub fn fetch_network_time_with_policy(
    sources: &[Box<dyn TimeSource>],
    policy: FetchPolicy,
) -> Result<NetworkTime, TimeError> {
    let n = sources.len();
    let mut values: Vec<Option<u64>> = vec![None; n];
    let mut errors: Vec<Option<String>> = vec![None; n];
    let mut pending: Vec<usize> = (0..n).collect();

    for _ in 0..policy.rounds.max(1) {
        if pending.is_empty() {
            break;
        }
        for (idx, res) in sample_parallel(sources, &pending) {
            match res {
                Ok(t) => {
                    values[idx] = Some(t);
                    errors[idx] = None;
                }
                Err(e) => errors[idx] = Some(e),
            }
        }
        if values.iter().filter(|v| v.is_some()).count() >= policy.min_sources {
            break; // 够用了，不再等失败源
        }
        pending = values
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_none())
            .map(|(i, _)| i)
            .collect();
    }

    let mut ok: Vec<u64> = values.iter().flatten().copied().collect();
    // min_sources=0 时也至少要有 1 个源，否则下面的中位数索引会空数组 panic。
    if ok.len() < policy.min_sources.max(1) {
        let details: Vec<String> = errors
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.as_ref().map(|e| format!("{}: {e}", sources[i].name())))
            .collect();
        if ok.is_empty() && !sources.is_empty() {
            return Err(TimeError::AllFailed(details.join("; ")));
        }
        return Err(TimeError::NotEnoughSources {
            ok: ok.len(),
            need: policy.min_sources,
        });
    }

    ok.sort_unstable();
    let median = ok[ok.len() / 2];
    let spread = ok[ok.len() - 1] - ok[0];
    let limit = spread_limit(ok.len(), policy.max_spread);
    // 分歧超限 → 整体拒绝（fail-closed），**不**先剔除离群源再重算：
    // 「剔除谁」本身就需要一个可信判据，而判据正是这里要建立的东西。
    // 代价：任一源长时间漂移会让门禁一直失败（安全方向正确，可用性上是单点）。
    if spread > limit {
        return Err(TimeError::SourcesDisagree { spread, limit });
    }

    let local = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let local_skew_secs = local as i64 - median as i64;

    Ok(NetworkTime {
        unix: median,
        sources: ok.len(),
        spread,
        local_skew_secs,
    })
}

/// 把 Unix 时间戳格式化为 `YYYY-MM-DD HH:MM:SS`（UTC）。
///
/// 注意：给**学生看的提示**不要用它——学生会看到 UTC 而不是自己的时间。
/// 用 [`format_unix_local_zoned`]。
pub fn format_unix_utc(unix: u64) -> String {
    format_unix_at_offset(unix, 0)
}

/// 按指定时区偏移（秒）格式化。纯函数，便于跨时区测试。
///
/// 超出可表示范围的时间戳（不可信输入：签名令牌 `t`、包内 header、极端测试值）
/// 返回人类可读的占位文本，而不是让 `unix as i64 + offset` 在 debug 构建下溢出 panic
/// （release 下则静默回绕成离谱年份）。门禁判定本身仍由调用方按 fail-closed 处理。
pub fn format_unix_at_offset(unix: u64, offset_secs: i32) -> String {
    // 与 `parse_rfc3339` / `parse_http_date` 的年份范围（1..=9999）对齐。
    const MIN_FORMATTABLE_UNIX: i64 = -62_135_596_800; // 0001-01-01T00:00:00Z
    const MAX_FORMATTABLE_UNIX: i64 = 253_402_300_799; // 9999-12-31T23:59:59Z
    let shifted = i64::try_from(unix)
        .ok()
        .and_then(|u| u.checked_add(offset_secs as i64));
    let Some(shifted) =
        shifted.filter(|v| (MIN_FORMATTABLE_UNIX..=MAX_FORMATTABLE_UNIX).contains(v))
    else {
        return format!("（时间戳 {unix} 超出可显示范围）");
    };
    let days = shifted.div_euclid(86400);
    let secs = shifted.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// 时区标签，例如 `UTC+8`、`UTC-5`、`UTC`。
pub fn offset_label(offset_secs: i32) -> String {
    if offset_secs == 0 {
        return "UTC".to_string();
    }
    let sign = if offset_secs > 0 { '+' } else { '-' };
    let a = offset_secs.abs();
    let h = a / 3600;
    let m = (a % 3600) / 60;
    if m == 0 {
        format!("UTC{sign}{h}")
    } else {
        format!("UTC{sign}{h}:{m:02}")
    }
}

/// 本机时区相对 UTC 的偏移秒数（东八区 = +28800）。
///
/// Windows 走 `GetTimeZoneInformation`（含夏令时修正）；
/// 其他平台返回 0（按 UTC 显示）——学生端只发 Windows，够用。
#[cfg(windows)]
pub fn local_offset_secs() -> i32 {
    use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    // TIME_ZONE_ID_STANDARD = 1, TIME_ZONE_ID_DAYLIGHT = 2
    unsafe {
        let mut tzi: TIME_ZONE_INFORMATION = std::mem::zeroed();
        let id = GetTimeZoneInformation(&mut tzi);
        let bias_min = match id {
            1 => tzi.Bias + tzi.StandardBias,
            2 => tzi.Bias + tzi.DaylightBias,
            _ => tzi.Bias,
        };
        // Windows 的 Bias 定义是 UTC = local + Bias，所以要取反
        -(bias_min * 60)
    }
}

/// 非 Windows：按 UTC 显示（偏移 0）。
#[cfg(not(windows))]
pub fn local_offset_secs() -> i32 {
    0
}

/// 格式化为**本机时间**并标注时区，例如 `2026-10-22 18:28:57（UTC+8）`。
///
/// 学生看到的必须是自己的时间；只写 UTC 会让人以为程序算错了时间。
pub fn format_unix_local_zoned(unix: u64) -> String {
    let off = local_offset_secs();
    format!(
        "{}（{}）",
        format_unix_at_offset(unix, off),
        offset_label(off)
    )
}

/// 天数 → 公历日期（Howard Hinnant 算法）。
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSource {
        name: String,
        value: Result<u64, String>,
    }

    impl TimeSource for FakeSource {
        fn now_unix(&self) -> Result<u64, String> {
            self.value.clone()
        }
        fn name(&self) -> &str {
            &self.name
        }
    }

    fn src(name: &str, v: Result<u64, String>) -> Box<dyn TimeSource> {
        Box::new(FakeSource {
            name: name.into(),
            value: v,
        })
    }

    /// 默认三源是学生端与服务端共用的唯一口径：名字和数量都不能悄悄改，
    /// 否则两端日志对不上，也不容易发现"一端改了另一端没改"。
    #[test]
    fn default_sources_are_three_named_sources() {
        let sources = default_sources();
        let names: Vec<&str> = sources.iter().map(|s| s.name()).collect();
        assert_eq!(names, vec!["baidu", "aliyun", "tencent"]);
        // 2 个源是放行下限，第 3 个源才能靠中位数吃掉一个撒谎的源。
        assert_eq!(sources.len(), 3, "默认源必须有三源，否则中位数失去纠错能力");
    }

    #[test]
    fn median_of_three() {
        let sources = vec![src("a", Ok(1000)), src("b", Ok(1002)), src("c", Ok(1001))];
        let t = fetch_network_time(&sources, 2, 60).unwrap();
        assert_eq!(t.unix, 1001);
        assert_eq!(t.sources, 3);
        assert_eq!(t.spread, 2);
    }

    #[test]
    fn fails_closed_when_not_enough_sources() {
        let sources = vec![src("a", Ok(1000)), src("b", Err("down".into()))];
        let err = fetch_network_time(&sources, 2, 60).unwrap_err();
        assert!(matches!(
            err,
            TimeError::NotEnoughSources { ok: 1, need: 2 }
        ));
    }

    #[test]
    fn fails_closed_on_large_spread() {
        let sources = vec![src("a", Ok(1000)), src("b", Ok(5000)), src("c", Ok(1001))];
        let err = fetch_network_time(&sources, 2, 60).unwrap_err();
        assert!(matches!(err, TimeError::SourcesDisagree { .. }));
    }

    /// 2 个源时只容忍 10 秒分歧：中位数退化为"较大的那个"，
    /// 20 秒的偏差会原样进结果，必须拒绝。
    #[test]
    fn two_sources_require_tight_agreement() {
        let sources = vec![src("a", Ok(1000)), src("b", Ok(1020))];
        let err = fetch_network_time(&sources, 2, 60).unwrap_err();
        assert!(
            matches!(
                err,
                TimeError::SourcesDisagree {
                    spread: 20,
                    limit: 10
                }
            ),
            "2 源 20 秒分歧应被拒绝，实际: {err:?}"
        );

        // 10 秒以内可以接受
        let ok = vec![src("a", Ok(1000)), src("b", Ok(1010))];
        let t = fetch_network_time(&ok, 2, 60).unwrap();
        assert_eq!(t.spread, 10);
        // 取上中位数：结果是有利于"更晚"的那个
        assert_eq!(t.unix, 1010);
    }

    /// 3 个源时中位数能吃掉一个坏源：即便某个源偏 20 秒也不影响结果。
    #[test]
    fn three_sources_tolerate_one_outlier() {
        let sources = vec![src("a", Ok(1000)), src("b", Ok(1020)), src("c", Ok(1001))];
        let t = fetch_network_time(&sources, 2, 60).unwrap();
        assert_eq!(t.unix, 1001, "中位数应取 1001，而不是被 1020 拉动");
        assert_eq!(t.spread, 20);
    }

    /// 会失败的源：前 `fail_times` 次报错，之后返回 `value`。
    /// 返回 (可装箱的源, 调用计数器) —— 计数器用来断言"重试了几次"。
    struct FlakySource {
        name: String,
        value: u64,
        fail_times: std::sync::atomic::AtomicUsize,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FlakySource {
        /// 返回 (可装箱的源, 调用计数器)——不叫 new，因为它返回的不是 Self。
        fn make(
            name: &str,
            value: u64,
            fail_times: usize,
        ) -> (
            Box<dyn TimeSource>,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
        ) {
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let src = Box::new(Self {
                name: name.into(),
                value,
                fail_times: std::sync::atomic::AtomicUsize::new(fail_times),
                calls: std::sync::Arc::clone(&calls),
            });
            (src, calls)
        }
    }

    impl TimeSource for FlakySource {
        fn now_unix(&self) -> Result<u64, String> {
            use std::sync::atomic::Ordering;
            self.calls.fetch_add(1, Ordering::SeqCst);
            // 手写"取一次并减一"：原子 API 在不同版本间改过名，
            // 用 compare_exchange 循环最稳，也不引入版本差异。
            let mut remaining = self.fail_times.load(Ordering::SeqCst);
            while remaining > 0 {
                match self.fail_times.compare_exchange(
                    remaining,
                    remaining - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => return Err("暂时不可用".into()),
                    Err(actual) => remaining = actual,
                }
            }
            Ok(self.value)
        }
        fn name(&self) -> &str {
            &self.name
        }
    }

    /// 一次网络抖动不应让学生考不了：失败的源会被重试。
    #[test]
    fn retry_recovers_transient_failure() {
        let (flaky, calls) = FlakySource::make("flaky", 1000, 1);
        let sources = vec![src("a", Ok(1000)), flaky];
        let policy = FetchPolicy {
            min_sources: 2,
            max_spread: 60,
            rounds: 2,
        };
        let t = fetch_network_time_with_policy(&sources, policy).unwrap();
        assert_eq!(t.unix, 1000);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "失败源应被重试一次"
        );
    }

    /// 彻底失败时仍然 fail-closed，并且只重试有限轮。
    #[test]
    fn retry_exhausted_still_fails_closed() {
        let (dead, calls) = FlakySource::make("dead", 1000, 99);
        let sources = vec![src("a", Ok(1000)), dead];
        let policy = FetchPolicy {
            min_sources: 2,
            max_spread: 60,
            rounds: 2,
        };
        let err = fetch_network_time_with_policy(&sources, policy).unwrap_err();
        assert!(matches!(
            err,
            TimeError::NotEnoughSources { ok: 1, need: 2 }
        ));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "最多重试到 rounds 次"
        );
    }

    /// 源够用时不该有任何重试（不增加正常路径的延迟）。
    #[test]
    fn no_retry_when_enough_sources() {
        let sources = vec![src("a", Ok(1000)), src("b", Ok(1001)), src("c", Ok(1002))];
        let policy = FetchPolicy {
            min_sources: 2,
            max_spread: 60,
            rounds: 3,
        };
        let t = fetch_network_time_with_policy(&sources, policy).unwrap();
        assert_eq!(t.unix, 1001);
        assert_eq!(t.sources, 3);
    }

    #[test]
    fn spread_limit_by_source_count() {
        assert_eq!(spread_limit(2, 60), 10);
        assert_eq!(spread_limit(3, 60), 60);
        assert_eq!(spread_limit(4, 60), 60);
        // 调用方给的上限比 10 秒还小时，取更严的那个
        assert_eq!(spread_limit(2, 5), 5);
    }

    #[test]
    fn all_failed_reports_reason() {
        let sources = vec![src("a", Err("x".into())), src("b", Err("y".into()))];
        let err = fetch_network_time(&sources, 2, 60).unwrap_err();
        assert!(matches!(err, TimeError::AllFailed(_)));
    }

    /// 日历合法性：2 月 31 日不能被静默算成 3 月 3 日。
    #[test]
    fn parse_rejects_nonexistent_calendar_dates() {
        assert_eq!(parse_rfc3339("2026-02-31T10:00:00+08:00"), None);
        assert_eq!(parse_rfc3339("2026-04-31T10:00:00+08:00"), None);
        assert_eq!(
            parse_rfc3339("2026-02-29T10:00:00+08:00"),
            None,
            "2026 不是闰年"
        );
        // 闰年 2 月 29 必须正常
        assert!(parse_rfc3339("2024-02-29T10:00:00+08:00").is_some());
        // 月末合法日期
        assert!(parse_rfc3339("2026-01-31T10:00:00+08:00").is_some());
        assert!(parse_rfc3339("2026-12-31T10:00:00+08:00").is_some());
    }

    /// curl 兜底分支必须显式带 UA。
    ///
    /// 实测 `https://www.aliyun.com` 对 curl 默认 UA 返回 403、带本 UA 返回 200；
    /// 「只认 2xx」之后不带 UA 就等于把该源判死（Linux/CI 上三源变两源）。
    #[test]
    fn curl_args_carry_user_agent() {
        let args = curl_args("https://www.aliyun.com", std::time::Duration::from_secs(3));
        let at = args
            .iter()
            .position(|a| a == "-A")
            .expect("必须显式给 UA（否则 aliyun 回 403）");
        assert_eq!(
            args.get(at + 1).map(String::as_str),
            Some("EncryptedExamSystem/0.1"),
            "UA 要与 Windows 分支的 WinHttpOpen agent 一致"
        );
        assert!(args.iter().any(|a| a == "https://www.aliyun.com"));
        assert!(
            args.iter().any(|a| a == "3"),
            "超时秒数要在参数里：{args:?}"
        );
        assert!(args.iter().any(|a| a == "-fsSI"));
    }

    #[test]
    fn parse_standard_http_date() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784111777)
        );
    }

    /// `Date` 头是不可信输入：越界数值与非法日历日期必须拒绝，不能 panic、不能静默归一。
    #[test]
    fn parse_http_date_rejects_out_of_range_values() {
        // 年份大到 `days * 86400` 溢出 u64（改前：debug 构建 panic / release 回绕）
        assert_eq!(
            parse_http_date("Sun, 06 Nov 100000000000000 00:00:00 GMT"),
            None
        );
        // 非法日历日期（2 月 31 日）——改前会被算成 3 月 3 日
        assert_eq!(parse_http_date("Sun, 31 Feb 2026 00:00:00 GMT"), None);
        // 时分秒越界
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 24:00:00 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 23:60:00 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 23:59:61 GMT"), None);
        // 年份 0 / 负数
        assert_eq!(parse_http_date("Sun, 06 Nov 0 00:00:00 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov -1 00:00:00 GMT"), None);
    }

    /// 只有 2xx 才算「可信时间来源」：3xx/4xx/5xx 的 Date 可能来自代理/CDN 错误页。
    #[test]
    fn only_2xx_is_a_trusted_time_source() {
        for code in [200u16, 201, 204, 299] {
            assert!(accept_status(code), "{code} 应接受");
        }
        for code in [
            0u16, 100, 199, 300, 301, 304, 400, 403, 404, 429, 500, 503, 599,
        ] {
            assert!(!accept_status(code), "{code} 应拒绝");
        }
    }

    /// 闰秒 `23:59:60` 是合法写法（HTTP-date 用 GMT，闰秒那一刻就是这样写），必须接受。
    #[test]
    fn parse_http_date_allows_leap_second() {
        // 1994-11-06 00:00:00 UTC = 784080000；当天 23:59:60 = +86400
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 23:59:60 GMT"),
            Some(784166400)
        );
        // 闰年 2 月 29 日可接受，平年 2 月 29 日拒绝
        assert!(parse_http_date("Thu, 29 Feb 2024 00:00:00 GMT").is_some());
        assert_eq!(parse_http_date("Thu, 29 Feb 2026 00:00:00 GMT"), None);
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse_http_date("").is_none());
        assert!(parse_http_date("not a date").is_none());
        assert!(parse_http_date("Sun, 06 Xxx 1994 08:49:37 GMT").is_none());
    }

    /// P3-3：`Date` 头必须带时区标记，且只认 `GMT` / `UTC`。
    ///
    /// 旧实现从不检查第 5 段：`Sun, 06 Nov 1994 08:49:37 +0800` 会被当成 GMT，
    /// 真实时间差 8 小时。时区标记缺失/非法一律拒绝（该源不可信，交给其它源）。
    #[test]
    fn parse_http_date_requires_gmt_timezone() {
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 +0800"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 -0500"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 CST"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT extra"), None);
        // 标准写法与 RFC 7231 的 UTC 变体接受
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784111777)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 UTC"),
            Some(784111777)
        );
    }

    /// 东八区：UTC 时间 +8 小时，日期可能跨天。
    #[test]
    fn format_at_offset_shifts_correctly() {
        let t = 1_704_067_200; // 2024-01-01 00:00:00 UTC
        assert_eq!(format_unix_at_offset(t, 0), "2024-01-01 00:00:00");
        assert_eq!(format_unix_at_offset(t, 8 * 3600), "2024-01-01 08:00:00");
        assert_eq!(format_unix_at_offset(t, -5 * 3600), "2023-12-31 19:00:00");
    }

    /// 负偏移不能因取模写出错误日期。
    #[test]
    fn format_at_offset_negative_offset_keeps_date_valid() {
        let t = 1_704_067_200; // 2024-01-01
        assert_eq!(
            format_unix_at_offset(t, -(12 * 3600)),
            "2023-12-31 12:00:00"
        );
    }

    /// P3-2：极端时间戳不能让格式化路径在 debug 构建下溢出 panic。
    ///
    /// 触发源是不可信输入（签名令牌 `t`、包内 header、测试里的极端 now）。
    /// 门禁本身仍 fail-closed；格式化只负责别 panic、给出可读占位。
    #[test]
    fn format_extreme_unix_does_not_panic() {
        for t in [u64::MAX, i64::MAX as u64, u64::MAX - 1] {
            let s = format_unix_at_offset(t, 0);
            assert!(s.contains("超出可显示范围"), "t={t}: {s}");
            let _ = format_unix_utc(t);
            let _ = format_unix_local_zoned(t);
        }
    }

    #[test]
    fn offset_labels() {
        assert_eq!(offset_label(0), "UTC");
        assert_eq!(offset_label(8 * 3600), "UTC+8");
        assert_eq!(offset_label(-5 * 3600), "UTC-5");
        assert_eq!(offset_label(5 * 3600 + 30 * 60), "UTC+5:30");
        assert_eq!(offset_label(-(3 * 3600 + 30 * 60)), "UTC-3:30");
    }

    /// 本机偏移必须落在现实范围内，否则说明系统调用取错了。
    #[test]
    fn local_offset_is_plausible() {
        let off = local_offset_secs();
        assert!(
            (-12 * 3600..=14 * 3600).contains(&off),
            "本机时区偏移异常: {off} 秒"
        );
        assert_eq!(off % 900, 0, "偏移应是 15 分钟的整数倍，实际 {off}");
    }

    /// 学生看到的提示必须带时区标签，不能是裸 UTC。
    #[test]
    fn zoned_format_includes_offset() {
        let s = format_unix_local_zoned(1_704_067_200);
        assert!(s.contains("（UTC"), "缺少时区标注: {s}");
    }

    #[test]
    fn civil_roundtrip() {
        assert_eq!(format_unix_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_unix_utc(784111777), "1994-11-06 08:49:37");
    }
}

// ============================================================================
// 场次门禁判定（纯函数，可离线单测）
// ============================================================================

/// 门禁拒绝的原因。**必须可区分**，否则学生无从判断是自己输错学号还是时间没到。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GateError {
    #[error("考试尚未开始。当前网络时间 {now}，最早一场开始于 {first}")]
    NotStarted { now: String, first: String },
    #[error("当前网络时间 {now}，不在任何考试时间窗内（考试可能已结束）")]
    NotInWindow { now: String },
    #[error("包内没有任何场次")]
    NoSessions,
    #[error("场次 {id} 不存在")]
    UnknownSession { id: u32 },
    #[error("场次 {id} 不在当前时间窗内（该场时间为 {start} ~ {end}）")]
    SessionOutOfWindow { id: u32, start: String, end: String },
}

/// 一个可参与门禁判定的场次视图。
#[derive(Debug, Clone)]
pub struct SessionWindow {
    pub session_id: u32,
    pub start: u64,
    pub end: u64,
}

/// 门禁判定结果。
#[derive(Debug, Clone)]
pub struct GateDecision {
    /// 命中的场次编号
    pub session_id: u32,
    /// 当前网络时间
    pub now: u64,
    /// 是否因为时间窗重叠而自动取了一场
    pub overlapped: bool,
}

/// **门禁核心**：给定网络时间和候选场次，决定能进哪一场。
///
/// 安全约束（按重要性排序）：
///
/// 1. **时间窗是硬约束**：`explicit` 指定的场次如果不在当前时间窗内，
///    一律拒绝。这是 P0-A 的修复点——旧实现里 `explicit` 会直接返回，
///    完全跳过时间检查。
/// 2. 未指定场次时，只在时间窗内的场次里选；多个重叠时取 session_id 最小。
/// 3. 拒绝原因必须可区分（未开始 / 已结束 / 场次不存在 / 不在窗口）。
///
/// `now` 必须是**网络时间**，调用方不得用本机时钟。
pub fn decide_session(
    sessions: &[SessionWindow],
    explicit: Option<u32>,
    now: u64,
) -> Result<GateDecision, GateError> {
    if sessions.is_empty() {
        return Err(GateError::NoSessions);
    }

    // 先算时间窗内的场次——这是所有分支的共同前提。
    let in_window: Vec<&SessionWindow> = sessions
        .iter()
        .filter(|s| now >= s.start && now < s.end)
        .collect();

    // 指定了场次：必须在窗口内，否则拒绝。
    if let Some(id) = explicit {
        let target = sessions
            .iter()
            .find(|s| s.session_id == id)
            .ok_or(GateError::UnknownSession { id })?;
        if now < target.start || now >= target.end {
            return Err(GateError::SessionOutOfWindow {
                id,
                start: format_unix_local_zoned(target.start),
                end: format_unix_local_zoned(target.end),
            });
        }
        return Ok(GateDecision {
            session_id: id,
            now,
            overlapped: in_window.len() > 1,
        });
    }

    // 未指定：从窗口内选。
    match in_window.len() {
        0 => {
            let first = sessions.iter().map(|s| s.start).min().unwrap_or(0);
            if now < first {
                Err(GateError::NotStarted {
                    now: format_unix_local_zoned(now),
                    first: format_unix_local_zoned(first),
                })
            } else {
                Err(GateError::NotInWindow {
                    now: format_unix_local_zoned(now),
                })
            }
        }
        _ => {
            let chosen = in_window.iter().min_by_key(|s| s.session_id).expect("非空");
            Ok(GateDecision {
                session_id: chosen.session_id,
                now,
                overlapped: in_window.len() > 1,
            })
        }
    }
}

/// 严格 RFC3339 解析失败的原因。
///
/// **运行期解析包内时间必须用严格入口**（`parse_rfc3339_strict_checked`），
/// 且错误要能直接解释给学生/老师：要区分「根本没带时区」与「时区写法非法」，
/// 否则他们只会看到一句「时间格式错误」而不知道下一步做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Rfc3339StrictError {
    #[error(
        "时间缺少显式时区偏移：无偏移会被当作 UTC（UTC+8 考场会整体偏 8 小时）。\
         请写成 2026-12-20T09:00:00+08:00 或 2026-12-20T01:00:00Z"
    )]
    MissingTimezone,
    #[error(
        "时区偏移非法：只接受 -14:00 ~ +14:00（分钟 00~59），且必须写成 ±HH:MM / ±HHMM，如 +08:00、-05:30、Z"
    )]
    InvalidOffset,
    #[error(
        "日期或时间部分非法（例如 2026-02-31、2026-13-01、25:00、09:00:61）：\
         请检查日期与时分秒；正确形式如 2026-12-20T09:00:00+08:00 或 2026-12-20T01:00:00Z"
    )]
    Invalid,
}

/// 解析 RFC3339 时间（**宽松**，仅用于兼容旧产物/构建期历史数据）。
///
/// 支持 `2026-12-20T09:00:00+08:00`、`...Z`、`2026-12-20 09:00:00+08:00`。
///
/// **注意**：为了兼容旧包，这里对「没有时区偏移」的时间按 UTC 解释（见
/// [`parse_rfc3339_strict`] 的说明）。运行期从包/网络读到的时间**不得**用这个入口。
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    parse_rfc3339_impl(s, false)
}

/// 严格版：**必须**带显式时区（`Z` / `±HH:MM` / `±HHMM`），否则返回 `None`。
///
/// 为什么需要两个入口：`AGENTS.md` 的不变量是「时间必须带显式时区」，因为
/// `2026-12-20T09:00:00` 会被当成 UTC，对 UTC+8 的考场静默偏移 8 小时（早开/晚收）。
/// 构建期已有一道校验（`container::has_explicit_offset`），但包内 header 的时间是
/// 可被重加密的（R-04），运行期从包里读到的时间也必须按同一口径解释——用这个入口。
/// 旧包的兼容只走 `parse_rfc3339`。
///
/// 需要「可行动的错误」时用 [`parse_rfc3339_strict_checked`]。
pub fn parse_rfc3339_strict(s: &str) -> Option<u64> {
    parse_rfc3339_impl(s, true)
}

/// **运行期入口**：严格解析，并把失败原因分类成可行动的错误。
///
/// 客户端 `workflow` / 服务端从包内 header 读时间窗时必须用这个函数
/// （而不是返回 `Option` 的版本）：包内时间来自不可信输入（R-04 可重加密），
/// 失败要 fail-closed，且错误里要能看出是「缺时区」还是「格式/偏移非法」。
///
/// 合法写法：`2026-12-20T09:00:00+08:00`、`2026-12-20T01:00:00Z`、
/// `2026-12-20T09:00:00+0800`、`2026-12-20 09:00:00+08:00`。
pub fn parse_rfc3339_strict_checked(s: &str) -> Result<u64, Rfc3339StrictError> {
    match parse_rfc3339_impl(s, true) {
        Some(t) => Ok(t),
        None => Err(classify_strict_parse_failure(s)),
    }
}

/// 严格解析失败时区分「缺时区」/「偏移非法」/「日期时间非法」，供可行动报错使用。
///
/// 判据（P2 修复后的口径）：
/// 1. 宽松版能解析 ⇒ 唯一缺的是显式时区（最确定的结论）；
/// 2. 宽松版也失败 ⇒ **先检查日期部分**（年份/月份/日历日），日期非法直接判
///    `Invalid`；旧实现只看「时间部分里有没有 ±」，于是 `2026-02-31T09:00:00+08:00`
///    里合法的 `+08:00` 会被当成「偏移非法」，文案与输入自相矛盾；
/// 3. 再单独检查末尾的偏移候选：形如 `±HH:MM` / `±HHMM`（含写残的 `+8:00`、
///    `+080`）但数值/格式不合法 ⇒ `InvalidOffset`；
/// 4. 其余（时分秒非法、`Z` 前后有垃圾、完全不是日期时间）⇒ `Invalid`。
///
/// `+08:00junk` 判 `Invalid` 而不是 `InvalidOffset`：后缀不是偏移，整串都不合法。
fn classify_strict_parse_failure(s: &str) -> Rfc3339StrictError {
    if parse_rfc3339_impl(s, false).is_some() {
        return Rfc3339StrictError::MissingTimezone;
    }
    let trimmed = s.trim();
    let Some((date_part, rest)) = trimmed.split_once('T').or_else(|| trimmed.split_once(' '))
    else {
        return Rfc3339StrictError::Invalid;
    };
    if !date_part_is_valid(date_part) {
        return Rfc3339StrictError::Invalid;
    }
    // 末尾的 `Z` 是合法偏移写法；去掉后再找 ± 偏移候选。
    let rest = rest.strip_suffix(['Z', 'z']).unwrap_or(rest);
    if let Some(idx) = rest.rfind(['+', '-']) {
        let digits = &rest[idx + 1..];
        // 只有「不含字母/空白」的尾巴才是在尝试写偏移（全角数字也算写残的偏移）；
        // 带字母等说明是别的问题（如 `+08:00junk`），不能甩锅给偏移格式。
        let looks_like_offset = !digits.is_empty()
            && !digits
                .chars()
                .any(|c| c.is_ascii_alphabetic() || c.is_whitespace());
        if looks_like_offset && !offset_candidate_is_valid(digits) {
            return Rfc3339StrictError::InvalidOffset;
        }
    }
    Rfc3339StrictError::Invalid
}

/// 日期部分（`YYYY-MM-DD`）是否合法（含日历日校验：2 月 31 日非法）。
fn date_part_is_valid(date_part: &str) -> bool {
    let parts: Vec<&str> = date_part.split('-').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let (Ok(y), Ok(mo), Ok(da)) = (
        parts[0].parse::<i64>(),
        parts[1].parse::<i64>(),
        parts[2].parse::<i64>(),
    ) else {
        return false;
    };
    (1..=9999).contains(&y)
        && (1..=12).contains(&mo)
        && (1..=31).contains(&da)
        && da <= days_in_month(y, mo)
}

/// 偏移候选（不含符号）是否是合法的 RFC3339 偏移：`HH:MM` / `HHMM`，范围 ±14:00。
fn offset_candidate_is_valid(digits: &str) -> bool {
    let (h, m) = match digits.split_once(':') {
        Some((h, m)) => (h, m),
        None => match (digits.get(..2), digits.get(2..)) {
            (Some(h), Some(m)) => (h, m),
            _ => return false,
        },
    };
    if h.len() != 2
        || m.len() != 2
        || !h.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let (Ok(h), Ok(m)) = (h.parse::<i64>(), m.parse::<i64>()) else {
        return false;
    };
    (0..=14).contains(&h) && (0..=59).contains(&m) && !(h == 14 && m != 0)
}

fn parse_rfc3339_impl(s: &str, require_offset: bool) -> Option<u64> {
    let s = s.trim();
    let (date_part, rest) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let d: Vec<&str> = date_part.split('-').collect();
    if d.len() != 3 {
        return None;
    }
    let (y, mo, da): (i64, i64, i64) = (d[0].parse().ok()?, d[1].parse().ok()?, d[2].parse().ok()?);
    // 与 Python datetime 对齐，避免 days_from_civil 的 i64 乘法溢出。
    if !(1..=9999).contains(&y) || !(1..=12).contains(&mo) || !(1..=31).contains(&da) {
        return None;
    }
    // 日历合法性：只查 1..=31 会把 2026-02-31 静默算成 3 月 3 日。
    // 两端必须同时拦（Python 侧用 datetime.date 校验）。
    if da > days_in_month(y, mo) {
        return None;
    }

    let (time_part, offset_secs) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
        (t, 0i64)
    } else if let Some(idx) = rest.rfind(['+', '-']) {
        let (t, off) = rest.split_at(idx);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let o = &off[1..];
        // 同时接受 +08:00 与 +0800；先做 ASCII 检查，避免全角字符切片 panic。
        let (oh, om) = if let Some((h, m)) = o.split_once(':') {
            (h, m)
        } else if o.len() == 4 && o.is_ascii() {
            (&o[..2], &o[2..])
        } else {
            return None;
        };
        if oh.len() != 2 || om.len() != 2 || !oh.is_ascii() || !om.is_ascii() {
            return None;
        }
        let (oh, om): (i64, i64) = (oh.parse().ok()?, om.parse().ok()?);
        // RFC3339 最大合法偏移是 +14:00。
        if !(0..=14).contains(&oh) || !(0..=59).contains(&om) || (oh == 14 && om != 0) {
            return None;
        }
        let secs = sign * (oh * 3600 + om * 60);
        (t, secs)
    } else if require_offset {
        // 严格模式：没有 Z、也没有 ±HH:MM / ±HHMM。
        return None;
    } else {
        (rest, 0)
    };

    let t: Vec<&str> = time_part.split(':').collect();
    if t.len() < 2 {
        return None;
    }
    let h: i64 = t[0].parse().ok()?;
    let mi: i64 = t[1].parse().ok()?;
    let se: i64 = match t.get(2) {
        Some(x) => x.split('.').next().unwrap_or("0").parse().ok()?,
        None => 0,
    };
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=60).contains(&se) {
        return None;
    }

    let days = days_from_civil(y, mo, da) as i64;
    let local = days
        .checked_mul(86400)?
        .checked_add(h.checked_mul(3600)?)?
        .checked_add(mi.checked_mul(60)?)?
        .checked_add(se)?;
    let utc = local.checked_sub(offset_secs)?;
    if utc < 0 { None } else { Some(utc as u64) }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn win(id: u32, start: u64, end: u64) -> SessionWindow {
        SessionWindow {
            session_id: id,
            start,
            end,
        }
    }

    // 2026-12-20T09:00:00+08:00（实测值，勿手算）
    const T0900: u64 = 1_797_728_400;
    const T1100: u64 = 1_797_735_600; // +2h
    const T1300: u64 = 1_797_742_800; // +4h
    const T1500: u64 = 1_797_750_000; // +6h

    #[test]
    fn inside_window_is_allowed() {
        let s = [win(1, T0900, T1100)];
        let d = decide_session(&s, None, T0900 + 60).unwrap();
        assert_eq!(d.session_id, 1);
    }

    /// **P0-A 回归**：显式指定场次不能绕过时间窗。
    #[test]
    fn explicit_session_cannot_bypass_window() {
        let s = [win(7, T0900, T1100)];
        // 现在远早于窗口（模拟 2026-10 考 2027-06 的试）
        let err = decide_session(&s, Some(7), T0900 - 86_400 * 200).unwrap_err();
        assert!(
            matches!(err, GateError::SessionOutOfWindow { id: 7, .. }),
            "显式指定场次时，时间窗外必须拒绝，实际: {err:?}"
        );
    }

    #[test]
    fn explicit_session_after_window_is_rejected() {
        let s = [win(7, T0900, T1100)];
        let err = decide_session(&s, Some(7), T1100 + 1).unwrap_err();
        assert!(matches!(err, GateError::SessionOutOfWindow { .. }));
    }

    #[test]
    fn explicit_unknown_session_is_rejected() {
        let s = [win(1, T0900, T1100)];
        let err = decide_session(&s, Some(99), T0900 + 60).unwrap_err();
        assert!(matches!(err, GateError::UnknownSession { id: 99 }));
    }

    #[test]
    fn explicit_session_inside_window_is_allowed() {
        let s = [win(1, T0900, T1100), win(2, T1300, T1500)];
        let d = decide_session(&s, Some(2), T1300 + 10).unwrap();
        assert_eq!(d.session_id, 2);
    }

    #[test]
    fn before_all_sessions_reports_not_started() {
        let s = [win(1, T0900, T1100)];
        let err = decide_session(&s, None, T0900 - 100).unwrap_err();
        assert!(matches!(err, GateError::NotStarted { .. }));
    }

    /// 学生看到的提示必须是本地时间并带时区。
    ///
    /// 曾经用 UTC 显示：学生本地 18:28 却看到 10:28，会以为程序算错了时间。
    /// 这里直接断言用户可见文案，避免以后又被改回 UTC。
    #[test]
    fn not_started_message_is_local_and_zoned() {
        let s = [win(1, T0900, T1100)];
        let err = decide_session(&s, None, T0900 - 100).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("（UTC"), "提示缺少时区标注: {text}");
        assert!(text.contains("考试尚未开始"), "提示文案变了: {text}");
    }

    /// 窗口外解锁的提示同样要带时区。
    #[test]
    fn out_of_window_message_is_local_and_zoned() {
        let s = [win(1, T0900, T1100)];
        let err = decide_session(&s, Some(1), T1100 + 100).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("（UTC"), "提示缺少时区标注: {text}");
    }

    #[test]
    fn after_all_sessions_reports_not_in_window() {
        let s = [win(1, T0900, T1100)];
        let err = decide_session(&s, None, T1100 + 100).unwrap_err();
        assert!(matches!(err, GateError::NotInWindow { .. }));
    }

    #[test]
    fn empty_sessions_is_error() {
        assert_eq!(
            decide_session(&[], None, 0).unwrap_err(),
            GateError::NoSessions
        );
    }

    /// P3-2：极端 now 进入 decide_session 的错误分支时也必须能格式化（而不是 panic）。
    #[test]
    fn decide_session_extreme_now_does_not_panic() {
        let s = [win(1, T0900, T1100)];
        let err = decide_session(&s, None, u64::MAX).unwrap_err();
        assert!(
            err.to_string().contains("超出可显示范围"),
            "极端 now 的错误信息应给出占位而不是 panic: {err}"
        );
    }

    #[test]
    fn overlapping_windows_pick_smallest_id_and_flag() {
        let s = [win(5, T0900, T1100), win(3, T0900, T1100)];
        let d = decide_session(&s, None, T0900 + 10).unwrap();
        assert_eq!(d.session_id, 3);
        assert!(d.overlapped, "重叠时应收起提示");
    }

    #[test]
    fn boundary_start_inclusive_end_exclusive() {
        let s = [win(1, T0900, T1100)];
        assert!(decide_session(&s, None, T0900).is_ok(), "开始瞬间应放行");
        assert!(decide_session(&s, None, T1100).is_err(), "结束瞬间应拒绝");
        assert!(
            decide_session(&s, None, T0900 - 1).is_err(),
            "开始前 1 秒应拒绝"
        );
        assert!(
            decide_session(&s, None, T1100 + 1).is_err(),
            "结束后 1 秒应拒绝"
        );
    }

    #[test]
    fn parse_rfc3339_offsets() {
        assert_eq!(parse_rfc3339("2026-12-20T09:00:00+08:00"), Some(T0900));
        assert_eq!(parse_rfc3339("2026-12-20T09:00:00+0800"), Some(T0900));
        assert_eq!(parse_rfc3339("2026-12-20T01:00:00Z"), Some(T0900));
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("1994-11-06T08:49:37Z"), Some(784111777));
        assert!(parse_rfc3339("not-a-date").is_none());
        assert!(parse_rfc3339("2026-13-01T00:00:00Z").is_none());
        assert_eq!(parse_rfc3339("2026-12-20T09:00:00+0800"), Some(T0900));
        assert!(parse_rfc3339("2026-12-20T09:00:00+８0").is_none());
        assert!(parse_rfc3339("2026-12-20T09:00:00+14:59").is_none());
        assert!(parse_rfc3339("2026-12-20T09:00:00-1:00").is_none());
        assert!(parse_rfc3339("99999-01-01T00:00:00Z").is_none());
    }

    /// 严格版：必须带显式时区，否则 `None`（旧包的宽松解析仍走 `parse_rfc3339`）。
    ///
    /// 为什么重要：`2026-12-20T09:00:00` 没有偏移时会被当成 UTC，UTC+8 的考场整体
    /// 偏移 8 小时。包内 header 可被重加密（R-04），运行期读时间必须按同一口径拒绝。
    #[test]
    fn parse_rfc3339_strict_requires_explicit_offset() {
        // 合法写法：Z / ±HH:MM / ±HHMM
        assert_eq!(
            parse_rfc3339_strict("2026-12-20T09:00:00+08:00"),
            Some(T0900)
        );
        assert_eq!(
            parse_rfc3339_strict("2026-12-20T09:00:00+0800"),
            Some(T0900)
        );
        assert_eq!(parse_rfc3339_strict("2026-12-20T01:00:00Z"), Some(T0900));
        assert_eq!(parse_rfc3339_strict("2026-12-20 01:00:00Z"), Some(T0900));

        // 没有偏移：严格版拒绝，宽松版仍按 UTC 接受（兼容旧包）
        assert_eq!(parse_rfc3339_strict("2026-12-20T01:00:00"), None);
        assert_eq!(parse_rfc3339("2026-12-20T01:00:00"), Some(T0900));

        // 其它非法写法
        assert_eq!(parse_rfc3339_strict("2026-12-20"), None);
        assert_eq!(parse_rfc3339_strict("not-a-date"), None);
        assert_eq!(parse_rfc3339_strict("2026-02-31T00:00:00Z"), None);
    }

    /// S-P2-1：运行期严格入口把失败原因分类成可行动错误（客户端/服务端调用点用）。
    #[test]
    fn parse_rfc3339_strict_checked_classifies_failures() {
        use Rfc3339StrictError::*;

        // 合法：Z / ±HH:MM / ±HHMM / 空格分隔的日期时间
        for ok in [
            "2026-12-20T09:00:00+08:00",
            "2026-12-20T09:00:00+0800",
            "2026-12-20T01:00:00Z",
            "2026-12-20 09:00:00+08:00",
        ] {
            assert_eq!(
                parse_rfc3339_strict_checked(ok),
                Ok(T0900),
                "合法时间必须接受: {ok}"
            );
        }

        // 缺时区：错误必须指出「时区」，而不是笼统的格式错误
        for missing in ["2026-12-20T09:00:00", "2026-12-20 09:00:00"] {
            let err = parse_rfc3339_strict_checked(missing).unwrap_err();
            assert_eq!(err, MissingTimezone, "{missing} 应判为缺时区");
            assert!(
                err.to_string().contains("时区"),
                "缺时区错误必须点明时区: {err}"
            );
        }

        // 偏移非法：单独一类，错误指出合法范围
        for bad in [
            "2026-12-20T09:00:00+15:00",
            "2026-12-20T09:00:00+14:59",
            "2026-12-20T09:00:00-1:00",
            "2026-12-20T09:00:00+08:60",
            "2026-12-20T09:00:00+８0",
        ] {
            let err = parse_rfc3339_strict_checked(bad).unwrap_err();
            assert_eq!(err, InvalidOffset, "{bad} 应判为偏移非法");
            assert!(
                err.to_string().contains("偏移"),
                "偏移错误必须点明偏移: {err}"
            );
        }

        // 其它格式/日历非法
        for bad in ["not-a-date", "2026-12-20", "2026-02-31T00:00:00Z"] {
            assert_eq!(
                parse_rfc3339_strict_checked(bad),
                Err(Invalid),
                "{bad} 应判为格式非法"
            );
        }
    }

    /// **P2 回归**：严格解析失败的原因必须分类正确。
    ///
    /// 旧实现只要「时间部分里出现 ± 号」就判 `InvalidOffset`——哪怕那是合法的 `+08:00`。
    /// 于是 `2026-02-31T09:00:00+08:00` 被报成「时区偏移非法」，文案与输入的 `+08:00`
    /// 直接打架，把排障引向错误方向（该改的是日期，不是偏移）。
    ///
    /// 分类口径：
    /// - 日期/时分秒本身非法（偏移合法或不构成偏移）→ `Invalid`；
    /// - 偏移写法/范围非法（±HH:MM、±HHMM 或数值越界）→ `InvalidOffset`；
    /// - 时间本身合法、只是没写偏移 → `MissingTimezone`。
    #[test]
    fn strict_parse_classification_separates_datetime_from_offset() {
        use Rfc3339StrictError::*;

        // 日期/时间非法（偏移合法）：必须判 Invalid，不能甩锅给偏移。
        for bad in [
            "2026-02-31T09:00:00+08:00",
            "2026-13-01T09:00:00+08:00",
            "2026-12-32T09:00:00+08:00",
            "2026-12-20T25:00:00+08:00",
            "2026-12-20T09:60:00+08:00",
            "2026-12-20T09:00:61+08:00",
            "0000-01-01T00:00:00+08:00",
            "2026-02-31T00:00:00Z",
            "2026-12-20T25:00:00Z",
        ] {
            let err = parse_rfc3339_strict_checked(bad).unwrap_err();
            assert_eq!(err, Invalid, "{bad} 应判为日期/时间非法，而不是偏移非法");
            assert!(
                err.to_string().contains("日期") || err.to_string().contains("时间"),
                "Invalid 文案必须指向日期/时间：{err}"
            );
        }

        // 偏移本身非法（日期时间合法）：±HH:MM / ±HHMM 形式，数值越界或写法不对。
        for bad in [
            "2026-12-20T09:00:00+15:00",
            "2026-12-20T09:00:00+14:59",
            "2026-12-20T09:00:00-15:00",
            "2026-12-20T09:00:00+08:60",
            "2026-12-20T09:00:00+8:00",
            "2026-12-20T09:00:00+080",
        ] {
            let err = parse_rfc3339_strict_checked(bad).unwrap_err();
            assert_eq!(err, InvalidOffset, "{bad} 应判为偏移非法");
            assert!(
                err.to_string().contains("偏移"),
                "偏移错误必须点明偏移：{err}"
            );
        }

        // 偏移后面粘了垃圾：整串都不是合法 RFC3339，判 Invalid（不是偏移数值问题）。
        for bad in [
            "2026-12-20T09:00:00+08:00junk",
            "2026-12-20T09:00:00+08:00UTC",
        ] {
            assert_eq!(
                parse_rfc3339_strict_checked(bad),
                Err(Invalid),
                "{bad} 应判为整体格式非法"
            );
        }

        // 缺时区：合法时间 + 没写偏移，仍必须单独一类（代码里的 MissingTimezone 分支）。
        for missing in ["2026-12-20T09:00:00", "2026-12-20 09:00:00"] {
            assert_eq!(parse_rfc3339_strict_checked(missing), Err(MissingTimezone));
        }

        // 合法输入不能被分类逻辑带偏（回归：分类只在失败路径上）。
        for ok in [
            "2026-12-20T09:00:00+08:00",
            "2026-12-20T01:00:00Z",
            "2026-12-20T09:00:00-05:30",
            "2026-12-20T09:00:00+0800",
        ] {
            assert!(parse_rfc3339_strict_checked(ok).is_ok(), "{ok} 必须接受");
        }
    }

    /// S-P2-1 兼容性：旧包（v6/v7）里合法时间的**黄金样例**必须仍按严格入口解析成功。
    ///
    /// 样例取自 `crates/client/src/workflow.rs::unlocks_legacy_v6_v7_packages`
    /// 的旧包 fixture（v6/v7 构建期已有显式时区校验，所以它们都带偏移）。
    /// 期望值是独立手算的 Unix 秒（不是用被测函数算出来的），防止解析器悄悄改语义。
    #[test]
    fn legacy_package_times_parse_strictly_as_golden() {
        // 2026-01-01T09:00:00+08:00 == 2026-01-01T01:00:00Z
        assert_eq!(
            parse_rfc3339_strict_checked("2026-01-01T09:00:00+08:00"),
            Ok(1_767_229_200)
        );
        // 2026-12-31T11:00:00+08:00 == 2026-12-31T03:00:00Z
        assert_eq!(
            parse_rfc3339_strict_checked("2026-12-31T11:00:00+08:00"),
            Ok(1_798_686_000)
        );
        // 旧包另一种常见的 Z 写法：2026-10-23T11:00:00+08:00 == 03:00Z
        assert_eq!(
            parse_rfc3339_strict_checked("2026-10-23T03:00:00Z"),
            Ok(1_792_724_400)
        );
        // 同一个值用 `+0800`（旧清单也用过）必须等价
        assert_eq!(
            parse_rfc3339_strict_checked("2026-10-23T11:00:00+0800"),
            Ok(1_792_724_400)
        );
        // 宽松入口对这些合法时间当然也一致（旧客户端路径不受影响）
        for s in [
            "2026-01-01T09:00:00+08:00",
            "2026-12-31T11:00:00+08:00",
            "2026-10-23T03:00:00Z",
        ] {
            assert_eq!(parse_rfc3339(s), parse_rfc3339_strict(s), "{s}");
        }
    }
}

#[cfg(test)]
mod signed_token_tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn config(key: &SigningKey) -> TimeConfig {
        TimeConfig {
            mode: "require".into(),
            url: "https://time.example.com/time".into(),
            pubkey: base64::engine::general_purpose::STANDARD
                .encode(key.verifying_key().to_bytes()),
            max_skew: 300,
        }
    }

    fn body(key: &SigningKey, t: u64, nonce: &str) -> String {
        let sig = key.sign(format!("{t}:{nonce}").as_bytes());
        format!(
            r#"{{"t":{t},"n":"{nonce}","sig":"{}"}}"#,
            base64::engine::general_purpose::STANDARD.encode(sig.to_bytes())
        )
    }

    #[test]
    fn accepts_valid_signed_token() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let nonce = "abc123";
        assert_eq!(
            verify_signed_token(&config(&key), &body(&key, 1_760_000_000, nonce), nonce).unwrap(),
            1_760_000_000
        );
    }

    #[test]
    fn rejects_wrong_nonce_and_tamper() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let nonce = "abc123";
        assert!(
            verify_signed_token(&config(&key), &body(&key, 1_760_000_000, "other"), nonce).is_err()
        );
        let mut text = body(&key, 1_760_000_000, nonce);
        text = text.replace("1760000000", "1760000001");
        assert!(verify_signed_token(&config(&key), &text, nonce).is_err());
    }

    #[test]
    fn nonce_is_32_hex() {
        let n = make_nonce();
        assert_eq!(n.len(), 32);
        assert!(n.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn rejects_malformed_json() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        assert!(verify_signed_token(&config(&key), "not json", "abc").is_err());
    }

    #[test]
    fn rejects_wrong_key() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let other = SigningKey::from_bytes(&[8u8; 32]);
        let nonce = "abc123";
        assert!(
            verify_signed_token(&config(&other), &body(&key, 1_760_000_000, nonce), nonce).is_err()
        );
    }

    /// P3-2：签名合法但 `t` 极端时必须拒绝，而不是把极端值传给下游格式化。
    ///
    /// `t` 由签名时间服务给出；协议已声明「不保证服务本身正确」（私钥持有者可签任意值）。
    /// 极端值会让 `format_unix_at_offset` 在 debug 构建下 panic（release 回绕），
    /// 所以这里按 2000–2100 年限幅，边界内仍接受。
    #[test]
    fn rejects_extreme_token_time() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let nonce = "abc123";
        for t in [
            0u64,
            1,
            946_684_799,   // 2000-01-01 前 1 秒
            4_102_444_800, // 2100-01-01（开区间上界）
            i64::MAX as u64,
            u64::MAX,
        ] {
            let err = verify_signed_token(&config(&key), &body(&key, t, nonce), nonce)
                .expect_err(&format!("t={t} 必须被拒绝"));
            assert!(err.contains("超出允许范围"), "t={t} 的错误信息: {err}");
        }
        // 边界内仍接受
        assert_eq!(
            verify_signed_token(&config(&key), &body(&key, 946_684_800, nonce), nonce).unwrap(),
            946_684_800
        );
        assert_eq!(
            verify_signed_token(&config(&key), &body(&key, 4_102_444_799, nonce), nonce).unwrap(),
            4_102_444_799
        );
    }
}
