//! 提交账本（#4「一机一次提交」）。
//!
//! ## 要解决的问题
//!
//! 学生交卷后，答题卡就会冻结；但如果他**删掉答题卡**再重启客户端，旧实现
//! 找不到可恢复的卡，会生成一张新的空卡并重新开始作答。服务端模式有收据哈希链，
//! 离线模式没有服务器可问，只能在**本机**留一个交卷标记。
//!
//! ## 三个位置（全部 best-effort）
//!
//! 1. 用户数据目录 `<ExamSystem>/submitted/`（Windows 是 `%LOCALAPPDATA%`）；
//! 2. Windows 注册表 `HKCU\Software\EncryptedExamSystem\Submitted`；
//! 3. 答题卡同目录的隐藏文件 `.submitted-<学号>-<场次>-<指纹前 8 位>`。
//!
//! 三处任意一处可读即视为「本机已交卷」；匹配到账本却一处都解不开时按**拦截**
//! 处理（fail-closed）——宁可误拦让监考重置，也不能让学生删卡重考。
//!
//! ## 安全边界（如实声明）
//!
//! 账本密钥由 `K_manifest` 派生，而 `K_manifest` 就在学生端 exe 里，因此
//! **它只能挡"随手删卡重考"，挡不住有心人**（可以删账本、换机器、反编译）。
//! 这一点与答题卡加密是同一层防护，不是服务端级的防重放。
//!
//! 账本里只存 `{学生, 场次, 试卷指纹, 交卷时间}`，不含任何答案。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// 加密账本的 hex 文本前缀。看到这个前缀才尝试解密，避免把任意垃圾文件当账本。
pub const MAGIC_PREFIX: &str = "EESSUBMIT1:";

/// HKDF 用途标签：与答题卡、payload 的标签区分开，避免密钥复用。
const HKDF_INFO: &str = "submitted-ledger-v1";

/// 单个账本文本的长度上限（正常约 300 字节 hex；上限用于防止读到超大文件）。
const MAX_LEDGER_TEXT: usize = 8 * 1024;

/// 注册表子键。
#[cfg(windows)]
const REG_SUBKEY: &str = "Software\\EncryptedExamSystem\\Submitted";

/// 注册表位置的人读描述（CLI 打印"删了哪些位置"用）。
const REG_LABEL: &str = "注册表 HKCU\\Software\\EncryptedExamSystem\\Submitted";

/// 一条交卷记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmissionRecord {
    /// 账本格式版本；目前只有 1。
    pub v: u32,
    pub student: u64,
    pub session: u32,
    /// 交卷时那份试卷的指纹（完整 blake3 hex）。
    pub fingerprint: String,
    /// 交卷时间（Unix 秒）。
    pub at: u64,
}

impl SubmissionRecord {
    pub fn new(student: u64, session: u32, fingerprint: &str, at: u64) -> Self {
        Self {
            v: 1,
            student,
            session,
            fingerprint: fingerprint.to_string(),
            at,
        }
    }
}

/// 账本查询结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerState {
    /// 找到一条有效记录：本机已交过这一场。
    Found(SubmissionRecord),
    /// 找到了匹配学号/场次的账本，但解不开/内容非法。按已交卷拦截（fail-closed）。
    Corrupted,
    /// 没有找到任何相关账本。
    None,
}

/// 三处账本位置。
///
/// 抽成可构造的数据而不是在函数里直接读环境变量，测试才能指向 `target/` 下的
/// 临时目录（本机 MSYS 下 `std::env::temp_dir()` 指向 `/tmp`，原生进程写不进去）。
#[derive(Debug, Clone, Default)]
pub struct LedgerPaths {
    /// 用户数据目录下的 `submitted/`；机器没有可写用户目录时是 `None`。
    pub data_submitted_dir: Option<PathBuf>,
    /// 答题卡所在目录（写/查隐藏文件）；答题卡路径未知时是 `None`。
    pub sheet_dir: Option<PathBuf>,
    /// 是否写/查 Windows 注册表（非 Windows 关闭）。
    pub registry: bool,
}

impl LedgerPaths {
    /// 生产环境的三处位置。
    ///
    /// `sheet_dir` 是答题卡所在目录（不是文件本身）：隐藏账本与答题卡放一起，
    /// 老师按目录收卡时能一并看到/拷走。
    pub fn for_machine(sheet_dir: Option<&Path>) -> Self {
        Self {
            data_submitted_dir: crate::paths::user_data_dir().map(|dir| dir.join("submitted")),
            sheet_dir: sheet_dir.map(Path::to_path_buf),
            registry: cfg!(windows),
        }
    }
}

