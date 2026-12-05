//! 答题卡：数据模型、序列化、加密封装。
//!
//! ## 为什么放在 common
//!
//! 学生端负责**写**、builder 负责**读**（教师校验工具），两端必须对同一份
//! 字节格式达成一致。放在 common 里只有一份实现，改格式时不会漏掉一边。
//!
//! ## 安全边界（如实声明）
//!
//! 密钥由 `K_manifest` 派生，而 `K_manifest` 就嵌在学生端 exe 里——学生能
//! 还原它，因此**加密只能挡"随手改"，挡不住有心人**。这套机制真正保证的是：
//!
//! 1. 磁盘上没有明文答题卡；
//! 2. 学号/场次/试卷指纹被写进 AAD，改任一项都会解密失败；
//! 3. 教师侧可以用 master 解开并核对。
//!
//! 不保证：学生会伪造自己的答案、同包学生互相读取对方的答题卡。
//! 真正的防作弊只能靠现场监考或在线提交。

use std::path::Path;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::crypto;
use crate::picker::Paper;

/// 文件魔数（8 字节）。v2 起用新魔数，读取时仍接受 v1 旧卡。
pub const MAGIC: &[u8; 8] = b"EESANS02";
/// v1 旧魔数（只读兼容）。
pub const MAGIC_V1: &[u8; 8] = b"EESANS01";
/// 当前文件版本。v2 增加“学生自报代码语言”。
pub const VERSION: u32 = 2;
/// 可读取的最低版本。
pub const MIN_SUPPORTED_VERSION: u32 = 1;
/// 指纹长度（blake3 hex）。
pub const FP_LEN: usize = 64;
/// HKDF 用途标签。
const HKDF_INFO: &str = "ees-answer-sheet-v1";
/// 整张答题卡**答案内容**总字节上限：防止伪造/畸形卡把解析内存放大。
///
/// 注意这**不是**「单题上限」：格式层只限制整卡合计 16 MiB。
/// 「单题上限」是客户端输入控件自己的限制（代码题 1 MiB、问答 5000 字符、
/// 填空/改错仅受整卡合计限制），非客户端写入的卡只受这里的整卡限制。
pub const MAX_TOTAL_ANSWER_BYTES: usize = 16 * 1024 * 1024;
/// 单个 `.eea` 文件字节上限（明文头 + 密文 + JSON 开销）。
///
/// 与 [`MAX_TOTAL_ANSWER_BYTES`] 是两个层次：这里是文件层 DoS 上限
/// （教师机读卡前先判长度），16 MiB 是格式层答案内容上限。
///
/// **口径必须自洽（P3）**：答案串写进 JSON 时，控制字符最坏按 `\u00XX` 转义
/// 膨胀 **6 倍**。旧上限 64 MiB 与「内容 16 MiB」不是超集关系——一张按内容上限
/// 合法的卡（16 MiB 控制字符 → 约 96 MiB JSON）会被当成「异常大/疑似伪造」拒绝。
/// 现在取 16 MiB × 6 + 头部与结构开销 = 128 MiB，保证内容合法的卡一定能被读入。
/// 唯一来源是本常量；读取层（`container::MAX_ANSWER_SHEET_FILE_BYTES`）引用它，
/// 不再各写一份常量。
pub const MAX_ANSWER_SHEET_FILE_BYTES: usize = 128 * 1024 * 1024;

