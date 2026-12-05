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
///
/// `written` 只是「哪里写成功了」；界面真正要判断的是 [`Self::durable_ok`]：
/// 隐藏文件与答题卡在同一个目录，学生把卡（连同隐藏文件）删掉就一起没了，
/// **不足以**实现「删卡重考」的拦截。只有用户数据目录或注册表成功，重启后
/// 删卡也仍能拦住。
#[derive(Debug, Clone, Default)]
pub struct WriteReport {
    /// 写入成功的位置（人读描述）。
    pub written: Vec<String>,
    /// 写入失败的位置 + 原因。
    pub errors: Vec<String>,
    /// 用户数据目录或注册表至少一处真实写成功（重启/删卡后仍能拦住）。
    pub durable_written: bool,
    /// 只有答题卡同目录的隐藏文件写成功（学生删卡就会一起消失）。
    pub hidden_only: bool,
    /// 答题卡没有落盘路径：按约定**不写**账本（没有可保护的对象）。
    pub skipped_no_sheet: bool,
}

impl WriteReport {
    /// 是否至少有一处成功。
    pub fn any_written(&self) -> bool {
        !self.written.is_empty()
    }

    /// 重启 / 删卡后仍能拦住（用户数据目录或注册表至少一处成功）。
    pub fn durable_ok(&self) -> bool {
        self.durable_written
    }

    /// 是否需要在界面上**常驻**告警（写了但拦不住删卡重考）。
    ///
    /// `skipped_no_sheet` 走另一条告警（答题卡本身没落盘，见交卷页），不在这里重复报。
    pub fn needs_persistent_warning(&self) -> bool {
        !self.skipped_no_sheet && !self.durable_written
    }
}

/// 重置范围。
///
/// **零授权删除是不允许的**：删除每一条账本前，必须能证明它属于本次要重置的
/// 那一份试卷——要么用 K_manifest 解密成功（AAD 绑定学号/场次），要么文件名里的
/// 指纹前 8 位与「当前答题卡指纹」一致（`current_card_fingerprints` 来自
/// `--answers-dir` 里实际存在的那张 .eea 的明文头部，或显式 `--fingerprint`）。
pub struct ResetScope<'a> {
    pub student: u64,
    pub session: u32,
    /// 可选：只重置这份试卷指纹。**前 8 位或完整 64 位都接受**，但匹配口径不同：
    /// - 前 8 位（手册示例）：与记录/文件名的前 8 位比较（v1.13.3 C-P2-2 的修复）；
    /// - 完整 64 位：与**可解密记录里的完整指纹**精确比较；文件名只有前 8 位，
    ///   因此完整指纹不给「文件名授权删除损坏记录」，避免第 9 位打错也误删。
    ///   `None` = 该学生该场次的所有试卷指纹都重置。
    pub fingerprint: Option<&'a str>,
    /// 从 `--answers-dir` 扫到的**当前答题卡**指纹（明文头部）。
    ///
    /// 文件名命中这些指纹前 8 位的损坏账本，即使解不开也允许删除——它能证明
    /// 这份账本就是眼前这张卡的残留，而不是别的包的。
    pub current_card_fingerprints: &'a [String],
    /// 只有显式加 `--force-clear-corrupted` 才允许删除「既解不开、文件名又对不上
    /// 当前卡指纹」的记录。
    pub force_clear_corrupted: bool,
}

impl<'a> ResetScope<'a> {
    /// 最常用构造：不带指纹范围、不强制清理损坏记录。
    pub fn new(student: u64, session: u32) -> Self {
        Self {
            student,
            session,
            fingerprint: None,
            current_card_fingerprints: &[],
            force_clear_corrupted: false,
        }
    }
}