/// 写入结果：成功的位置与失败的原因分列，供界面/CLI 如实展示。
#[derive(Debug, Clone, Default)]
pub struct WriteReport {
    /// 写入成功的位置（人读描述）。
    pub written: Vec<String>,
    /// 写入失败的位置 + 原因。
    pub errors: Vec<String>,
}

impl WriteReport {
    /// 是否至少有一处成功。
    pub fn any_written(&self) -> bool {
        !self.written.is_empty()
    }
}

/// 重置范围。
pub struct ResetScope<'a> {
    pub student: u64,
    pub session: u32,
    /// 可选：只重置这份试卷指纹（前 8 位用于匹配文件名）。
    /// `None` = 该学生该场次的所有试卷指纹都重置。
    pub fingerprint: Option<&'a str>,
}

/// 重置结果：删了哪些位置、哪些记录解不开、哪里出错。
#[derive(Debug, Clone, Default)]
pub struct ClearReport {
    /// 实际删除的位置（人读描述）。
    pub deleted: Vec<String>,
    /// 命中但记录解不开（仍然删掉，但要在 CLI 里说明）。
    pub corrupted: Vec<String>,
    pub errors: Vec<String>,
}

/// 账本密钥：`HKDF(K_manifest, salt = "", info = "submitted-ledger-v1")`。
fn ledger_key(k_manifest: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    common::crypto::hkdf_derive(k_manifest, b"", HKDF_INFO)
}

/// AAD 绑定学号/场次：账本文件被改名到别的学生名下会解密失败。
fn aad(student: u64, session: u32) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..8].copy_from_slice(&student.to_le_bytes());
    out[8..].copy_from_slice(&session.to_le_bytes());
    out
}

/// 把记录加密成带前缀的 hex 文本。
fn encode_record(k_manifest: &[u8; 32], record: &SubmissionRecord) -> Result<String, String> {
    let key = ledger_key(k_manifest);
    let plaintext = serde_json::to_vec(record).map_err(|e| format!("序列化提交记录失败：{e}"))?;
    let cipher = common::crypto::encrypt(&key, &plaintext, &aad(record.student, record.session))
        .map_err(|e| format!("加密提交记录失败：{e}"))?;
    Ok(format!("{MAGIC_PREFIX}{}", hex::encode(cipher)))
}

/// 解密并校验账本文本。任何一步失败都返回可展示的原因（不 panic）。
fn decode_record(
    k_manifest: &[u8; 32],
    student: u64,
    session: u32,
    raw: &str,
) -> Result<SubmissionRecord, String> {
    let raw = raw.trim();
    if raw.len() > MAX_LEDGER_TEXT {
        return Err("账本文本过大（超过上限）".into());
    }
    let body = raw
        .strip_prefix(MAGIC_PREFIX)
        .ok_or_else(|| "账本前缀不正确".to_string())?;
    let bytes = hex::decode(body).map_err(|_| "账本不是合法 hex".to_string())?;
    let key = ledger_key(k_manifest);
    let plaintext = common::crypto::decrypt(&key, &bytes, &aad(student, session))
        .map_err(|_| "解密失败（密钥不匹配或内容被改动）".to_string())?;
    let record: SubmissionRecord =
        serde_json::from_slice(&plaintext).map_err(|e| format!("记录内容非法：{e}"))?;
    if record.v != 1 {
        return Err(format!("不支持的账本版本 {}", record.v));
    }
    if record.fingerprint.len() > 128 {
        return Err("试卷指纹字段过长".into());
    }
    if record.student != student || record.session != session {
        return Err("账本内容与文件名不一致".into());
    }
    Ok(record)
}

