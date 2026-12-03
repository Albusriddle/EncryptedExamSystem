//! 网页模式答题卡收据：`<answers-dir>/receipts.jsonl`（哈希链）。
//!
//! 网页模式里答题卡由服务端 [`crate::seal_and_export`] 生成，学生拿不到密钥、改不了；
//! 但**收卷之后**如果有人替换/篡改答题卡目录里的 `.eea`，单看文件本身没有痕迹。
//! 这里在每次「真正新写出一张卡」时追加一条收据，把文件哈希串成链：
//!
//! ```text
//! {"v":1,"student":…,"session":…,"file":"answers-….eea","sha256":"…","at":…,
//!  "prev":"<上一条 hash，首条为空>","hash":"…"}
//! hash = sha256_hex(prev "|" file "|" sha256 "|" at "|" student "|" session)
//! ```
//!
//! 用 `exam-builder verify-receipts` 可离线校验：链是否连续、文件哈希是否一致、
//! 目录里有没有未收录/已缺失的卡。
//!
//! **边界（必须与 R-02 一起读）**：
//! - 只证明「服务端封存之后没被改」，**不证明「这份卡是学生本人填的」**；
//! - 服务端被完全控制时，攻击者可以整条重造链——收据不是防服务端的；
//! - 收据文件本身是明文 JSONL（含学号），与 `events.jsonl` 同口径用文件权限收紧。

use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

/// 收据文件名（与 `events.jsonl` 同目录）。
pub(crate) const RECEIPT_FILE: &str = "receipts.jsonl";

/// 追加一条收据，返回是否真的写了（同文件同哈希的重复封存返回 `false`）。
pub(crate) fn append(
    answers_dir: &Path,
    lock: &Mutex<()>,
    student: u64,
    session: u32,
    file: &str,
    sha256: &str,
    at: u64,
) -> std::io::Result<bool> {
    // 与 `events.jsonl` 同口径：多线程追加必须串行，否则两条记录的字节会交错。
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = answers_dir.join(RECEIPT_FILE);
    let lines = read_lines(&path)?;

    // 幂等：如果链尾已经是「同一文件 + 同一哈希」，说明是同一份卡被重复封存
    // （例如状态写盘失败后重试、或「卡坏了重新导出」写出一模一样的内容），
    // 不再追加第二条——否则校验时会出现两条 sha 相同但链上冗余的记录。
    if let Some(last) = lines.last()
        && last.file == file
        && last.sha256 == sha256
    {
        return Ok(false);
    }

    let prev = lines.last().map(|l| l.hash.clone()).unwrap_or_default();
    let hash = chain_hash(&prev, file, sha256, at, student, session);
    let line = serde_json::json!({
        "v": 1,
        "student": student,
        "session": session,
        "file": file,
        "sha256": sha256,
        "at": at,
        "prev": prev,
        "hash": hash,
    })
    .to_string();

    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    // 收据含学号与交卷时间：与 events.jsonl 一样只留当前用户可读；失败只告警。
    if let Err(e) = crate::secure_fs::harden_file(&path) {
        eprintln!("⚠ 答题卡收据权限收紧失败 {}：{e}", path.display());
    }
    // 整行一次写入，即使将来有人去掉这把锁，也不容易写出半行。
    f.write_all(format!("{line}\n").as_bytes())?;
    f.flush()?;
    Ok(true)
}

/// 链式哈希：字段顺序固定（prev、file、sha256、at、student、session），用 `|` 分隔。
///
/// 改字段顺序/分隔符等于让历史收据全部失效——所以这里写成常量拼接并单独成函数，
/// 校验端（builder）必须用完全相同的拼法。
pub(crate) fn chain_hash(
    prev: &str,
    file: &str,
    sha256: &str,
    at: u64,
    student: u64,
    session: u32,
) -> String {
    let material = format!("{prev}|{file}|{sha256}|{at}|{student}|{session}");
    sha256_hex(material.as_bytes())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 读已有收据行（供追加时取链尾；坏行让追加失败而不是写出断链）。
fn read_lines(path: &Path) -> std::io::Result<Vec<ReceiptLine>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        out.push(ReceiptLine {
            file: value
                .get("file")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            sha256: value
                .get("sha256")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            hash: value
                .get("hash")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        });
    }
    Ok(out)
}

/// 追加时只需要读链尾的三个字段（完整校验在 builder 端）。
struct ReceiptLine {
    file: String,
    sha256: String,
    hash: String,
}

/// 记录一张刚落盘的答题卡。返回 `Ok(true)` 表示新增了一条收据。
///
/// 收据写入失败**不阻断封存**：考试现场「卡已经写出来了」是事实，收据是事后校验的
/// 辅助材料；失败已在调用方打告警，教师可以用 `verify-receipts` 发现缺失。
pub(crate) fn record_for_sheet(
    app: &crate::App,
    student: u64,
    session: u32,
    file: &str,
    sheet_bytes: &[u8],
    at: u64,
) -> std::io::Result<bool> {
    let sha = sha256_hex(sheet_bytes);
    append(
        &app.answers_dir,
        &app.receipt_log,
        student,
        session,
        file,
        &sha,
        at,
    )
}