/// 答题卡错误。
#[derive(Debug, thiserror::Error)]
pub enum AnswerSheetError {
    #[error("答题卡文件头不正确（不是本程序生成的文件）")]
    BadMagic,
    #[error("不支持的答题卡版本 {0}")]
    BadVersion(u32),
    #[error("答题卡文件过短")]
    Truncated,
    #[error("试卷指纹格式错误")]
    BadFingerprint,
    #[error("解密失败（密钥不匹配或文件被改动）")]
    Decrypt,
    #[error("答题卡内容损坏：{0}")]
    BadContent(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// serde 跳过零值的辅助函数：旧版工具不认识 `focus_lost` 字段，
/// 零值不写盘可以让"没有切屏记录"的卡与旧格式**逐字节一致**。
fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// 一名学生的答题卡。
///
/// `answers` 与 `qids` 等长同序：`None` 表示未作答，`Some("")` 表示作答但留空。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnswerSheet {
    pub version: u32,
    pub student_id: u64,
    pub session_id: u32,
    /// 试卷指纹（blake3 hex），绑定"这一份卷"。
    pub paper_fingerprint: String,
    /// 与试卷同序的题目 ID。
    pub qids: Vec<String>,
    /// 每题一个答案字符串；补全/改错是 JSON 数组文本。
    pub answers: Vec<Option<String>>,
    /// 最后修改时间（Unix 秒）。
    pub updated_unix: u64,
    /// 是否已交卷（冻结）。
    pub submitted: bool,
    /// 交卷时间（Unix 秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_unix: Option<u64>,
    /// 学生对各代码题自报的语言（qid → 语言）。
    ///
    /// 只记录学生**显式选择**的语言，用于阅卷时参考与显示；
    /// 不参与判分，也不影响试卷指纹。旧 v1 答题卡没有该字段。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub chosen_code_languages: std::collections::BTreeMap<String, String>,
    /// 本场考试学生「离开窗口」的次数（交卷/到点收卷时冻结写入）。
    ///
    /// 为什么要写进答题卡：切屏审计是**同目录的另一个 JSONL 文件**，老师收卡时
    /// 可能只拿走 `.eea`；把次数写进卡里并随交卷冻结，学生事后删改审计文件也
    /// 影响不了这一项。仅作考务参考，不参与判分，不影响试卷指纹。
    ///
    /// **口径边界（P3-8）**：这一项只保证「改 JSONL 不影响卡里的值」。
    /// `.eea` 的加密密钥由 `K_manifest` 派生，而 `K_manifest` 就在学生端包里
    /// （R-01/R-02 已接受它可被提取），因此持有 `K_manifest` 的人可以解密、
    /// 改值、重新封装这张卡——这属于 R-02「答题卡可重封」的已接受边界，
    /// 不是本字段能防住的。别把「冻结」宣传成防篡改。
    ///
    /// 兼容性：字段是新加的，**旧卡没有它时 serde default 为 0**（旧版本学生端
    /// 不记录切屏，视为零次）；旧版 builder/校验工具反序列化时会忽略未知字段，
    /// 所以文件版本号保持 2 不变，不需要同步升级两边。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub focus_lost: u32,
}

impl AnswerSheet {
    /// 依据试卷生成空答题卡。
    ///
    /// **必须**用已抽题后的 `Paper`，而不是题库原始顺序——顺序与数量都以
    /// 试卷为准，否则学生的作答会和题目对不上。
    pub fn from_paper(paper: &Paper, student_id: u64, session_id: u32, now_unix: u64) -> Self {
        let qids: Vec<String> = paper
            .sections
            .iter()
            .flat_map(|s| s.items.iter().map(|i| i.id.clone()))
            .collect();
        let answers = vec![None; qids.len()];
        Self {
            version: VERSION,
            student_id,
            session_id,
            paper_fingerprint: paper.fingerprint(),
            qids,
            answers,
            updated_unix: now_unix,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: std::collections::BTreeMap::new(),
            focus_lost: 0,
        }
    }

    /// 结构自检：长度一致、指纹合法。
    pub fn validate(&self) -> Result<(), AnswerSheetError> {
        if self.version != VERSION {
            return Err(AnswerSheetError::BadVersion(self.version));
        }
        if self.chosen_code_languages.len() > self.qids.len() {
            return Err(AnswerSheetError::BadContent(format!(
                "自报语言条目 {} 多于题目数 {}",
                self.chosen_code_languages.len(),
                self.qids.len()
            )));
        }
        for (qid, lang) in &self.chosen_code_languages {
            if !self.qids.iter().any(|q| q == qid) {
                return Err(AnswerSheetError::BadContent(format!(
                    "自报语言里的题号 {qid} 不在本卡题目列表中"
                )));
            }
            if lang.len() > 16 || !crate::model::CODE_LANGUAGES.contains(&lang.as_str()) {
                return Err(AnswerSheetError::BadContent(format!(
                    "自报语言 {lang} 不是受支持的语言"
                )));
            }
        }
        if self.paper_fingerprint.len() != FP_LEN
            || !self
                .paper_fingerprint
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return Err(AnswerSheetError::BadFingerprint);
        }
        // 交卷标志与交卷时间必须一致，否则教师端会显示"未交卷"却已冻结
        if self.submitted && self.submitted_unix.is_none() {
            return Err(AnswerSheetError::BadContent(
                "submitted=true 但缺少 submitted_unix".into(),
            ));
        }
        if !self.submitted && self.submitted_unix.is_some() {
            return Err(AnswerSheetError::BadContent(
                "submitted=false 却带有 submitted_unix".into(),
            ));
        }
        if self.qids.len() != self.answers.len() {
            return Err(AnswerSheetError::BadContent(format!(
                "题目数 {} 与答案数 {} 不一致",
                self.qids.len(),
                self.answers.len()
            )));
        }
        let total = self.total_answer_bytes();
        if total > MAX_TOTAL_ANSWER_BYTES {
            return Err(AnswerSheetError::BadContent(format!(
                "答案总大小 {total} 字节超过上限 {} 字节",
                MAX_TOTAL_ANSWER_BYTES
            )));
        }
        Ok(())
    }