/// 试卷指纹前 8 位（文件名段）。
///
/// **必须消毒**：指纹可能来自包内 header 或教师命令行参数，直接拼进文件名
/// 会变成路径穿越（仓库里 `exam_id` 拼路径已踩过一次）。只保留 ASCII 字母数字。
fn fingerprint_short(fingerprint: &str) -> String {
    let out: String = fingerprint
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

/// 文件名去掉 `.ledger` 后的 stem；注册表 value 名与隐藏文件名都用它。
fn ledger_file_stem(student: u64, session: u32, fingerprint: &str) -> String {
    format!(
        "submitted-{student}-{session}-{}",
        fingerprint_short(fingerprint)
    )
}

/// 文件名（stem）是否属于这个学生/场次（可选限定指纹前 8 位）。
fn stem_matches(stem: &str, student: u64, session: u32, expected_short: Option<&str>) -> bool {
    let prefix = format!("submitted-{student}-{session}-");
    let Some(short) = stem.strip_prefix(&prefix) else {
        return false;
    };
    expected_short.is_none_or(|want| short == want)
}

/// 写一处文本文件（自动建目录）。
fn write_text(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text.as_bytes())
}

/// 读取一处文本文件；超过上限直接当损坏（返回错误）。
fn read_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("读取失败：{e}"))?;
    if meta.len() > MAX_LEDGER_TEXT as u64 {
        return Err("文件过大".into());
    }
    std::fs::read_to_string(path).map_err(|e| format!("读取失败：{e}"))
}

/// 写三处账本（best-effort，至少一处成功即可）。
pub fn write_record(
    k_manifest: &[u8; 32],
    record: &SubmissionRecord,
    paths: &LedgerPaths,
) -> WriteReport {
    let mut report = WriteReport::default();
    let encoded = match encode_record(k_manifest, record) {
        Ok(text) => text,
        Err(e) => {
            // 加密失败只可能是内存/序列化问题；三处都写不了，交给界面告警。
            report.errors.push(e);
            return report;
        }
    };
    let stem = ledger_file_stem(record.student, record.session, &record.fingerprint);

    // 1) 用户数据目录。
    match &paths.data_submitted_dir {
        Some(dir) => {
            let path = dir.join(format!("{stem}.ledger"));
            match write_text(&path, &encoded) {
                Ok(()) => report.written.push(format!("文件：{}", path.display())),
                Err(e) => report.errors.push(format!("文件：{}：{e}", path.display())),
            }
        }
        None => report
            .errors
            .push("文件：用户数据目录不可用（未设置 LOCALAPPDATA/XDG_DATA_HOME）".into()),
    }

    // 2) Windows 注册表。
    if paths.registry {
        match registry_write(&stem, &encoded) {
            Ok(()) => report.written.push(format!("{REG_LABEL}\\{stem}")),
            Err(e) => report.errors.push(format!("{REG_LABEL}\\{stem}：{e}")),
        }
    }

    // 3) 答题卡同目录隐藏文件。
    match &paths.sheet_dir {
        Some(dir) => {
            let path = dir.join(format!(".{stem}"));
            match write_text(&path, &encoded) {
                Ok(()) => report.written.push(format!("文件：{}", path.display())),
                Err(e) => report.errors.push(format!("文件：{}：{e}", path.display())),
            }
        }
        None => report
            .errors
            .push("隐藏文件：答题卡目录未知（答题卡没有落盘路径）".into()),
    }

    report
}

/// 查询「本机是否已交过这个学生这一场」。
///
/// 三处任意一处可读即 `Found`；匹配到账本但全部解不开时返回 `Corrupted`
/// （按已交卷拦截，fail-closed）。
pub fn lookup(
    k_manifest: &[u8; 32],
    student: u64,
    session: u32,
    paths: &LedgerPaths,
) -> LedgerState {
    // 候选：(位置描述, 原始文本)。只收集文件名属于这个学生/场次的账本。
    let mut candidates: Vec<(String, String)> = Vec::new();

    if let Some(dir) = &paths.data_submitted_dir {
        collect_file_candidates(dir, student, session, false, &mut candidates);
    }
    if paths.registry {
        for (stem, value) in registry_read_all() {
            if stem_matches(&stem, student, session, None) {
                candidates.push((format!("{REG_LABEL}\\{stem}"), value));
            }
        }
    }
    if let Some(dir) = &paths.sheet_dir {
        collect_file_candidates(dir, student, session, true, &mut candidates);
    }

    let mut corrupted = false;
    for (_label, raw) in candidates {
        match decode_record(k_manifest, student, session, &raw) {
            Ok(record) => return LedgerState::Found(record),
            Err(_) => corrupted = true,
        }
    }
    if corrupted {
        LedgerState::Corrupted
    } else {
        LedgerState::None
    }
}