/// 重置结果：删了哪些位置、哪些记录解不开、哪里出错。
///
/// **所有字段都必须合并**：调用方会按位置分多次调用 [`clear`]（用户数据目录 /
/// 注册表 / 每个答题卡目录各一次），只合并 `deleted` 会让「复查」「强制清理计数」
/// 「异指纹提示」全部丢字段，CLI 就会打印与磁盘相反的结论（v1.13.3 的真实缺陷）。
#[derive(Debug, Clone, Default)]
pub struct ClearReport {
    /// 实际删除的位置（人读描述）。
    pub deleted: Vec<String>,
    /// 命中但**没有删除**的损坏记录（解不开，且文件名不足以证明归属）。
    /// 需要 `--force-clear-corrupted` 才能清理。
    pub corrupted: Vec<String>,
    /// 在 `--force-clear-corrupted` 下删除的不可校验记录。
    pub forced_corrupted: Vec<String>,
    /// 能解密、但指纹与 `--fingerprint` 指定的当前试卷不一致的记录（未删除）。
    pub skipped_other_fingerprint: Vec<String>,
    pub errors: Vec<String>,
    /// 删后复查：该学生/场次仍存在的账本位置（可能包含被保留的损坏记录）。
    pub remaining: Vec<String>,
    /// 本次**实际检查过**的位置（人读描述）。
    ///
    /// CLI 的「复查」必须说明扫描范围：只检查了用户目录与注册表时，不能写
    /// 「本机已无提交账本」——答题卡同目录的隐藏账本并不在范围内。
    pub checked: Vec<String>,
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
///
/// 抽成 `pub(crate)` 供 `capture_guard` 的切屏日志文件名复用：两处曾经各写一份
/// 同样的消毒规则，改一处漏一处会让切屏日志与账本文件名口径分叉（P3）。
pub(crate) fn fingerprint_short(fingerprint: &str) -> String {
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

/// 完整指纹比较是否启用：`--fingerprint` 给 64 位时按完整指纹精确匹配，
/// 只给 8 位（手册示例）时退回短指纹比较（文件名里只有 8 位）。
///
/// 旧实现一律按前 8 位比较：教师粘贴的 64 位指纹第 9 位打错也照样删账本，
/// 「按完整指纹精确重置」的语义形同虚设（P3）。
fn fingerprint_filter_is_full(filter: &str) -> bool {
    filter.len() == 64
}

/// 把 `--fingerprint` 与记录里的完整指纹按口径比较。
fn record_matches_filter(record_fingerprint: &str, filter: &str) -> bool {
    if fingerprint_filter_is_full(filter) {
        record_fingerprint.eq_ignore_ascii_case(filter)
    } else {
        fingerprint_short(record_fingerprint) == fingerprint_short(filter)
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
///
/// 只在测试与旧接口兼容里使用；生产代码的 `lookup` 用 [`stem_short`] 取指纹段。
// 生产代码里只在 Windows（注册表枚举）用到；测试构建会把它编进来但没有调用点，
// 因此显式允许 dead_code，避免 clippy -D warnings 误红（曾导致 Linux CI 红）。
#[allow(dead_code)]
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

/// 写三处账本（best-effort）。
///
/// 约定：
/// 1. **答题卡没有落盘路径（`sheet_dir == None`）时不写**——没有可保护的对象，
///    先写账本只会把「卡都没落盘」的学生永久拦在门外；
/// 2. 用户数据目录或注册表**至少一处**成功才算 `durable_written`；
/// 3. 只写进答题卡同目录隐藏文件时如实标记 `hidden_only`，界面据此常驻告警。
pub fn write_record(
    k_manifest: &[u8; 32],
    record: &SubmissionRecord,
    paths: &LedgerPaths,
) -> WriteReport {
    let mut report = WriteReport::default();
    // 没有答题卡目录：隐藏文件无处安放，用户目录/注册表也救不了「删卡重考」
    //（卡本来就在盘上），而且重启后学生会既没有卡、又被账本拦着交不了卷。
    if paths.sheet_dir.is_none() {
        report.skipped_no_sheet = true;
        report.errors.push(
            "答题卡没有落盘路径：按约定不写提交账本（无卡可保护，写了反而会把人拦住）".into(),
        );
        return report;
    }
    let encoded = match encode_record(k_manifest, record) {
        Ok(text) => text,
        Err(e) => {
            // 加密失败只可能是内存/序列化问题；三处都写不了，交给界面告警。
            report.errors.push(e);
            return report;
        }
    };
    let stem = ledger_file_stem(record.student, record.session, &record.fingerprint);
    let mut data_ok = false;
    let mut registry_ok = false;
    let mut hidden_ok = false;

    // 1) 用户数据目录。
    match &paths.data_submitted_dir {
        Some(dir) => {
            let path = dir.join(format!("{stem}.ledger"));
            match write_text(&path, &encoded) {
                Ok(()) => {
                    data_ok = true;
                    report.written.push(format!("文件：{}", path.display()));
                }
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
            Ok(()) => {
                registry_ok = true;
                report.written.push(format!("{REG_LABEL}\\{stem}"));
            }
            Err(e) => report.errors.push(format!("{REG_LABEL}\\{stem}：{e}")),
        }
    }

    // 3) 答题卡同目录隐藏文件。
    if let Some(dir) = &paths.sheet_dir {
        let path = dir.join(format!(".{stem}"));
        match write_text(&path, &encoded) {
            Ok(()) => {
                hidden_ok = true;
                report.written.push(format!("文件：{}", path.display()));
            }
            Err(e) => report.errors.push(format!("文件：{}：{e}", path.display())),
        }
    }

    report.durable_written = data_ok || registry_ok;
    report.hidden_only = hidden_ok && !report.durable_written;
    report
}

/// 一条账本候选：位置 + 密文文本 + 文件名里的指纹前 8 位。
struct LedgerCandidate {
    /// 人读位置（报错/界面展示用）。
    label: String,
    /// 文件名（stem）里的指纹前 8 位；用于「名字匹配当前卡指纹」判定。
    short: String,
    /// 原始文本；读失败时是空串（上层按损坏处理）。
    raw: String,
    location: LedgerLocation,
}

impl LedgerCandidate {
    fn report_error(&self, report: &mut ClearReport, action: &str, err: String) {
        report
            .errors
            .push(format!("{}：{action}失败：{err}", self.label));
    }
}

enum LedgerLocation {
    File(PathBuf),
    Registry(String),
}

/// 删除一处账本。不存在返回 `Ok(false)` 也算成功（幂等）。
fn delete_location(location: &LedgerLocation) -> Result<(), String> {
    match location {
        LedgerLocation::File(path) => std::fs::remove_file(path)
            .map_err(|e| format!("{}：{e}", path.display()))
            .or_else(|e| {
                if path.exists() {
                    Err(e)
                } else {
                    // 并发下已被删掉：结果一致，视为成功。
                    Ok(())
                }
            }),
        LedgerLocation::Registry(stem) => match registry_delete(stem)? {
            true => Ok(()),
            false => Ok(()),
        },
    }
}

/// 查询「本机是否已交过**这一份试卷**」。
///
/// 匹配口径是 `(student, session, paper_fingerprint)` 精确匹配：
/// 1. 候选范围 = 三处位置里文件名属于该学生/场次的账本；
/// 2. 解密成功且 `record.fingerprint == 当前试卷指纹` → `Found`；
/// 3. 解密成功但指纹不同 → 同机同学号的**旧包账本**，自动清理（它对本包无效，
///    留着只会在以后造成「旧账本误拦截」）；
/// 4. 解密失败且**文件名前 8 位等于当前试卷指纹** → `Corrupted`（fail-closed：
///    名字就是这份卷的账本却打不开，可能被改动，宁可误拦让监考重置）；
/// 5. 解密失败且文件名对不上（多半是别的包的账本，K_manifest 不同）→ 忽略，
///    **绝不能**当成损坏来拦住当前这份卷。
pub fn lookup(
    k_manifest: &[u8; 32],
    student: u64,
    session: u32,
    paper_fingerprint: &str,
    paths: &LedgerPaths,
) -> LedgerState {
    let expected_short = fingerprint_short(paper_fingerprint);
    let mut found: Option<SubmissionRecord> = None;
    let mut corrupted = false;
    for cand in collect_candidates(student, session, paths) {
        match decode_record(k_manifest, student, session, &cand.raw) {
            Ok(record) => {
                if record.fingerprint == paper_fingerprint {
                    // 同一份卷可能有多处落点（文件 + 注册表）：保留最早交卷时间，
                    // 结果与目录枚举顺序无关。
                    if found.as_ref().is_none_or(|prev| record.at < prev.at) {
                        found = Some(record);
                    }
                } else if let Err(e) = delete_location(&cand.location) {
                    eprintln!("⚠ 清理旧包提交账本失败（不影响作答）：{e}");
                }
            }
            Err(_) => {
                if cand.short == expected_short {
                    corrupted = true;
                }
            }
        }
    }
    match (found, corrupted) {
        (Some(record), _) => LedgerState::Found(record),
        (None, true) => LedgerState::Corrupted,
        (None, false) => LedgerState::None,
    }
}

/// 收集该学生/场次的全部账本候选（不按指纹过滤）。
fn collect_candidates(student: u64, session: u32, paths: &LedgerPaths) -> Vec<LedgerCandidate> {
    let mut out = Vec::new();

    if let Some(dir) = &paths.data_submitted_dir {
        collect_file_candidates(dir, student, session, false, &mut out);
    }
    if paths.registry {
        for (stem, value) in registry_read_all() {
            if let Some(short) = stem_short(&stem, student, session) {
                out.push(LedgerCandidate {
                    label: format!("{REG_LABEL}\\{stem}"),
                    short,
                    raw: value,
                    location: LedgerLocation::Registry(stem),
                });
            }
        }
    }
    if let Some(dir) = &paths.sheet_dir {
        collect_file_candidates(dir, student, session, true, &mut out);
    }
    out
}

/// 从目录里收集属于该学生/场次的账本文件：`hidden=false` 收 `*.ledger`，
/// `hidden=true` 收 `.submitted-*` 隐藏文件。
fn collect_file_candidates(
    dir: &Path,
    student: u64,
    session: u32,
    hidden: bool,
    out: &mut Vec<LedgerCandidate>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(stem) = entry_stem(&entry.file_name().to_string_lossy(), hidden) else {
            continue;
        };
        let Some(short) = stem_short(&stem, student, session) else {
            continue;
        };
        // 文件存在但读不了：塞一条空文本，让上层按损坏处理（fail-closed）。
        let raw = read_text(&entry.path()).unwrap_or_default();
        out.push(LedgerCandidate {
            label: entry.path().display().to_string(),
            short,
            raw,
            location: LedgerLocation::File(entry.path()),
        });
    }
}

/// 文件名（stem）属于该学生/场次时返回指纹前 8 位段。
fn stem_short(stem: &str, student: u64, session: u32) -> Option<String> {
    let prefix = format!("submitted-{student}-{session}-");
    stem.strip_prefix(&prefix).map(str::to_string)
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
/// 删除授权（缺一不可，防止「零授权」删别人的/别的包的账本）：
/// 1. 能用 K_manifest 成功解密（AAD 绑定学号/场次，证明记录属于本次重置的目标）；
/// 2. 或者文件名里的指纹前 8 位属于「当前答题卡指纹」（显式 `--fingerprint`
///    或 `--answers-dir` 里真实答题卡的明文头部）。
///
/// 既解不开、文件名又对不上当前卡指纹的记录**只标记 damaged、不删除**；
/// 只有显式 `--force-clear-corrupted` 才清理它们。删完会复查并返回仍存在的位置。
pub fn clear(k_manifest: &[u8; 32], scope: &ResetScope<'_>, paths: &LedgerPaths) -> ClearReport {
    let mut report = ClearReport::default();
    // 记录本次真实检查了哪里：CLI 的「复查」必须带范围，否则「已无账本」是假结论。
    if let Some(dir) = &paths.data_submitted_dir {
        report
            .checked
            .push(format!("用户数据目录：{}", dir.display()));
    }
    if paths.registry {
        report.checked.push(REG_LABEL.to_string());
    }
    if let Some(dir) = &paths.sheet_dir {
        report
            .checked
            .push(format!("答题卡目录：{}", dir.display()));
    }
    // 允许「按文件名授权删除」的指纹前 8 位集合。
    let filter_short = scope.fingerprint.map(fingerprint_short);
    let full_filter = scope.fingerprint.is_some_and(fingerprint_filter_is_full);
    let mut authorized_shorts: Vec<String> = Vec::new();
    // `--fingerprint` 只给前 8 位时，文件名匹配即可证明残骸属于这份卷；
    // 给完整 64 位时文件名里只有前 8 位、无法核对完整值，不能拿它给损坏记录
    // 授权（否则第 9 位起打错也会删）。完整指纹只用来精确匹配**可解密**记录。
    if let Some(short) = &filter_short
        && !full_filter
    {
        authorized_shorts.push(short.clone());
    }
    for fp in scope.current_card_fingerprints {
        let short = fingerprint_short(fp);
        if !authorized_shorts.contains(&short) {
            authorized_shorts.push(short);
        }
    }

    let candidates = collect_candidates(scope.student, scope.session, paths);
    for cand in &candidates {
        // 显式给了指纹范围时，别的试卷的账本不在本次重置范围内。
        if let Some(want) = &filter_short
            && cand.short != *want
        {
            continue;
        }
        match decode_record(k_manifest, scope.student, scope.session, &cand.raw) {
            Ok(record) => {
                // 能解密但指纹不是「这次要重置的那份卷」：不删，如实报告。
                //
                // **比较口径**：用户可能给完整 64 位，也可能按手册给前 8 位
                // （`--fingerprint 91d70557`）。完整指纹按完整值精确比较（第 9 位
                // 起打错不能被误删）；前 8 位才退回短指纹比较。
                let matches_filter = scope
                    .fingerprint
                    .is_none_or(|want| record_matches_filter(&record.fingerprint, want));
                if !matches_filter {
                    report.skipped_other_fingerprint.push(cand.label.clone());
                    continue;
                }
                match delete_location(&cand.location) {
                    Ok(()) => report.deleted.push(cand.label.clone()),
                    Err(e) => cand.report_error(&mut report, "删除", e),
                }
            }
            Err(_) => {
                let name_authorized = authorized_shorts.iter().any(|s| s == &cand.short);
                if name_authorized {
                    // 文件名就是当前答题卡的指纹前 8 位：能证明这份残骸属于眼前这张卡，
                    // 即使密文坏了也允许清掉（否则学生会永远被拦在门外）。
                    match delete_location(&cand.location) {
                        Ok(()) => report.deleted.push(format!(
                            "{}（不可解密，按当前答题卡指纹的文件名授权删除）",
                            cand.label
                        )),
                        Err(e) => cand.report_error(&mut report, "删除", e),
                    }
                } else if scope.force_clear_corrupted {
                    match delete_location(&cand.location) {
                        Ok(()) => report.forced_corrupted.push(cand.label.clone()),
                        Err(e) => cand.report_error(&mut report, "强制删除", e),
                    }
                } else {
                    // 解不开、也无法证明归属：**保留**，让教师决定是否强制清理。
                    report.corrupted.push(cand.label.clone());
                }
            }
        }
    }

    // 删后复查：把该学生/场次仍存在的账本位置列出来（保留的损坏记录会出现在这里）。
    report.remaining = collect_candidates(scope.student, scope.session, paths)
        .into_iter()
        .map(|cand| cand.label)
        .collect();
    report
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
    /// 另一份包的 K_manifest（模拟「同机同学号不同包」）。
    const K_OTHER: [u8; 32] = [0x11u8; 32];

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

    /// 每次调用给一个互不相同的合法指纹（64 hex）。
    fn fp(byte: u8) -> String {
        format!("{:02x}", byte).repeat(32)
    }

    fn record(student: u64, session: u32, at: u64) -> SubmissionRecord {
        SubmissionRecord::new(student, session, &"ab12cd34".repeat(8), at)
    }

    fn record_with(student: u64, session: u32, fingerprint: &str, at: u64) -> SubmissionRecord {
        SubmissionRecord::new(student, session, fingerprint, at)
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
        assert!(decode_record(&K_OTHER, 2021001, 3, &text).is_err());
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
        let fp = rec.fingerprint.clone();

        // 只有用户数据目录。
        let (paths, data, sheets) = file_only_paths("only-data");
        let report = write_record(&K, &rec, &paths);
        assert!(report.any_written(), "至少一处应成功：{report:?}");
        assert!(
            report.durable_ok(),
            "用户数据目录成功应算 durable：{report:?}"
        );
        assert!(!report.hidden_only);
        assert!(data.join("submitted-2021001-1-ab12cd34.ledger").is_file());
        assert!(sheets.join(".submitted-2021001-1-ab12cd34").is_file());
        // 删掉隐藏文件后仍能从数据目录找到（删答题卡不影响拦截）。
        std::fs::remove_file(sheets.join(".submitted-2021001-1-ab12cd34")).unwrap();
        assert!(matches!(
            lookup(&K, 2021001, 1, &fp, &paths),
            LedgerState::Found(r) if r == rec
        ));

        // 只有隐藏文件：把数据目录那份删掉。
        std::fs::remove_file(data.join("submitted-2021001-1-ab12cd34.ledger")).unwrap();
        let rewrite = write_record(&K, &rec, &paths);
        assert!(rewrite.any_written(), "重新写回应成功：{rewrite:?}");
        std::fs::remove_file(data.join("submitted-2021001-1-ab12cd34.ledger")).unwrap();
        assert!(matches!(
            lookup(&K, 2021001, 1, &fp, &paths),
            LedgerState::Found(_)
        ));

        // 两处都没有：None。
        std::fs::remove_file(sheets.join(".submitted-2021001-1-ab12cd34")).unwrap();
        assert_eq!(lookup(&K, 2021001, 1, &fp, &paths), LedgerState::None);
    }

    /// 损坏的账本 → Corrupted（fail-closed），不能被当成"没有交卷"。
    #[test]
    fn corrupted_ledger_is_reported() {
        let (paths, data, _sheets) = file_only_paths("corrupted");
        let fp = "ab12cd34".repeat(8);
        let path = data.join("submitted-2021001-1-ab12cd34.ledger");
        std::fs::write(&path, b"definitely-not-a-ledger").unwrap();
        assert_eq!(lookup(&K, 2021001, 1, &fp, &paths), LedgerState::Corrupted);

        // 文件存在但只有前缀/截断的 hex 也算损坏。
        std::fs::write(&path, format!("{MAGIC_PREFIX}00")).unwrap();
        assert_eq!(lookup(&K, 2021001, 1, &fp, &paths), LedgerState::Corrupted);
    }

    /// 不同学生/不同场次的账本互不串。
    #[test]
    fn other_student_or_session_is_not_found() {
        let (paths, _data, _sheets) = file_only_paths("isolation");
        let rec = record(2021001, 1, 100);
        write_record(&K, &rec, &paths);
        assert!(matches!(
            lookup(&K, 2021001, 1, &rec.fingerprint, &paths),
            LedgerState::Found(_)
        ));
        assert_eq!(
            lookup(&K, 2021002, 1, &rec.fingerprint, &paths),
            LedgerState::None
        );
        assert_eq!(
            lookup(&K, 2021001, 2, &rec.fingerprint, &paths),
            LedgerState::None
        );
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
            lookup(&K, 2021001, 1, &rec.fingerprint, &paths),
            LedgerState::Found(r) if r == rec
        ));
        assert!(data.exists());
    }

    /// 没有答题卡落盘路径时**不写账本**（写了只会把「卡本身没落盘」的学生拦住）。
    #[test]
    fn write_is_skipped_without_sheet_path() {
        let root = tmp("no-sheet");
        let data = root.join("submitted");
        std::fs::create_dir_all(&data).unwrap();
        let paths = LedgerPaths {
            data_submitted_dir: Some(data.clone()),
            sheet_dir: None,
            registry: false,
        };
        let report = write_record(&K, &record(2021001, 1, 100), &paths);
        assert!(
            !report.any_written(),
            "无 sheet_path 不得写任何一处：{report:?}"
        );
        assert!(report.skipped_no_sheet, "{report:?}");
        assert!(
            report.errors.iter().any(|e| e.contains("不写")),
            "{report:?}"
        );
        assert!(
            std::fs::read_dir(&data).unwrap().next().is_none(),
            "用户数据目录里不能出现任何账本"
        );
        assert_eq!(
            lookup(&K, 2021001, 1, &"ab12cd34".repeat(8), &paths),
            LedgerState::None
        );
    }

    /// 只有隐藏文件写成功时必须标记出来：删卡就一起没了，界面要常驻告警。
    #[test]
    fn hidden_only_write_is_flagged_for_warning() {
        let root = tmp("hidden-only");
        let sheets = root.join("answers");
        std::fs::create_dir_all(&sheets).unwrap();
        let paths = LedgerPaths {
            data_submitted_dir: None,
            sheet_dir: Some(sheets.clone()),
            registry: false,
        };
        let rec = record(2021001, 1, 100);
        let report = write_record(&K, &rec, &paths);
        assert_eq!(report.written.len(), 1, "{report:?}");
        assert!(report.hidden_only, "只有隐藏文件成功必须标记：{report:?}");
        assert!(!report.durable_ok());
        assert!(
            report.needs_persistent_warning(),
            "隐藏文件拦不住删卡重考，界面必须常驻告警：{report:?}"
        );
        assert!(sheets.join(".submitted-2021001-1-ab12cd34").is_file());
    }

    /// 三处全部失败时必须如实报告（界面据此告警，不能假装写成功）。
    #[test]
    fn all_locations_unavailable_is_reported() {
        // sheet 路径存在但三处都不可用。
        let root = tmp("all-unavailable");
        let blocked = root.join("blocked");
        std::fs::write(&blocked, b"x").unwrap();
        let paths = LedgerPaths {
            data_submitted_dir: None,
            // 父路径是文件：隐藏文件写入必失败。
            sheet_dir: Some(blocked),
            registry: false,
        };
        let report = write_record(&K, &record(2021001, 1, 100), &paths);
        assert!(!report.any_written(), "{report:?}");
        assert!(!report.durable_ok());
        assert!(!report.errors.is_empty(), "失败原因必须能展示：{report:?}");
        assert!(report.needs_persistent_warning(), "{report:?}");
    }

    /// 精确匹配：同 K_manifest、不同试卷的账本解出来指纹不一致 → **自动清理**，
    /// 绝不能被当成当前试卷已交卷。
    #[test]
    fn lookup_cleans_decryptable_ledger_of_other_paper() {
        let (paths, data, sheets) = file_only_paths("clean-other-paper");
        let old = record_with(2021001, 1, &fp(0xAA), 100);
        write_record(&K, &old, &paths);

        // 另一份试卷（同 K_manifest、不同指纹）启动：不得被旧账本拦住。
        let new_fp = fp(0xBB);
        assert_eq!(
            lookup(&K, 2021001, 1, &new_fp, &paths),
            LedgerState::None,
            "旧试卷的账本不能拦新试卷"
        );
        // 解开的异指纹记录自动清理（两处落点都清掉）。
        assert!(!data.join("submitted-2021001-1-aaaaaaaa.ledger").exists());
        assert!(!sheets.join(".submitted-2021001-1-aaaaaaaa").exists());
    }

    /// **同机同学号不同包**：另一份包（不同 K_manifest）的账本解不开，
    /// 但它的文件名指纹也对不上当前试卷 → 必须忽略（不能 fail-closed 误拦）。
    #[test]
    fn other_package_ledger_does_not_block_current_paper() {
        let (paths, data, sheets) = file_only_paths("other-package");
        // 上一份包（K_OTHER）留下的账本：当前包用 K 根本解不开。
        let other = record_with(2021001, 1, &fp(0xCC), 100);
        let report = write_record(&K_OTHER, &other, &paths);
        assert!(report.any_written(), "{report:?}");

        // 当前包（K，试卷指纹 DDDD...）启动：必须能正常进入，不能显示拦截。
        let current_fp = fp(0xDD);
        assert_eq!(
            lookup(&K, 2021001, 1, &current_fp, &paths),
            LedgerState::None,
            "别的包、别的试卷的旧账本不得拦住当前试卷"
        );
        // 也绝不能因为「解不开」就把它自动删掉（那是另一份考试的证据）。
        assert!(data.join("submitted-2021001-1-cccccccc.ledger").is_file());
        assert!(sheets.join(".submitted-2021001-1-cccccccc").is_file());

        // 旧包自己启动（K_OTHER + 自己的指纹）仍能看到自己的已交卷记录。
        assert!(matches!(
            lookup(&K_OTHER, 2021001, 1, &other.fingerprint, &paths),
            LedgerState::Found(r) if r == other
        ));
    }

    /// 文件名就是当前试卷指纹（前 8 位）、但解不开 → fail-closed。
    #[test]
    fn name_matches_current_paper_but_undecryptable_fails_closed() {
        let (paths, data, _sheets) = file_only_paths("fail-closed");
        let current_fp = fp(0xEE);
        // 文件名对得上（eeeeeeee），内容却是垃圾。
        std::fs::write(data.join("submitted-2021001-1-eeeeeeee.ledger"), b"garbage").unwrap();
        assert_eq!(
            lookup(&K, 2021001, 1, &current_fp, &paths),
            LedgerState::Corrupted
        );

        // 但如果坏文件属于**别的**试卷（名字对不上），不能拦当前试卷。
        std::fs::remove_file(data.join("submitted-2021001-1-eeeeeeee.ledger")).unwrap();
        std::fs::write(data.join("submitted-2021001-1-ffffffff.ledger"), b"garbage").unwrap();
        assert_eq!(
            lookup(&K, 2021001, 1, &current_fp, &paths),
            LedgerState::None
        );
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

    /// 重置：删账本、不碰答题卡，删完后 lookup 为 None，复查无残留。
    #[test]
    fn clear_removes_ledgers_but_not_answer_sheets() {
        let (paths, data, sheets) = file_only_paths("clear");
        let rec = record(2021001, 1, 100);
        write_record(&K, &rec, &paths);
        // 一张学生答题卡（真实 .eea）：重置绝不能删它。
        let card = sheets.join("answers-2021001-1-ab12cd34.eea");
        std::fs::write(&card, b"fake-card").unwrap();

        let scope = ResetScope::new(2021001, 1);
        let report = clear(&K, &scope, &paths);
        assert_eq!(report.deleted.len(), 2, "文件与隐藏文件两处：{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(
            report.remaining.is_empty(),
            "删后复查不应有残留：{report:?}"
        );
        assert!(card.is_file(), "重置只能删账本，不能删答题卡");
        assert_eq!(
            lookup(&K, 2021001, 1, &rec.fingerprint, &paths),
            LedgerState::None
        );
        assert!(!data.join("submitted-2021001-1-ab12cd34.ledger").exists());
        assert!(!sheets.join(".submitted-2021001-1-ab12cd34").exists());

        // 再重置一次：没有可删的，也不报错。
        let again = clear(&K, &scope, &paths);
        assert!(again.deleted.is_empty());
        assert!(again.errors.is_empty(), "{again:?}");
        assert!(again.remaining.is_empty());
    }

    /// 指纹过滤：只删指定试卷的账本；另一份指纹仍存在并出现在「删后复查」里。
    #[test]
    fn clear_can_be_limited_to_one_fingerprint() {
        let (paths, _data, _sheets) = file_only_paths("clear-fp");
        let a = SubmissionRecord::new(2021001, 1, &fp(0xAA), 1);
        let b = SubmissionRecord::new(2021001, 1, &fp(0xBB), 2);
        write_record(&K, &a, &paths);
        write_record(&K, &b, &paths);

        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: Some(&b.fingerprint),
            current_card_fingerprints: &[],
            force_clear_corrupted: false,
        };
        let report = clear(&K, &scope, &paths);
        assert_eq!(report.deleted.len(), 2, "{report:?}");
        assert!(report.skipped_other_fingerprint.is_empty(), "{report:?}");
        assert_eq!(
            report.remaining.len(),
            2,
            "另一份指纹的账本仍在：{report:?}"
        );
        // 同学生同场次还有另一份指纹的账本 → 用它的指纹仍 Found（重置者需要知道）。
        assert!(matches!(
            lookup(&K, 2021001, 1, &a.fingerprint, &paths),
            LedgerState::Found(r) if r == a
        ));
    }

    /// 解不开、且文件名对不上当前卡指纹 → 默认**不删**，只标记 corrupted。
    #[test]
    fn clear_keeps_undecryptable_ledger_without_force() {
        let (paths, data, sheets) = file_only_paths("clear-keep-corrupt");
        let bad = format!("{MAGIC_PREFIX}deadbeef");
        std::fs::write(data.join("submitted-2021001-1-ab12cd34.ledger"), &bad).unwrap();
        std::fs::write(sheets.join(".submitted-2021001-1-ab12cd34"), &bad).unwrap();

        let report = clear(&K, &ResetScope::new(2021001, 1), &paths);
        assert_eq!(report.deleted.len(), 0, "零授权时不得删除：{report:?}");
        assert_eq!(report.corrupted.len(), 2, "{report:?}");
        assert_eq!(
            report.remaining.len(),
            2,
            "删后复查必须如实列出残留：{report:?}"
        );
        assert!(data.join("submitted-2021001-1-ab12cd34.ledger").is_file());
        assert!(sheets.join(".submitted-2021001-1-ab12cd34").is_file());
    }

    /// `--force-clear-corrupted` 才允许清理不可解密记录。
    #[test]
    fn clear_force_removes_undecryptable_ledger() {
        let (paths, data, sheets) = file_only_paths("clear-force");
        let bad = format!("{MAGIC_PREFIX}deadbeef");
        std::fs::write(data.join("submitted-2021001-1-ab12cd34.ledger"), &bad).unwrap();
        std::fs::write(sheets.join(".submitted-2021001-1-ab12cd34"), &bad).unwrap();

        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: None,
            current_card_fingerprints: &[],
            force_clear_corrupted: true,
        };
        let report = clear(&K, &scope, &paths);
        assert_eq!(report.forced_corrupted.len(), 2, "{report:?}");
        assert_eq!(report.corrupted.len(), 0);
        assert!(report.remaining.is_empty(), "{report:?}");
        assert!(!data.join("submitted-2021001-1-ab12cd34.ledger").exists());
        assert!(!sheets.join(".submitted-2021001-1-ab12cd34").exists());
    }

    /// 文件名匹配到「当前答题卡指纹」时，即使解不开也允许删除（零授权条款 2）。
    #[test]
    fn clear_name_match_to_current_card_authorizes_corrupt_removal() {
        let (paths, data, sheets) = file_only_paths("clear-name-auth");
        let current_fp = fp(0xEE);
        let bad = format!("{MAGIC_PREFIX}deadbeef");
        std::fs::write(data.join("submitted-2021001-1-eeeeeeee.ledger"), &bad).unwrap();
        std::fs::write(sheets.join(".submitted-2021001-1-eeeeeeee"), &bad).unwrap();

        // 指纹过滤 + 当前答题卡指纹都由调用方给出：授权删除。
        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: Some(&current_fp),
            current_card_fingerprints: std::slice::from_ref(&current_fp),
            force_clear_corrupted: false,
        };
        let report = clear(&K, &scope, &paths);
        assert_eq!(report.deleted.len(), 2, "{report:?}");
        assert_eq!(
            report.corrupted.len(),
            0,
            "已授权就不算「保留损坏」：{report:?}"
        );
        assert!(report.remaining.is_empty(), "{report:?}");
    }

    /// 解开的异指纹记录不在 `--fingerprint` 范围内 → 不删，但如实报告。
    #[test]
    fn clear_reports_other_fingerprint_record_skipped() {
        let (paths, _data, _sheets) = file_only_paths("clear-other-fp");
        let a = SubmissionRecord::new(2021001, 1, &fp(0xAA), 1);
        write_record(&K, &a, &paths);
        let data_dir = paths.data_submitted_dir.clone().unwrap();
        // 把 b 的密文写到 a 的文件名下：解密成功但 record.fingerprint != scope 指纹。
        let b = SubmissionRecord::new(2021001, 1, &fp(0xBB), 2);
        let b_text = encode_record(&K, &b).unwrap();
        let b_path = data_dir.join("submitted-2021001-1-aaaaaaaa.ledger");
        std::fs::write(&b_path, b_text).unwrap();

        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: Some(&a.fingerprint),
            current_card_fingerprints: &[],
            force_clear_corrupted: false,
        };
        let report = clear(&K, &scope, &paths);
        assert!(
            !report.skipped_other_fingerprint.is_empty(),
            "解开的异指纹记录必须如实报告且不删：{report:?}"
        );
        assert!(b_path.is_file(), "异指纹记录不属于本次重置范围，不能删");
    }