    /// 当前所有答案的 UTF-8 字节总数。
    pub fn total_answer_bytes(&self) -> usize {
        self.answers
            .iter()
            .filter_map(|a| a.as_ref().map(String::len))
            .sum()
    }

    /// 已作答题数。
    pub fn answered(&self) -> usize {
        self.answers.iter().filter(|a| a.is_some()).count()
    }

    /// 冻结（交卷）：之后不再接受修改。
    pub fn freeze(&mut self, now_unix: u64) {
        // 幂等：到点自动收卷与手动交卷可能同时触发，不能改写首次交卷时间。
        if self.submitted {
            return;
        }
        self.submitted = true;
        self.submitted_unix = Some(now_unix);
        self.updated_unix = now_unix;
    }

    /// 设置第 `idx` 题的答案（已冻结则忽略）。
    pub fn set_answer(&mut self, idx: usize, value: Option<String>, now_unix: u64) -> bool {
        if self.submitted || idx >= self.answers.len() {
            return false;
        }
        if self.answers[idx] == value {
            return false;
        }
        self.answers[idx] = value;
        self.updated_unix = now_unix;
        true
    }

    /// 记录学生显式选择的代码语言（已冻结则忽略）。
    pub fn set_chosen_language(&mut self, qid: &str, language: &str, now_unix: u64) -> bool {
        if self.submitted {
            return false;
        }
        if !crate::model::CODE_LANGUAGES.contains(&language) {
            return false;
        }
        if !self.qids.iter().any(|q| q == qid) {
            return false;
        }
        let previous = self.chosen_code_languages.get(qid).cloned();
        if previous.as_deref() == Some(language) {
            return false;
        }
        self.chosen_code_languages
            .insert(qid.to_string(), language.to_string());
        self.updated_unix = now_unix;
        true
    }

    /// 找到某题目 ID 的下标（校验时用于对齐）。
    pub fn index_of(&self, qid: &str) -> Option<usize> {
        self.qids.iter().position(|q| q == qid)
    }
}

// ---------------------------------------------------------------- 多部分答案编码

/// 把多个空/多条改正项编码成一个字符串（JSON 数组文本）。
///
/// 为什么用 JSON：C 语言答案里 `||`、引号、反斜杠都合法，自定义分隔符
/// 一定要处理转义，而 JSON 是零歧义的。
pub fn encode_parts(parts: &[String]) -> String {
    serde_json::to_string(parts).unwrap_or_else(|_| "[]".to_string())
}

/// 解码 `encode_parts` 的结果；不是 JSON 数组时退化成单元素。
pub fn decode_parts(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text).unwrap_or_else(|_| vec![text.to_string()])
}

/// 改错答案编码：`[{"line":"3","answer":"return x*x;"}]`。
pub fn encode_fixes(fixes: &[(String, String)]) -> String {
    let items: Vec<serde_json::Value> = fixes
        .iter()
        .map(|(line, answer)| serde_json::json!({"line": line, "answer": answer}))
        .collect();
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string())
}