/// 从目录里收集属于该学生/场次的账本文件：`hidden=false` 收 `*.ledger`，
/// `hidden=true` 收 `.submitted-*` 隐藏文件。
fn collect_file_candidates(
    dir: &Path,
    student: u64,
    session: u32,
    hidden: bool,
    out: &mut Vec<(String, String)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(stem) = entry_stem(&entry.file_name().to_string_lossy(), hidden) else {
            continue;
        };
        if !stem_matches(&stem, student, session, None) {
            continue;
        }
        let label = entry.path().display().to_string();
        // 文件存在但读不了：塞一条空文本，让上层按损坏处理（fail-closed）。
        let text = read_text(&entry.path()).unwrap_or_default();
        out.push((label, text));
    }
}

/// 从文件名解析账本 stem：`*.ledger` → 去后缀；隐藏文件 → 去前导 `.`。
fn entry_stem(name: &str, hidden: bool) -> Option<String> {
    if hidden {
        let rest = name.strip_prefix('.')?;
        if rest.contains('.') {
            return None;
        }
        Some(rest.to_string())
    } else {
        Some(name.strip_suffix(".ledger")?.to_string())
    }
}

/// 删除三处账本（教师重置用）。**只删账本，不删答题卡。**
///
/// 即使某条记录解不开也会删除——教师的重置操作必须能清掉损坏残留，
/// 否则学生会永远被拦在门外。
pub fn clear(k_manifest: &[u8; 32], scope: &ResetScope<'_>, paths: &LedgerPaths) -> ClearReport {
    let mut report = ClearReport::default();
    let expected_short = scope.fingerprint.map(fingerprint_short);

    // 1) 用户数据目录。
    if let Some(dir) = &paths.data_submitted_dir {
        clear_files(
            dir,
            scope,
            expected_short.as_deref(),
            false,
            k_manifest,
            &mut report,
        );
    }

    // 2) 注册表：先按名字匹配，再逐条删除。
    if paths.registry {
        for (stem, value) in registry_read_all() {
            if !stem_matches(
                &stem,
                scope.student,
                scope.session,
                expected_short.as_deref(),
            ) {
                continue;
            }
            let label = format!("{REG_LABEL}\\{stem}");
            if decode_record(k_manifest, scope.student, scope.session, &value).is_err() {
                report.corrupted.push(label.clone());
            }
            match registry_delete(&stem) {
                Ok(true) => report.deleted.push(label),
                Ok(false) => report.errors.push(format!("{label}：删除时已不存在")),
                Err(e) => report.errors.push(format!("{label}：{e}")),
            }
        }
    }

    // 3) 答题卡同目录隐藏文件。
    if let Some(dir) = &paths.sheet_dir {
        clear_files(
            dir,
            scope,
            expected_short.as_deref(),
            true,
            k_manifest,
            &mut report,
        );
    }

    report
}

/// 删除目录里匹配的账本文件。
fn clear_files(
    dir: &Path,
    scope: &ResetScope<'_>,
    expected_short: Option<&str>,
    hidden: bool,
    k_manifest: &[u8; 32],
    report: &mut ClearReport,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(stem) = entry_stem(&entry.file_name().to_string_lossy(), hidden) else {
            continue;
        };
        if !stem_matches(&stem, scope.student, scope.session, expected_short) {
            continue;
        }
        let label = entry.path().display().to_string();
        if let Ok(text) = read_text(&entry.path())
            && decode_record(k_manifest, scope.student, scope.session, &text).is_err()
        {
            report.corrupted.push(label.clone());
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => report.deleted.push(label),
            Err(e) => report.errors.push(format!("{label}：{e}")),
        }
    }
}

// ---------------------------------------------------------------- Windows 注册表

#[cfg(windows)]
fn registry_write(stem: &str, value: &str) -> Result<(), String> {
    registry_impl::write_value(stem, value)
}

#[cfg(not(windows))]
fn registry_write(_stem: &str, _value: &str) -> Result<(), String> {
    Err("当前平台没有注册表".into())
}

#[cfg(windows)]
fn registry_read_all() -> Vec<(String, String)> {
    registry_impl::read_values()
}

#[cfg(not(windows))]
fn registry_read_all() -> Vec<(String, String)> {
    Vec::new()
}

#[cfg(windows)]
fn registry_delete(stem: &str) -> Result<bool, String> {
    registry_impl::delete_value(stem)
}

#[cfg(not(windows))]
fn registry_delete(_stem: &str) -> Result<bool, String> {
    Ok(false)
}