    /// `--fingerprint` 必须同时接受前 8 位（手册示例）与完整 64 位。
    ///
    /// 旧实现解密成功后拿**完整记录指纹**与用户输入做字符串全等：按手册给
    /// `91d70557` 时永远不等 → 可解密账本被静默跳过，CLI 却打印「没有找到」。
    #[test]
    fn clear_fingerprint_accepts_prefix_or_full() {
        for (label, input_len, expect_deleted) in [
            ("FP8（手册示例）", 8usize, true),
            ("FP64（完整指纹）", 64, true),
        ] {
            let (paths, data, sheets) = file_only_paths(&format!("clear-fp8-{input_len}"));
            let rec = record_with(2021001, 1, &fp(0xAB), 1);
            write_record(&K, &rec, &paths);
            let input = rec.fingerprint[..input_len].to_string();
            let scope = ResetScope {
                student: 2021001,
                session: 1,
                fingerprint: Some(&input),
                current_card_fingerprints: &[],
                force_clear_corrupted: false,
            };
            let report = clear(&K, &scope, &paths);
            assert_eq!(
                !report.deleted.is_empty(),
                expect_deleted,
                "{label} 的删除结果不对：{report:?}"
            );
            assert!(
                report.skipped_other_fingerprint.is_empty(),
                "{label} 不能被当成「异指纹」跳过：{report:?}"
            );
            assert!(
                report.remaining.is_empty(),
                "{label} 删除后不应有残留：{report:?}"
            );
            assert!(!data.join("submitted-2021001-1-abababab.ledger").exists());
            assert!(!sheets.join(".submitted-2021001-1-abababab").exists());
            assert!(matches!(
                lookup(&K, 2021001, 1, &rec.fingerprint, &paths),
                LedgerState::None
            ));
        }

        // 前 8 位对不上的输入：候选在文件名过滤阶段就被排除，不能删也不能报「已删除」。
        let (paths, _data, _sheets) = file_only_paths("clear-fp8-mismatch");
        let rec = record_with(2021001, 1, &fp(0xAB), 1);
        write_record(&K, &rec, &paths);
        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: Some("ffffffff"),
            current_card_fingerprints: &[],
            force_clear_corrupted: false,
        };
        let report = clear(&K, &scope, &paths);
        assert!(report.deleted.is_empty(), "{report:?}");
        assert_eq!(
            report.remaining.len(),
            2,
            "别的指纹的账本必须保留：{report:?}"
        );
    }

    /// P3：完整 64 位 `--fingerprint` 必须按完整值精确匹配：
    /// 前 8 位相同、第 9 位打错时**不能**删账本（旧实现统一按前 8 位比较，会误删）。
    #[test]
    fn clear_full_fingerprint_requires_full_match() {
        let (paths, _data, _sheets) = file_only_paths("clear-fp64-typo");
        let rec = record_with(2021001, 1, &fp(0xAB), 1);
        write_record(&K, &rec, &paths);

        // 构造「前 8 位相同、第 9 位不同」的 64 位输入。
        let mut typo = rec.fingerprint.clone();
        let replacement = if typo.as_bytes()[8] == b'0' { '1' } else { '0' };
        typo.replace_range(8..9, &replacement.to_string());
        assert_eq!(&typo[..8], &rec.fingerprint[..8], "前提：前 8 位相同");
        assert_ne!(typo, rec.fingerprint, "前提：完整值不同");

        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: Some(&typo),
            current_card_fingerprints: &[],
            force_clear_corrupted: false,
        };
        let report = clear(&K, &scope, &paths);
        assert!(
            report.deleted.is_empty(),
            "打错一位的完整指纹不能删账本：{report:?}"
        );
        assert!(
            !report.skipped_other_fingerprint.is_empty(),
            "必须如实报告「指纹不一致、未删」：{report:?}"
        );
        assert_eq!(report.remaining.len(), 2, "两处账本都必须还在：{report:?}");

        // 正向对照：正确的完整指纹仍然能删（不能因为口径变严就删不掉）。
        let scope = ResetScope {
            student: 2021001,
            session: 1,
            fingerprint: Some(&rec.fingerprint),
            current_card_fingerprints: &[],
            force_clear_corrupted: false,
        };
        let report = clear(&K, &scope, &paths);
        assert!(!report.deleted.is_empty(), "正确指纹应删除：{report:?}");
        assert!(report.remaining.is_empty(), "{report:?}");
    }

    /// `ClearReport.checked` 必须如实列出本次检查的位置：CLI 的「复查」靠它说明范围。
    #[test]
    fn clear_report_lists_checked_locations() {
        let (paths, data, sheets) = file_only_paths("clear-checked");
        let report = clear(&K, &ResetScope::new(2021001, 1), &paths);
        assert!(
            report
                .checked
                .iter()
                .any(|c| c.contains("用户数据目录") && c.contains(&data.display().to_string())),
            "必须列出用户数据目录：{report:?}"
        );
        assert!(
            report
                .checked
                .iter()
                .any(|c| c.contains("答题卡目录") && c.contains(&sheets.display().to_string())),
            "必须列出答题卡目录：{report:?}"
        );
        assert!(
            !report.checked.iter().any(|c| c.contains("注册表")),
            "注册表关闭时不能声称检查过：{report:?}"
        );
    }

    /// C-P3-2：恢复出**已交卷**卡时补写账本必须幂等——
    /// 上次运行可能只写进了删卡即消失的隐藏文件，补写后 durable 位置也要有。
    #[test]
    fn rewriting_record_repairs_missing_durable_location() {
        let root = tmp("repair-durable");
        let data = root.join("submitted");
        let sheets = root.join("answers");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&sheets).unwrap();
        let rec = record(2021001, 1, 100);

        // 模拟上次运行：用户目录不可用，只写进了答题卡同目录隐藏文件。
        let hidden_only = LedgerPaths {
            data_submitted_dir: None,
            sheet_dir: Some(sheets.clone()),
            registry: false,
        };
        let first = write_record(&K, &rec, &hidden_only);
        assert!(first.hidden_only, "前提：只写进隐藏文件：{first:?}");

        // 恢复出已交卷卡后补写（GUI 的 flush_submission_ledger 行为）。
        let full = LedgerPaths {
            data_submitted_dir: Some(data.clone()),
            sheet_dir: Some(sheets.clone()),
            registry: false,
        };
        let repair = write_record(&K, &rec, &full);
        assert!(
            repair.durable_ok(),
            "补写后用户数据目录应成功（幂等重写）：{repair:?}"
        );
        assert!(!repair.hidden_only, "{repair:?}");

        // 学生把答题卡（连同隐藏账本）删掉后，补写的 durable 位置仍能拦住。
        std::fs::remove_dir_all(&sheets).unwrap();
        assert!(
            matches!(
                lookup(&K, 2021001, 1, &rec.fingerprint, &full),
                LedgerState::Found(r) if r == rec
            ),
            "补写后删卡仍必须被拦（C-P3-2 的目的）"
        );
        let _ = std::fs::remove_dir_all(&root);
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
        let scope = ResetScope::new(student, session);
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
                    lookup(&K, student, session, &rec.fingerprint, &paths),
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
        assert!(report.durable_ok());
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
            lookup(&K, student, session, &rec.fingerprint, &paths),
            LedgerState::Found(r) if r == rec
        ));

        // 删掉两个文件位置，仅靠注册表也必须 Found（注册表这处真的能兜底）。
        std::fs::remove_dir_all(&data).unwrap();
        std::fs::remove_dir_all(&sheets).unwrap();
        assert!(matches!(
            lookup(&K, student, session, &rec.fingerprint, &paths),
            LedgerState::Found(_)
        ));

        // clear 必须删掉注册表这一处。
        let cleared = clear(&K, &scope, &paths);
        assert!(
            cleared.deleted.iter().any(|l| l.contains("注册表")),
            "clear 必须报告删除了注册表位置：{cleared:?}"
        );
        assert_eq!(
            lookup(&K, student, session, &rec.fingerprint, &paths),
            LedgerState::None
        );
    }
}