/// 解码改错答案。
pub fn decode_fixes(text: &str) -> Vec<(String, String)> {
    serde_json::from_str::<Vec<serde_json::Value>>(text)
        .map(|items| {
            items
                .into_iter()
                .map(|v| {
                    (
                        v.get("line")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        v.get("answer")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- 加密封装

/// 派生答题卡密钥：`HKDF(K_manifest, salt = 试卷指纹, info = "ees-answer-sheet-v1")`。
pub fn answer_key(
    k_manifest: &[u8; 32],
    paper_fingerprint: &str,
) -> Result<Zeroizing<[u8; 32]>, AnswerSheetError> {
    let salt = hex::decode(paper_fingerprint).map_err(|_| AnswerSheetError::BadFingerprint)?;
    Ok(crypto::hkdf_derive(k_manifest, &salt, HKDF_INFO))
}

fn aad(student_id: u64, session_id: u32, fingerprint: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 4 + FP_LEN);
    out.extend_from_slice(&student_id.to_le_bytes());
    out.extend_from_slice(&session_id.to_le_bytes());
    out.extend_from_slice(fingerprint.as_bytes());
    out
}

/// 把答题卡封装成落盘字节。
///
/// 布局：`magic(8) | version(4) | student_id(8) | session_id(4) | fp(64) | encrypt(...)`。
/// 头部三项是**明文**——它们不是秘密（文件名里也有），但参与 AAD，
/// 任何一项被改动都会导致解密失败。
pub fn seal(k_manifest: &[u8; 32], sheet: &AnswerSheet) -> Result<Vec<u8>, AnswerSheetError> {
    sheet.validate()?;
    let key = answer_key(k_manifest, &sheet.paper_fingerprint)?;
    let plaintext = serde_json::to_vec(sheet)
        .map_err(|e| AnswerSheetError::BadContent(format!("序列化失败: {e}")))?;
    let ct = crypto::encrypt(
        &key,
        &plaintext,
        &aad(sheet.student_id, sheet.session_id, &sheet.paper_fingerprint),
    )
    .map_err(|_| AnswerSheetError::Decrypt)?;

    let mut out = Vec::with_capacity(8 + 4 + 8 + 4 + FP_LEN + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&sheet.student_id.to_le_bytes());
    out.extend_from_slice(&sheet.session_id.to_le_bytes());
    out.extend_from_slice(sheet.paper_fingerprint.as_bytes());
    out.extend_from_slice(&ct);
    Ok(out)
}

/// 解析答题卡文件的**明文头部**（不解密），用于选择密钥与展示。
#[derive(Debug, Clone, PartialEq)]
pub struct AnswerFileHeader {
    pub version: u32,
    pub student_id: u64,
    pub session_id: u32,
    pub paper_fingerprint: String,
}

/// 读取头部；不校验内容真伪（那是 `open` 的事）。
pub fn read_header(bytes: &[u8]) -> Result<AnswerFileHeader, AnswerSheetError> {
    const HEAD: usize = 8 + 4 + 8 + 4 + FP_LEN;
    if bytes.len() < HEAD {
        return Err(AnswerSheetError::Truncated);
    }
    let magic = &bytes[..8];
    if magic != MAGIC && magic != MAGIC_V1 {
        return Err(AnswerSheetError::BadMagic);
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4 字节"));
    if !(MIN_SUPPORTED_VERSION..=VERSION).contains(&version) {
        return Err(AnswerSheetError::BadVersion(version));
    }
    // 魔数与版本必须自洽：v1 魔数只能配 v1，避免手工拼出的“半新半旧”文件。
    if magic == MAGIC_V1 && version != 1 {
        return Err(AnswerSheetError::BadVersion(version));
    }
    let student_id = u64::from_le_bytes(bytes[12..20].try_into().expect("8 字节"));
    let session_id = u32::from_le_bytes(bytes[20..24].try_into().expect("4 字节"));
    let fp = std::str::from_utf8(&bytes[24..HEAD])
        .map_err(|_| AnswerSheetError::BadFingerprint)?
        .to_string();
    Ok(AnswerFileHeader {
        version,
        student_id,
        session_id,
        paper_fingerprint: fp,
    })
}

/// 解密并校验答题卡。
pub fn open(k_manifest: &[u8; 32], bytes: &[u8]) -> Result<AnswerSheet, AnswerSheetError> {
    const HEAD: usize = 8 + 4 + 8 + 4 + FP_LEN;
    // 文件层 DoS 上限：调用方可能已经把整个文件读进内存（教师工具读学生交来的卡），
    // 但格式层也要自己兜一道，别让「读到超大盘」只是调用方的责任。
    if bytes.len() > MAX_ANSWER_SHEET_FILE_BYTES {
        return Err(AnswerSheetError::BadContent(format!(
            "答题卡文件异常大（{} 字节，上限 {} 字节），疑似损坏或伪造",
            bytes.len(),
            MAX_ANSWER_SHEET_FILE_BYTES
        )));
    }
    let header = read_header(bytes)?;
    if header.paper_fingerprint.len() != FP_LEN {
        return Err(AnswerSheetError::BadFingerprint);
    }
    let key = answer_key(k_manifest, &header.paper_fingerprint)?;
    let plaintext = crypto::decrypt(
        &key,
        &bytes[HEAD..],
        &aad(
            header.student_id,
            header.session_id,
            &header.paper_fingerprint,
        ),
    )
    .map_err(|_| AnswerSheetError::Decrypt)?;
    let mut sheet: AnswerSheet = serde_json::from_slice(&plaintext)
        .map_err(|e| AnswerSheetError::BadContent(format!("解析 JSON 失败: {e}")))?;
    if sheet.version != header.version {
        return Err(AnswerSheetError::BadContent(format!(
            "头部版本 {} 与内容版本 {} 不一致",
            header.version, sheet.version
        )));
    }
    // 旧 v1 卡读入后统一升为当前内存版本；缺失字段由 serde default 补齐。
    sheet.version = VERSION;
    sheet.validate()?;
    // 头部与内容必须一致（防"换了头部另配一份密文"）
    if sheet.student_id != header.student_id
        || sheet.session_id != header.session_id
        || sheet.paper_fingerprint != header.paper_fingerprint
    {
        return Err(AnswerSheetError::BadContent(
            "文件头与内容不一致（可能被拼接篡改）".into(),
        ));
    }
    Ok(sheet)
}

/// 原子写的唯一临时文件名。
///
/// P1：旧实现用固定 `path.with_extension("tmp")`——同名答题卡（同一学生同一场次）
/// 被两个进程同时自动保存时，两个写者共用同一个 `.tmp`，交错写入会落盘成
/// 「前半段是一个进程、后半段是另一个进程」的混合文件。双击两次图标就会触发。
/// 进程内两个线程同时写（例如收卷与自动保存）同理。
///
/// 组成：目标文件名 + pid + 进程内原子序号 + 时间纳秒 + 随机数。
/// 进程间靠 pid/随机数，进程内靠原子序号，时间只作额外扰动。
fn unique_temp_path(path: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let random: u64 = rand::random();
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sheet.eea".into());
    path.with_file_name(format!(".{base}.{pid}.{seq}.{nanos:x}.{random:016x}.tmp"))
}

/// 把临时文件替换成目标；Windows 上并发替换同一目标会短暂报 `PermissionDenied`
/// （ERROR_ACCESS_DENIED / ERROR_SHARING_VIOLATION），短重试即可。
///
/// 这不是「忽略错误」：其它错误立即返回，重试也只针对这个明确的竞态错误。
fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    const MAX_ATTEMPTS: u32 = 20;
    for attempt in 0..MAX_ATTEMPTS {
        match std::fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt + 1 < MAX_ATTEMPTS =>
            {
                std::thread::sleep(std::time::Duration::from_millis(2 * u64::from(attempt + 1)));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("循环内要么成功、要么返回错误")
}

/// 原子写：先写唯一命名的 `.tmp` 再 rename，断电不会留下半个文件。
///
/// `durable = true` 时在 rename **之前**对临时文件 `sync_all()`：交卷那一份写不下去
/// 就等于学生丢卡（而且服务端会按「文件存在」判定已交卷），必须真正落盘。
/// 自动保存（每 400 ms 一次）用 `false`：每次都 fsync 会把学生机磁盘打满，
/// 进程崩溃不丢（页缓存还在），只有断电可能丢最近几秒。
///
/// 失败路径（写盘失败 / rename 失败）必须删掉自己的临时文件——答题卡目录里留下
/// 半成品既占空间又会被误认为可恢复数据。
pub fn write_atomic(path: &Path, bytes: &[u8], durable: bool) -> std::io::Result<()> {
    let tmp = unique_temp_path(path);
    let result = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        if durable {
            // 用**写**句柄 fsync：Windows 上 `File::open` 得到的只读句柄调用
            // `FlushFileBuffers` 会返回 ERROR_ACCESS_DENIED，fsync 等于没做。
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
        } else {
            std::fs::write(&tmp, bytes)?;
        }
        replace_file(&tmp, path)?;
        if durable {
            // rename 本身也要落盘：只 fsync 文件、不 fsync 目录时，断电后目录项可能回退到
            // 旧名字（旧卡是完整的，但「刚交的卡」会看不见）。Windows 没有对应语义，忽略错误。
            #[cfg(unix)]
            if let Some(dir) = path.parent() {
                let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ExamBank, Question};
    use crate::picker::generate_paper;

    fn sheet() -> AnswerSheet {
        let bank = ExamBank {
            exam_id: "m".into(),
            title: "数学".into(),
            pick: 2,
            questions: (0..2)
                .map(|i| Question {
                    id: format!("q{i}"),
                    qtype: "single".into(),
                    stem: "s".into(),
                    options: vec!["a".into(), "b".into()],
                    code_language: None,
                    code_languages: Vec::new(),
                    samples: Vec::new(),
                    body: Default::default(),
                    kp: None,
                    difficulty: None,
                    answer: None,
                    judge: None,
                    score: 2,
                })
                .collect(),
        };
        let paper = generate_paper(2021001, 1, b"salt", &[bank], |_e, f| f).unwrap();
        AnswerSheet::from_paper(&paper, 2021001, 1, 1000)
    }

    #[test]
    fn from_paper_matches_item_count() {
        let s = sheet();
        assert_eq!(s.qids.len(), 2);
        assert_eq!(s.answers.len(), 2);
        assert!(s.answers.iter().all(|a| a.is_none()));
        assert!(!s.submitted);
    }

    #[test]
    fn seal_open_roundtrip() {
        let mut s = sheet();
        s.set_answer(0, Some("B".into()), 1001);
        s.set_answer(1, Some(encode_parts(&["a || b".into(), "c".into()])), 1002);
        let k = [7u8; 32];
        let bytes = seal(&k, &s).unwrap();
        let back = open(&k, &bytes).unwrap();
        assert_eq!(back, s);
        assert_eq!(
            decode_parts(&back.answers[1].clone().unwrap()),
            ["a || b", "c"]
        );
    }

    #[test]
    fn code_answer_roundtrip_preserves_indentation_and_newlines() {
        let mut s = sheet();
        let code = "def f(x):\r\n\tif x:\r\n\t\treturn \"a\\tb\"  \r\n\r\n";
        s.set_answer(0, Some(code.to_string()), 1003);
        let k = [9u8; 32];
        let bytes = seal(&k, &s).unwrap();
        let back = open(&k, &bytes).unwrap();
        assert_eq!(back.answers[0].as_deref(), Some(code));
    }

    #[test]
    fn chosen_languages_roundtrip_and_validate() {
        let mut s = sheet();
        assert!(s.set_chosen_language("q0", "cpp", 1001));
        assert!(!s.set_chosen_language("q0", "cpp", 1002), "同值不应重复写");
        assert!(
            !s.set_chosen_language("nope", "c", 1003),
            "题号不在卡内应拒绝"
        );
        assert!(
            !s.set_chosen_language("q1", "brainfuck", 1004),
            "非法语言应拒绝"
        );
        let k = [11u8; 32];
        let bytes = seal(&k, &s).unwrap();
        let back = open(&k, &bytes).unwrap();
        assert_eq!(
            back.chosen_code_languages.get("q0").map(String::as_str),
            Some("cpp")
        );
    }

    #[test]
    fn v1_card_without_language_field_is_readable() {
        let mut s = sheet();
        s.set_answer(0, Some("B".into()), 1001);
        // 手工构造 v1 落盘字节：旧魔数、版本 1、JSON 里没有 chosen_code_languages，
        // 也没有切屏次数（v1 学生端不记录切屏）。
        let mut v1 = serde_json::to_value(&s).unwrap();
        v1["version"] = serde_json::json!(1);
        v1.as_object_mut().unwrap().remove("chosen_code_languages");
        v1.as_object_mut().unwrap().remove("focus_lost");
        let plaintext = serde_json::to_vec(&v1).unwrap();
        let key = answer_key(&[12u8; 32], &s.paper_fingerprint).unwrap();
        let ct = crypto::encrypt(
            &key,
            &plaintext,
            &aad(s.student_id, s.session_id, &s.paper_fingerprint),
        )
        .unwrap();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC_V1);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&s.student_id.to_le_bytes());
        bytes.extend_from_slice(&s.session_id.to_le_bytes());
        bytes.extend_from_slice(s.paper_fingerprint.as_bytes());
        bytes.extend_from_slice(&ct);
        let back = open(&[12u8; 32], &bytes).expect("旧 v1 卡必须仍可读");
        assert_eq!(back.version, VERSION, "读入后统一升为当前版本");
        assert!(back.chosen_code_languages.is_empty());
        assert_eq!(back.focus_lost, 0, "旧卡没有切屏次数字段时默认 0");
        assert_eq!(back.answers[0].as_deref(), Some("B"));
    }

    /// 切屏次数必须随答题卡加解密往返，且冻结后不可再改。
    #[test]
    fn focus_lost_roundtrip_and_frozen() {
        let mut s = sheet();
        s.focus_lost = 3;
        s.freeze(1234);
        let k = [13u8; 32];
        let bytes = seal(&k, &s).unwrap();
        let back = open(&k, &bytes).unwrap();
        assert_eq!(back.focus_lost, 3, "切屏次数必须随卡往返");
        assert_eq!(back.submitted_unix, Some(1234));
    }

    /// 零次切屏不写字段：旧版工具看到的 JSON 与旧格式一致（兼容性）。
    #[test]
    fn zero_focus_lost_is_omitted_from_json() {
        let mut s = sheet();
        let value = serde_json::to_value(&s).unwrap();
        assert!(
            value.get("focus_lost").is_none(),
            "0 次不应写盘（旧工具不认识该字段）：{value}"
        );

        s.focus_lost = 2;
        let value = serde_json::to_value(&s).unwrap();
        assert_eq!(value["focus_lost"], serde_json::json!(2));

        // 反过来：缺字段的 JSON 读回来是 0（旧卡兼容）。
        let mut stripped = serde_json::to_value(&s).unwrap();
        stripped.as_object_mut().unwrap().remove("focus_lost");
        let back: AnswerSheet = serde_json::from_value(stripped).unwrap();
        assert_eq!(back.focus_lost, 0);
    }

    #[test]
    fn total_answer_size_is_capped() {
        let mut s = sheet();
        let half = MAX_TOTAL_ANSWER_BYTES / 2 + 1;
        s.answers = vec![Some("x".repeat(half)), Some("x".repeat(half))];
        assert!(matches!(s.validate(), Err(AnswerSheetError::BadContent(_))));
    }

    /// P3-4：`open` 自己也要兜文件层 DoS 上限，不能只依赖调用方 `fs::read` 前判大小。
    ///
    /// 这里构造「超过 64 MiB 的假卡」会真的分配一块 64 MiB 内存（测试机可承受），
    /// 断言它在解密前就被拒绝、错误信息说明「异常大」。
    #[test]
    fn oversized_file_is_rejected_before_decrypt() {
        let bytes = vec![0u8; MAX_ANSWER_SHEET_FILE_BYTES + 1];
        let err = open(&[9u8; 32], &bytes).unwrap_err();
        assert!(
            matches!(err, AnswerSheetError::BadContent(_)),
            "应是内容错误（异常大）而不是解密失败: {err}"
        );
        assert!(
            err.to_string().contains("异常大"),
            "错误信息必须说明文件异常大: {err}"
        );
    }

    /// P3：文件上限必须覆盖「内容上限 × JSON 转义最坏 6 倍」，否则按内容上限
    /// 合法的卡会被文件层当成「异常大」拒绝（两个上限不是超集关系）。
    #[test]
    fn file_cap_covers_json_escape_worst_case() {
        // 用 let 承接常量，避免 clippy::assertions_on_constants 把口径断言当死断言。
        let file_cap = MAX_ANSWER_SHEET_FILE_BYTES;
        let content_cap = MAX_TOTAL_ANSWER_BYTES;
        assert!(
            file_cap >= content_cap * 6 + 1024 * 1024,
            "文件上限 {file_cap} 未覆盖 16 MiB × 6 倍转义膨胀"
        );
    }

    #[test]
    fn wrong_key_fails() {
        let s = sheet();
        let bytes = seal(&[1u8; 32], &s).unwrap();
        assert!(matches!(
            open(&[2u8; 32], &bytes),
            Err(AnswerSheetError::Decrypt)
        ));
    }

    #[test]
    fn tampered_header_fails() {
        let s = sheet();
        let mut bytes = seal(&[3u8; 32], &s).unwrap();
        // 改学号（AAD 的一部分）
        bytes[12] ^= 0xFF;
        assert!(matches!(
            open(&[3u8; 32], &bytes),
            Err(AnswerSheetError::Decrypt)
        ));
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let s = sheet();
        let mut bytes = seal(&[4u8; 32], &s).unwrap();
        let n = bytes.len();
        bytes[n - 1] ^= 0x01;
        assert!(matches!(
            open(&[4u8; 32], &bytes),
            Err(AnswerSheetError::Decrypt)
        ));
    }

    #[test]
    fn bad_magic_rejected() {
        let mut bytes = seal(&[5u8; 32], &sheet()).unwrap();
        bytes[0] = b'X';
        assert!(matches!(
            read_header(&bytes),
            Err(AnswerSheetError::BadMagic)
        ));
    }

    #[test]
    fn frozen_sheet_rejects_edits() {
        let mut s = sheet();
        s.freeze(2000);
        assert!(!s.set_answer(0, Some("A".into()), 2001));
        assert_eq!(s.answers[0], None);
        assert!(s.submitted);
        assert_eq!(s.submitted_unix, Some(2000));
    }

    #[test]
    fn length_mismatch_rejected() {
        let mut s = sheet();
        s.answers.pop();
        assert!(matches!(s.validate(), Err(AnswerSheetError::BadContent(_))));
        assert!(seal(&[6u8; 32], &s).is_err());
    }

    #[test]
    fn parts_and_fixes_roundtrip() {
        let parts = vec!["a || b".to_string(), "\"引号\"".to_string(), "".to_string()];
        assert_eq!(decode_parts(&encode_parts(&parts)), parts);

        let fixes = vec![
            ("3".to_string(), "return x * x;".to_string()),
            ("7".to_string(), "if(i % 2 == 0)".to_string()),
        ];
        assert_eq!(decode_fixes(&encode_fixes(&fixes)), fixes);
    }

    /// 目录里除指定文件名外不应有任何残留（失败/并发路径的临时文件清理断言）。
    fn leftover_files(dir: &Path, keep: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).expect("读测试目录") {
            let name = entry
                .expect("目录项")
                .file_name()
                .to_string_lossy()
                .into_owned();
            if !keep.contains(&name.as_str()) {
                out.push(name);
            }
        }
        out.sort();
        out
    }

    #[test]
    fn write_atomic_replaces_file() {
        let dir = std::path::Path::new("target").join("answers-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.eea");
        write_atomic(&p, b"one", false).unwrap();
        // 交卷那次用 durable：这里顺便走一遍真 fsync 路径
        write_atomic(&p, b"two", true).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert!(
            leftover_files(&dir, &["a.eea"]).is_empty(),
            "成功路径不能残留临时文件：{:?}",
            leftover_files(&dir, &["a.eea"])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P1 回归：临时文件名必须每次调用都不同。
    ///
    /// 旧实现固定 `path.with_extension("tmp")`，两个进程写同一张卡时共用同一个
    /// `.tmp`，落盘内容可能是两个写者交错的混合字节。
    #[test]
    fn unique_temp_paths_differ_per_call() {
        let p = Path::new("target/answers-unique/answers-2021001-1-abcdef.eea");
        let a = unique_temp_path(p);
        let b = unique_temp_path(p);
        assert_ne!(a, b, "临时文件名必须唯一");
        for tmp in [&a, &b] {
            assert_eq!(tmp.parent(), p.parent(), "临时文件必须与目标同目录");
            let name = tmp.file_name().unwrap().to_string_lossy();
            assert!(name.ends_with(".tmp"), "临时文件名应以 .tmp 结尾：{name}");
            assert!(
                name.contains(&std::process::id().to_string()),
                "临时文件名应带 pid（跨进程唯一）：{name}"
            );
        }
    }

    /// P1 回归：两个写者并发写同一路径时：
    /// 1. 不互相覆盖对方的临时文件（不会产生混合内容）；
    /// 2. 最终落盘的是某一次写入的**完整字节**；
    /// 3. 不残留任何临时文件。
    ///
    /// 用同一进程内多线程模拟「双击两次启动两个实例」的写盘竞态。
    #[test]
    fn concurrent_writers_do_not_mix_or_leak_temp_files() {
        let dir = std::path::Path::new("target").join("answers-concurrent");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("answers-2021001-1-abcdef.eea");

        let mut handles = Vec::new();
        for writer in 0u8..8 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let payload = vec![writer; 4096];
                for round in 0..20 {
                    // 一半走 durable（真 fsync）路径，一半走普通路径。
                    write_atomic(&path, &payload, (writer + round) % 2 == 0)
                        .expect("并发写同一路径不应失败");
                }
            }));
        }
        for h in handles {
            h.join().expect("写线程不能 panic");
        }

        let bytes = std::fs::read(&path).expect("最终文件必须存在");
        assert_eq!(bytes.len(), 4096, "落盘内容必须是完整的一次写入");
        let first = bytes[0];
        assert!(
            bytes.iter().all(|b| *b == first),
            "落盘内容被两个写者混写了（同一文件里出现不同写入者的字节）"
        );
        let leftovers = leftover_files(&dir, &["answers-2021001-1-abcdef.eea"]);
        assert!(
            leftovers.is_empty(),
            "并发路径不能残留临时文件：{leftovers:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 失败清理：rename 失败（目标是被占用的目录）后不能留下自己的 `.tmp`。
    #[test]
    fn failed_write_atomic_cleans_up_temp_file() {
        let dir = std::path::Path::new("target").join("answers-fail");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 目标路径是个目录：write 临时文件能成功，rename 到目录必然失败。
        let blocked = dir.join("blocked.eea");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(
            write_atomic(&blocked, b"payload", false).is_err(),
            "目标为目录时应失败"
        );
        let leftovers = leftover_files(&dir, &["blocked.eea"]);
        assert!(
            leftovers.is_empty(),
            "失败路径必须删除临时文件：{leftovers:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn submitted_must_have_timestamp() {
        let mut s = sheet();
        s.submitted = true; // 没有 submitted_unix
        assert!(matches!(s.validate(), Err(AnswerSheetError::BadContent(_))));
        s.submitted_unix = Some(5);
        assert!(s.validate().is_ok());

        let mut t = sheet();
        t.submitted_unix = Some(5); // 没交卷却有时间
        assert!(matches!(t.validate(), Err(AnswerSheetError::BadContent(_))));
    }

    #[test]
    fn answered_counts_only_some() {
        let mut s = sheet();
        s.set_answer(0, Some("A".into()), 1);
        assert_eq!(s.answered(), 1);
        s.set_answer(1, Some(String::new()), 2); // 作答但留空也算"已作答"
        assert_eq!(s.answered(), 2);
    }
}