#[cfg(windows)]
mod registry_impl {
    //! 直接用 windows-sys 调 Win32 注册表 API：只有 CRUD 四个函数，不值得为它
    //! 引入 `winreg` 之类的第三方依赖（还要多维护一份 Cargo.lock）。

    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WIN32_ERROR,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ, RegCloseKey, RegCreateKeyW,
        RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, RegSetValueExW,
    };

    use super::REG_SUBKEY;

    /// 值名上限（UTF-16 字符数）。账本 stem 约 40 字符，256 足够。
    const NAME_BUF: usize = 256;
    /// 单个值的数据缓冲上限（字节）。正常账本约 400 字节；超过按异常跳过。
    const VALUE_BUF: usize = 4096;
    /// 值数量上限：防御异常多的值（正常机器上只有个位数）。
    const MAX_VALUES: u32 = 4096;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 打开（`create = true` 时创建）账本子键。
    fn open_key(access: u32, create: bool) -> Result<HKEY, String> {
        let subkey = wide(REG_SUBKEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        // SAFETY: 参数都是本进程内合法指针；hkey 在返回后由 open_key 的调用方关闭。
        let rc = unsafe {
            if create {
                RegCreateKeyW(HKEY_CURRENT_USER, subkey.as_ptr(), &mut hkey)
            } else {
                RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, access, &mut hkey)
            }
        };
        if rc != ERROR_SUCCESS {
            return Err(format!("打开注册表子键失败（错误码 {rc}）"));
        }
        Ok(hkey)
    }

    /// 关闭键句柄。`HKEY` 是裸指针，不能靠 Drop，必须显式关。
    fn close_key(hkey: HKEY) {
        // SAFETY: hkey 由 open_key 成功返回，且只在这里关闭一次。
        unsafe {
            RegCloseKey(hkey);
        }
    }

    /// 写一个 REG_SZ 值（内容是 hex 文本）。
    pub fn write_value(name: &str, value: &str) -> Result<(), String> {
        let hkey = open_key(KEY_WRITE, true)?;
        // REG_SZ 按 UTF-16LE 存，含结尾 NUL。
        let data: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let Some(bytes) = data.len().checked_mul(2) else {
            close_key(hkey);
            return Err("注册表值过长".into());
        };
        let name_w = wide(name);
        // SAFETY: lpdata 指向长度为 bytes 的局部 buffer；调用期间 buffer 不会被移动。
        let rc = unsafe {
            RegSetValueExW(
                hkey,
                name_w.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast::<u8>(),
                u32::try_from(bytes).unwrap_or(u32::MAX),
            )
        };
        close_key(hkey);
        if rc != ERROR_SUCCESS {
            return Err(format!("写入注册表值失败（错误码 {rc}）"));
        }
        Ok(())
    }

    /// 读出子键下所有 REG_SZ 值：(值名, 内容)。
    ///
    /// 枚举失败（无权限/键不存在/值过大）一律跳过——文件位置还有两份兜底，
    /// 上层会把「三处都读不到」当成没有账本。
    pub fn read_values() -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Ok(hkey) = open_key(KEY_READ, false) else {
            return out;
        };
        let mut index = 0u32;
        while index < MAX_VALUES {
            let mut name_buf = [0u16; NAME_BUF];
            let mut name_len = NAME_BUF as u32;
            let mut ty = 0u32;
            let mut data = vec![0u8; VALUE_BUF];
            let mut data_len = VALUE_BUF as u32;
            // SAFETY: name_buf/data 都是本帧内足够大的局部缓冲区，长度参数与之一致。
            let rc: WIN32_ERROR = unsafe {
                RegEnumValueW(
                    hkey,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null(),
                    &mut ty,
                    data.as_mut_ptr(),
                    &mut data_len,
                )
            };
            if rc == ERROR_NO_MORE_ITEMS {
                break;
            }
            if rc == ERROR_MORE_DATA {
                // 异常大的值：跳过（不因此把整台机器判成已交卷）。
                index += 1;
                continue;
            }
            if rc != ERROR_SUCCESS {
                break;
            }
            if ty == REG_SZ {
                let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                let take = (data_len as usize).min(data.len());
                data.truncate(take);
                let units: Vec<u16> = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect();
                let text = String::from_utf16_lossy(&units)
                    .trim_end_matches('\0')
                    .to_string();
                out.push((name, text));
            }
            index += 1;
        }
        close_key(hkey);
        out
    }

    /// 删除一个值。不存在返回 `Ok(false)`。
    pub fn delete_value(name: &str) -> Result<bool, String> {
        let hkey = open_key(KEY_WRITE, false)?;
        let name_w = wide(name);
        // SAFETY: name_w 是合法 NUL 结尾宽字符串。
        let rc: WIN32_ERROR = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
        close_key(hkey);
        if rc == ERROR_SUCCESS {
            Ok(true)
        } else if rc == ERROR_FILE_NOT_FOUND {
            Ok(false)
        } else {
            Err(format!("删除注册表值失败（错误码 {rc}）"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试密钥（不是真实 K_manifest）。
    const K: [u8; 32] = [0x5Au8; 32];

    fn tmp(tag: &str) -> PathBuf {
        // 不用 std::env::temp_dir()：本机 MSYS 环境下它指向 /tmp，原生进程写不进去。
        let dir = PathBuf::from("target")
            .join("submission-ledger-tests")
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 只含两个文件位置（注册表关闭），便于在任意平台跑。
    fn file_only_paths(tag: &str) -> (LedgerPaths, PathBuf, PathBuf) {
        let root = tmp(tag);
        let data = root.join("submitted");
        let sheets = root.join("answers");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&sheets).unwrap();
        let paths = LedgerPaths {
            data_submitted_dir: Some(data.clone()),
            sheet_dir: Some(sheets.clone()),
            registry: false,
        };
        (paths, data, sheets)
    }

    fn record(student: u64, session: u32, at: u64) -> SubmissionRecord {
        SubmissionRecord::new(student, session, &"ab12cd34".repeat(8), at)
    }

    /// 加解密往返；换密钥/改密文必须失败。
    #[test]
    fn record_roundtrip_and_tamper_detection() {
        let rec = record(2021001, 3, 1_700_000_000);
        let text = encode_record(&K, &rec).expect("加密应成功");
        assert!(text.starts_with(MAGIC_PREFIX), "必须带前缀：{text}");
        let back = decode_record(&K, 2021001, 3, &text).expect("解密应成功");
        assert_eq!(back, rec);

        // 换密钥（另一场 K_manifest）解不开。
        assert!(decode_record(&[0x11u8; 32], 2021001, 3, &text).is_err());
        // AAD 绑定学号/场次：换个学生读同一份密文必须失败。
        assert!(decode_record(&K, 2021002, 3, &text).is_err());
        assert!(decode_record(&K, 2021001, 4, &text).is_err());
        // 改一个 hex 字符：密文被篡改，解密失败。
        let mut tampered = text.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == '0' { '1' } else { '0' });
        assert!(decode_record(&K, 2021001, 3, &tampered).is_err());
        // 垃圾文本 / 空前缀都不能 panic。
        assert!(decode_record(&K, 2021001, 3, "not-a-ledger").is_err());
        assert!(decode_record(&K, 2021001, 3, MAGIC_PREFIX).is_err());
    }

    /// 三处中任意一处存在即 Found；两处都不存在即 None。
    #[test]
    fn any_single_location_is_found() {
        let rec = record(2021001, 1, 100);

        // 只有用户数据目录。
        let (paths, data, sheets) = file_only_paths("only-data");
        let report = write_record(&K, &rec, &paths);
        assert!(report.any_written(), "至少一处应成功：{report:?}");
        assert!(data.join("submitted-2021001-1-ab12cd34.ledger").is_file());
        assert!(sheets.join(".submitted-2021001-1-ab12cd34").is_file());
        // 删掉隐藏文件后仍能从数据目录找到（删答题卡不影响拦截）。
        std::fs::remove_file(sheets.join(".submitted-2021001-1-ab12cd34")).unwrap();
        assert!(matches!(
            lookup(&K, 2021001, 1, &paths),
            LedgerState::Found(r) if r == rec
        ));

        // 只有隐藏文件：把数据目录那份删掉。
        std::fs::remove_file(data.join("submitted-2021001-1-ab12cd34.ledger")).unwrap();
        let rewrite = write_record(&K, &rec, &paths);
        assert!(rewrite.any_written(), "重新写回应成功：{rewrite:?}");
        std::fs::remove_file(data.join("submitted-2021001-1-ab12cd34.ledger")).unwrap();
        assert!(matches!(
            lookup(&K, 2021001, 1, &paths),
            LedgerState::Found(_)
        ));

        // 两处都没有：None。
        std::fs::remove_file(sheets.join(".submitted-2021001-1-ab12cd34")).unwrap();
        assert_eq!(lookup(&K, 2021001, 1, &paths), LedgerState::None);
    }

    /// 损坏的账本 → Corrupted（fail-closed），不能被当成"没有交卷"。
    #[test]
    fn corrupted_ledger_is_reported() {
        let (paths, data, _sheets) = file_only_paths("corrupted");
        let path = data.join("submitted-2021001-1-ab12cd34.ledger");
        std::fs::write(&path, b"definitely-not-a-ledger").unwrap();
        assert_eq!(lookup(&K, 2021001, 1, &paths), LedgerState::Corrupted);

        // 文件存在但只有前缀/截断的 hex 也算损坏。
        std::fs::write(&path, format!("{MAGIC_PREFIX}00")).unwrap();
        assert_eq!(lookup(&K, 2021001, 1, &paths), LedgerState::Corrupted);
    }

    /// 不同学生/不同场次的账本互不串。
    #[test]
    fn other_student_or_session_is_not_found() {
        let (paths, _data, _sheets) = file_only_paths("isolation");
        write_record(&K, &record(2021001, 1, 100), &paths);
        assert!(matches!(
            lookup(&K, 2021001, 1, &paths),
            LedgerState::Found(_)
        ));
        assert_eq!(lookup(&K, 2021002, 1, &paths), LedgerState::None);
        assert_eq!(lookup(&K, 2021001, 2, &paths), LedgerState::None);
    }

    /// 删除答题卡（包括同目录隐藏账本）后，只要用户数据目录还在就仍然 Found。
    #[test]
    fn deleting_card_keeps_machine_blocked() {
        let (paths, data, sheets) = file_only_paths("card-deleted");
        let rec = record(2021001, 1, 100);
        write_record(&K, &rec, &paths);
        // 学生把答题卡与同目录隐藏文件一起删掉。
        std::fs::remove_file(sheets.join(".submitted-2021001-1-ab12cd34")).unwrap();
        std::fs::remove_dir_all(&sheets).unwrap();
        assert!(matches!(
            lookup(&K, 2021001, 1, &paths),
            LedgerState::Found(r) if r == rec
        ));
        assert!(data.exists());
    }

    /// 三处全部失败时必须如实报告（界面据此告警，不能假装写成功）。
    #[test]
    fn all_locations_unavailable_is_reported() {
        let paths = LedgerPaths::default();
        let report = write_record(&K, &record(2021001, 1, 100), &paths);
        assert!(!report.any_written());
        assert!(!report.errors.is_empty(), "失败原因必须能展示：{report:?}");
        assert_eq!(lookup(&K, 2021001, 1, &paths), LedgerState::None);
    }

    /// 指纹拼进文件名前必须消毒（防路径穿越）。
    #[test]
    fn fingerprint_is_sanitized_in_file_names() {
        let stem = ledger_file_stem(1, 2, "../../etc/passwd");
        assert!(
            !stem.contains('/') && !stem.contains('\\') && !stem.contains(".."),
            "文件名不能含路径分隔符：{stem}"
        );
        assert_eq!(fingerprint_short(""), "unknown");
        assert_eq!(fingerprint_short("AB12cd34ef56"), "AB12cd34");
    }

    /// 重置：删三处账本、不碰答题卡，删完后 lookup 为 None。
    #[test]
    fn clear_removes_ledgers_but_not_answer_sheets() {
        let (paths, data, sheets) = file_only_paths("clear");
        let rec = record(2021001, 1, 100);
        write_record(&K, &rec, &paths);
        // 一张学生答题卡（真实 .eea）：重置绝不能删它。
        let card = sheets.join("answers-2021001-1-ab12cd34.eea");
        std::fs::write(&card, b"fake-card").unwrap();

        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: None,
        };
        let report = clear(&K, &scope, &paths);
        assert_eq!(report.deleted.len(), 2, "文件与隐藏文件两处：{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(card.is_file(), "重置只能删账本，不能删答题卡");
        assert_eq!(lookup(&K, 2021001, 1, &paths), LedgerState::None);
        assert!(!data.join("submitted-2021001-1-ab12cd34.ledger").exists());
        assert!(!sheets.join(".submitted-2021001-1-ab12cd34").exists());

        // 再重置一次：没有可删的，也不报错。
        let again = clear(&K, &scope, &paths);
        assert!(again.deleted.is_empty());
        assert!(again.errors.is_empty(), "{again:?}");
    }

    /// 指纹过滤：只删指定试卷的账本，其他指纹留下（并在返回值里体现）。
    #[test]
    fn clear_can_be_limited_to_one_fingerprint() {
        let (paths, _data, _sheets) = file_only_paths("clear-fp");
        let a = SubmissionRecord::new(2021001, 1, &"aa".repeat(32), 1);
        let b = SubmissionRecord::new(2021001, 1, &"bb".repeat(32), 2);
        write_record(&K, &a, &paths);
        write_record(&K, &b, &paths);

        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: Some(&b.fingerprint),
        };
        let report = clear(&K, &scope, &paths);
        assert_eq!(report.deleted.len(), 2, "{report:?}");
        // 同学生同场次还有另一份指纹的账本 → 仍 Found（重置者需要知道）。
        assert!(matches!(
            lookup(&K, 2021001, 1, &paths),
            LedgerState::Found(r) if r == a
        ));
    }

    /// 三处位置**真实写入**验证（Windows）：文件 + 注册表 + 隐藏文件。
    ///
    /// 这是验收"账本三位置实际写入"的证据：不是只测数据结构，而是真的写进
    /// HKCU 再读回、再删除，并核对三处都被 `clear` 清掉。
    #[cfg(windows)]
    #[test]
    fn all_three_real_locations_written_and_cleared() {
        // 用与真实学生不会冲突的学号，避免误删本机真实的交卷账本。
        let student = 2_021_001_999_001u64;
        let session = 77u32;
        let rec = record(student, session, 1_700_000_000);
        let root = tmp("all-three");
        let data = root.join("submitted");
        let sheets = root.join("answers");
        let paths = LedgerPaths {
            data_submitted_dir: Some(data.clone()),
            sheet_dir: Some(sheets.clone()),
            registry: true,
        };

        // 先清掉上次失败留下的残留，再写。
        let scope = ResetScope {
            student,
            session,
            fingerprint: None,
        };
        let _ = clear(&K, &scope, &paths);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&sheets).unwrap();

        let report = write_record(&K, &rec, &paths);
        if !report.written.iter().any(|l| l.contains("注册表")) {
            // 环境限制：某些 CI / 桌面沙箱按"可执行文件所在目录"禁止子进程写
            // HKCU（本机实测：把测试 exe 复制到工作区外再跑就没有限制）。
            // 不能把环境限制伪装成通过：如实断言"另两处成功 + 注册表失败被报告"。
            let registry_error = report.errors.iter().any(|e| e.contains("注册表"));
            assert!(
                registry_error,
                "注册表既没写成、又没在 errors 里如实报告：{report:?}"
            );
            assert_eq!(report.written.len(), 2, "其余两处必须真的写入：{report:?}");
            assert!(
                matches!(
                    lookup(&K, student, session, &paths),
                    LedgerState::Found(r) if r == rec
                ),
                "注册表不可写时，另外两处仍必须能拦住"
            );
            std::fs::remove_dir_all(&root).ok();
            eprintln!(
                "⚠ 本机环境禁止注册表写入（沙箱），注册表分支已按如实报告断言；\
                 把测试二进制复制到工作区外可跑严格三处断言"
            );
            return;
        }
        assert_eq!(report.written.len(), 3, "三处都必须真的写入：{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        eprintln!("✅ 账本三处位置真实写入成功：{}", report.written.join("；"));
        assert_eq!(
            registry_read_all()
                .into_iter()
                .filter(|(stem, _)| stem_matches(stem, student, session, None))
                .count(),
            1,
            "注册表里应有且只有一条本场账本"
        );
        assert!(matches!(
            lookup(&K, student, session, &paths),
            LedgerState::Found(r) if r == rec
        ));

        // 删掉两个文件位置，仅靠注册表也必须 Found（注册表这处真的能兜底）。
        std::fs::remove_dir_all(&data).unwrap();
        std::fs::remove_dir_all(&sheets).unwrap();
        assert!(matches!(
            lookup(&K, student, session, &paths),
            LedgerState::Found(_)
        ));

        // clear 必须删掉注册表这一处。
        let cleared = clear(&K, &scope, &paths);
        assert!(
            cleared.deleted.iter().any(|l| l.contains("注册表")),
            "clear 必须报告删除了注册表位置：{cleared:?}"
        );
        assert_eq!(lookup(&K, student, session, &paths), LedgerState::None);
    }
}
