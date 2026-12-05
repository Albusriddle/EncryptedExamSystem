//! 学生端单文件容器格式（v2）。
//!
//! 布局（自解压 exe 内嵌 payload，运行时读自身尾部）：
//!
//! ```text
//! [ stub 代码 ][ payload bytes ][ payload_len:u64 ][ "EXAMTAIL" ]
//!
//! payload = MAGIC(8) | version(u32) | header_len(u32) | header_ct | blob_area
//! ```
//!
//! ## v2 相对 v1 的安全改进
//!
//! 1. **包里不再存储学生名单**。v1 把 `students: [..]` 明文放进信封内层，
//!    任何持有 master 的人都能一次读出全班学号。v2 改为**每个学生一个信封**，
//!    信封里只有该生自己的学号和场次元信息，且用 `Argon2id(学号‖场次‖salt)`
//!    加密——**包里搜不到任何学号**。
//! 2. **每场独立会话密钥**。v1 所有场次共用一个 `master` 派生的密钥，
//!    泄漏一个场次等于全部沦陷。v2 每场随机生成 `S_i`，只存在于该场学生的
//!    信封里，题库用 `HKDF(S_i, "bank")` 加密——场次之间密码学隔离。
//! 3. **题库元信息（题量/pick）下沉到加密数据段**，解锁前不可见。
//!
//! ## 客户端解锁流程
//!
//! ```text
//! 取网络时间 → 找时间窗内的场次 → Argon2id(学号,场次,salt) → 算 tag
//!   → 按 tag 直接定位自己的信封（只算一次 Argon2）
//!   → 解出 S_i → 解 data_i → 抽题
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use rayon::prelude::*;

use zeroize::Zeroizing;

use crate::crypto::{self, CryptoError, KdfParams, TAG_LEN};
use crate::model::{ExamBank, Session};

/// payload 起始魔数。
pub const MAGIC: &[u8; 8] = b"EXAMPKG3";
/// 尾部魔数，用于从 exe 末尾定位 payload。
pub const MAGIC_TAIL: &[u8; 8] = b"EXAMTAIL";
/// 当前格式版本。v5 时间令牌、v6 大题、v7 大题下的部分、v8 代码题。
pub const VERSION: u32 = 8;
/// v3–v8 可读；旧客户端最高 v7，因此含代码题的 v8 包会被旧客户端明确拒绝。
pub const MIN_SUPPORTED_VERSION: u32 = 3;
/// 无代码题时继续使用的最高旧版本；避免把普通包全部挡在门外。
const LEGACY_HIGH_VERSION: u32 = 7;

// ---------------------------------------------------------------- 不可信文件读取上限
//
// 教师侧工具读的都是**别人给的文件**：学生交来的 `.eea`、答题卡目录里的
// `receipts.jsonl`、考试包。`std::fs::read` 一个被篡改成 512 MiB 的假卡会把
// 教师机内存吃满、工具长时间无响应（P3-4）。所有读取都先看文件长度再决定读不读。
// 上限取「正常产物远达不到、DoS 也撑不住」的量级。
//
// 口径必须自洽（P3）：答题卡**内容**上限是 16 MiB（`answer_sheet::MAX_TOTAL_ANSWER_BYTES`），
// 但答案串进 JSON 时控制字符最坏按 `\u00XX` 转义膨胀 6 倍，所以**文件**上限取
// 16 MiB × 6 + 头部/结构开销（128 MiB），保证「按内容上限合法」的卡一定能被读入。

/// 单张答题卡文件上限。唯一来源在 `answer_sheet`（格式层还会再用它兜底一次），
/// 这里转成 `u64` 供读取层使用，避免两处常量各自漂移。
pub const MAX_ANSWER_SHEET_FILE_BYTES: u64 =
    crate::answer_sheet::MAX_ANSWER_SHEET_FILE_BYTES as u64;
/// 考试包文件上限（单文件 exe）。
///
/// 旧值 2 GiB 等于没设防：`fs::read` 的分配失败是 abort（不可捕获），且
/// `append_payload_to_exe` 还会再 `to_vec()` 一份 → 峰值翻倍。正常包（文档上限
/// 50 场 × 1000 人）是几十 MB 量级，512 MiB 已非常宽松。
pub const MAX_PACKAGE_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// 收据文件上限（`receipts.jsonl` 每场几百到几万行）。
///
/// 文档最大规模 50 场 × 1000 人 ≈ 5 万条 × ≈300 B ≈ 15–16.5 MiB；旧上限 16 MiB
/// 恰好压在这个量级上，一次重封/重交就会超限并让整条审计命令硬失败
/// （连"部分通过"的结论都拿不到）。提到 64 MiB 留出约 4 倍余量。
pub const MAX_RECEIPTS_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// 清单/密钥等小文本上限。
pub const MAX_SMALL_TEXT_BYTES: u64 = 16 * 1024 * 1024;

/// 带大小上限地读取不可信文件。
///
/// 先 `metadata()` 看长度，超过 `max_bytes` 直接拒绝（不分配内存）；错误信息
/// 要能让老师判断「这是异常文件」而不是「程序坏了」。
///
/// P3 加固（旧实现有三处残余）：
/// 1. `metadata()` 与 `fs::read` 之间文件可被追加（TOCTOU）——改为**先打开句柄**，
///    用句柄的 metadata 判定，再 `Read::take(max+1)` 有界读取；读超上限就报错；
/// 2. 长度报 0 的伪文件（FIFO / 设备 / 目录）能绕过「先看长度」并阻塞或无限增长——
///    非普通文件直接拒绝；
/// 3. `fs::read` 会把整个文件一次性分配——有界读取把它压到上限 + 1 字节。
pub fn read_file_capped(
    path: &Path,
    max_bytes: u64,
    what: &str,
) -> Result<Vec<u8>, ContainerError> {
    use std::io::Read as _;
    // 先按路径看类型：Windows 上 `File::open(目录)` 直接报「拒绝访问」，
    // 拿不到句柄 metadata，必须先在这里把「不是普通文件」识别出来。
    let initial = std::fs::metadata(path)?;
    if !initial.file_type().is_file() {
        return Err(ContainerError::Format(format!(
            "{what}不是普通文件（可能是目录/管道/设备），已拒绝读取：{}",
            path.display()
        )));
    }
    let file = std::fs::File::open(path)?;
    // 打开后再用**句柄**的 metadata 复核一次（防 metadata→open 之间被替换），
    // 之后的长度判定与有界读取都以句柄为准。
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(ContainerError::Format(format!(
            "{what}不是普通文件（可能是目录/管道/设备），已拒绝读取：{}",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(ContainerError::Format(format!(
            "{what}文件异常大（{} 字节，上限 {} 字节），疑似损坏或伪造，已拒绝读取：{}",
            meta.len(),
            max_bytes,
            path.display()
        )));
    }
    let mut out = Vec::with_capacity(meta.len() as usize + 1);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut out)?;
    if out.len() as u64 > max_bytes {
        return Err(ContainerError::Format(format!(
            "{what}文件异常大（读取超过上限 {} 字节，文件可能在检查后被追加），\
             疑似损坏或伪造，已拒绝读取：{}",
            max_bytes,
            path.display()
        )));
    }
    Ok(out)
}

/// 密钥区魔数：标记"这个包内嵌了 K_manifest"。
pub const KEY_MAGIC: &[u8; 8] = b"EXAMKEY1";

/// 密钥区长度：魔数 8 字节 + 混淆后的 32 字节密钥。
pub const KEY_AREA_LEN: usize = 8 + 32;

/// 密钥混淆掩码。
///
/// **这不是密码学保护**：它只让 `strings`/`grep` 搜不到 64 位 hex 形式的
/// K_manifest，让"随手看一眼"不能得手。有逆向能力的人仍可还原。
///
/// 安全性上与"编译期嵌入 binary"完全等价——两者都在同一个 exe 文件里，
/// 拿到文件的人都能取出密钥。真正的防线是：即使拿到 K_manifest，
/// 也只能读到场次时间与人数；有合法学号的学生可解密本场题干（答案/judge 已剥离），但**不能读其他场次或标准答案**（题库用每场独立
/// session_secret 加密，且需要知道合法学号并付出一次 Argon2id）。
const KEY_MASK: [u8; 32] = [
    0x3d, 0x9a, 0x57, 0xc1, 0x8e, 0x24, 0xfb, 0x60, 0xa5, 0x13, 0xd8, 0x4c, 0x72, 0xbe, 0x09, 0xe6,
    0x51, 0xcf, 0x2a, 0x87, 0x6d, 0xf0, 0x38, 0x94, 0x1b, 0xa2, 0x7e, 0xd5, 0x43, 0xbc, 0x68, 0x0f,
];

/// 把 K_manifest 打包成密钥区字节（魔数 + 掩码后的密钥）。
pub fn make_key_area(k_manifest: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(KEY_AREA_LEN);
    out.extend_from_slice(KEY_MAGIC);
    for i in 0..32 {
        out.push(k_manifest[i] ^ KEY_MASK[i]);
    }
    out
}

/// 从密钥区还原 K_manifest。密钥区格式不对时返回 `None`（视为未内嵌）。
pub fn read_key_area(area: &[u8]) -> Option<[u8; 32]> {
    if area.len() != KEY_AREA_LEN || &area[..8] != KEY_MAGIC {
        return None;
    }
    let mut k = [0u8; 32];
    for i in 0..32 {
        k[i] = area[8 + i] ^ KEY_MASK[i];
    }
    Some(k)
}

/// 容器错误。
#[derive(Debug, thiserror::Error)]
pub enum ContainerError {
    #[error("加密错误: {0}")]
    Crypto(#[from] CryptoError),
    #[error("格式错误: {0}")]
    Format(String),
    #[error("序列化错误: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
}

/// 单个学生的信封：标签 + 密文。**不含学号明文**。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Envelope {
    /// `blake3(入场密钥)[..8]`，用于 O(1) 定位。
    #[serde(with = "tag_serde")]
    pub tag: [u8; TAG_LEN],
    /// base64( AEAD(入场密钥, student_id ‖ session_secret ‖ exams) )
    pub blob: String,
}

impl Envelope {
    /// 尝试用给定的入场密钥打开信封。
    fn open(&self, entry_key: &[u8; 32]) -> Result<Option<EntryPayload>, ContainerError> {
        if crypto::envelope_tag(entry_key) != self.tag {
            return Ok(None);
        }
        let blob = base64_decode(&self.blob)
            .map_err(|e| ContainerError::Format(format!("信封 base64 损坏: {e}")))?;
        let plain = crypto::decrypt(entry_key, &blob, b"envelope-v2")?;
        let payload: EntryPayload = serde_json::from_slice(&plain)?;
        Ok(Some(payload))
    }
}

/// 信封内层明文：该生自己的学号、场次密钥、场次考试配置。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct EntryPayload {
    student_id: u64,
    /// 本场会话密钥（hex）。用它派生题库解密密钥。
    session_secret: String,
    exams: Vec<crate::model::SessionExam>,
    /// 新“按大题”模式；旧信封没有该字段，serde 默认空。
    #[serde(default)]
    sections: Vec<crate::model::Section>,
}

/// 场次的 header 部分。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionHeader {
    pub session_id: u32,
    pub start: String,
    pub end: String,
    /// 本场题库密文在 blob_area 内的偏移与长度。
    pub data_off: u32,
    pub data_len: u32,
    /// 每生一个信封，顺序无关、不含身份信息。
    pub envelopes: Vec<Envelope>,
}

/// (session_id, student_id) -> 6 位 PIN
pub type PinMap = std::collections::HashMap<(u32, u64), String>;

/// header 明文结构（加密前）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Header {
    pub version: u32,
    pub salt: String,
    pub kdf: KdfParams,
    pub sessions: Vec<SessionHeader>,
    #[serde(default)]
    pub student_review: crate::model::StudentReviewPolicy,
    /// 每生 PIN 表（用 master 派生的密钥加密）。学生端没有 master，
    /// 因此即使提取了 K_manifest 也读不到 PIN；教师校验时用 master 解。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins_ct: Option<String>,
    /// 签名时间令牌配置（阶段 4.2；旧包默认 off）。
    #[serde(default)]
    pub time: crate::model::TimeConfig,
    /// 学生端是否启用「窗口捕获排除」（防截屏/录屏）。
    ///
    /// `serde(default)` 在本结构里是**必需的**：v1.11 之前的包没有这个字段，
    /// 解析时按 true 处理——安全选项默认开，不能因为升级客户端就把老包的保护关掉。
    #[serde(default = "crate::model::default_true")]
    pub capture_guard: bool,
}

/// 题库元信息（解锁后可见）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BankIndex {
    pub exam_id: String,
    pub title: String,
    pub total: usize,
    pub pick: u32,
}

/// data 段明文结构（解密后）：剥离答案的题库 + 元信息。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PayloadData {
    pub banks: Vec<crate::model::ExamBank>,
    /// exam_id -> 实际抽题数（清单设置的权威值）
    #[serde(default)]
    pub picks: BTreeMap<String, u32>,
    /// 题库元信息，解锁前不可见。
    #[serde(default)]
    pub bank_index: Vec<BankIndex>,
    /// exam_id -> 平均难度区间（1..255），仅场次设置了才有。
    #[serde(default)]
    pub ranges: BTreeMap<String, (u8, u8)>,
}

impl PayloadData {
    /// 按 exam_id 取实际抽题数，缺失时回退。
    pub fn pick_for(&self, exam_id: &str, fallback: u32) -> u32 {
        self.picks.get(exam_id).copied().unwrap_or(fallback)
    }

    /// 按 exam_id 取平均难度区间；未设置返回 None。
    pub fn range_for(&self, exam_id: &str) -> Option<(u8, u8)> {
        self.ranges.get(exam_id).copied()
    }
}

/// 解锁后的场次信息。
#[derive(Debug, Clone)]
pub struct UnlockedSession {
    pub session_id: u32,
    pub start: String,
    pub end: String,
    pub exams: Vec<crate::model::SessionExam>,
    pub sections: Vec<crate::model::Section>,
    /// 本场题库密文（已切好片）。
    pub data_ct: Vec<u8>,
    /// 本场会话密钥。
    pub session_secret: Zeroizing<[u8; 32]>,
}

/// 打包：把题库与场次封装成 payload 字节串。
/// 构建 payload。
///
/// `embed_k_manifest = true` 时把 K_manifest 写进密钥区，
/// 学生端**双击即可解锁**，无需任何参数，也无需教师重新编译 client。
/// 这是默认路径：否则教师必须装 Rust 工具链才能产出可用的包。
pub fn build_payload(
    master: &[u8; 32],
    banks: &[crate::model::ExamBank],
    sessions: &[Session],
    salt: &[u8],
    kdf: KdfParams,
    embed_k_manifest: bool,
) -> Result<Vec<u8>, ContainerError> {
    build_payload_with_pins(master, banks, sessions, salt, kdf, embed_k_manifest, None)
}

/// 带每生 PIN 的构建入口。`pins` 的键是 `(session_id, student_id)`；
/// 为 `None` 时保持旧的"只凭学号解锁"行为。
pub fn build_payload_with_pins(
    master: &[u8; 32],
    banks: &[crate::model::ExamBank],
    sessions: &[Session],
    salt: &[u8],
    kdf: KdfParams,
    embed_k_manifest: bool,
    pins: Option<&PinMap>,
) -> Result<Vec<u8>, ContainerError> {
    build_payload_with_options(
        master,
        banks,
        sessions,
        salt,
        kdf,
        embed_k_manifest,
        pins,
        None,
        crate::model::StudentReviewPolicy::None,
        true,
    )
}

/// 同一场次引用多个题库时，题目 ID 必须全局唯一：答题卡/网页按 qid 存答案。
///
/// **按 bank（exam_id）去重后每个库只扫一次**。v1.13.4 起文档明确支持
/// 「同一题库拆成多个大题」（`generate_paper_sections` / `generate_paper_parts`
/// 用跨 section 的 `used` 集合保证同场不重复抽同一题）。旧实现按「每个引用都遍历
/// 整库题目」查重，同一 bank 被两个 section 引用时第二次必然每个 qid 都"重复"，
/// 把合法配置误判成错误（P1-7：Python 校验放行、真 builder 拒绝）。
///
/// 两类错误必须分开报，教师才知道该改哪里：
/// - **同一题库内部**两道题用同一个 id：改题库题号；
/// - **不同题库之间** id 撞车：改其中一份题库的题号。
fn validate_session_item_ids(
    banks: &[ExamBank],
    sessions: &[Session],
) -> Result<(), ContainerError> {
    for session in sessions {
        // qid → 题号来自哪个题库的 exam_id。
        let mut seen: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        // 同一题库可能被 exams 与多个 sections 反复引用，只扫一遍（合法用法）。
        let mut scanned: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let files = session
            .exams
            .iter()
            .map(|e| e.file.as_str())
            .chain(session.sections.iter().map(|sec| sec.file.as_str()));
        for file in files {
            let Some(bank) = match_bank(file, banks) else {
                continue;
            };
            if !scanned.insert(bank.exam_id.as_str()) {
                continue;
            }
            for question in &bank.questions {
                if let Some(previous_bank) =
                    seen.insert(question.id.as_str(), bank.exam_id.as_str())
                {
                    let message = if previous_bank == bank.exam_id {
                        format!(
                            "场次 {} 的题库 {} 内部存在重复题目 ID：{}（同一题库里两道题用了同一个 id，答题卡会互相覆盖；请改题号后重新打包）",
                            session.session_id, bank.exam_id, question.id
                        )
                    } else {
                        format!(
                            "场次 {} 引用的题库 {} 与 {} 存在重复题目 ID：{}（不同题库使用了同一个 id，答题卡会互相覆盖；请改其中一份题库的题号）",
                            session.session_id, previous_bank, bank.exam_id, question.id
                        )
                    };
                    return Err(ContainerError::Format(message));
                }
            }
        }
    }
    Ok(())
}

/// 带时间令牌配置的构建入口（builder 使用）。
#[allow(clippy::too_many_arguments)]
pub fn build_payload_with_options(
    master: &[u8; 32],
    banks: &[crate::model::ExamBank],
    sessions: &[Session],
    salt: &[u8],
    kdf: KdfParams,
    embed_k_manifest: bool,
    pins: Option<&PinMap>,
    time: Option<&crate::model::TimeConfig>,
    student_review: crate::model::StudentReviewPolicy,
    capture_guard: bool,
) -> Result<Vec<u8>, ContainerError> {
    // 0. 题库内容校验。
    //
    // `exam-builder` 会在调用这里之前先跑一遍 `bank.validate()`，但 **common 是公开 API**：
    // 第三方脚本、将来新增的打包入口、以及绕过 CLI 的老工具都会走到这里。不校验的后果很具体：
    // 重复题号会让网页端按 `qid` 存答案时互相覆盖（`BTreeMap<String, String>`），教师端
    // 判分也会用另一道题的标准答案去判——系统性错判，而且看不出来。
    // 这里只做「构建期一次」的检查，成本可忽略。
    //
    // 注意这是**对外行为变化**：绕过 CLI 的第三方/旧工具以前「什么都能打包」，现在
    // 会直接报错。这是意图（宁可打包失败，也不要发出会错判的卷），调用方应先处理
    // `ExamBank::validate` 的错误。
    for bank in banks {
        bank.validate().map_err(|e| {
            ContainerError::Format(format!("题库校验失败（exam_id={}）：{e}", bank.exam_id))
        })?;
    }

    // 1. 剥离答案与判分材料。
    //
    // 管理端写临时题库时已经剥过一次（纵深防御的第一层）；这里是第二层：
    // 即使有人绕过管理端直接用 CLI 打包，答案也进不了包。
    // `judge` 里含完整 main() 与预期输出，泄漏后果与答案相同。
    let mut clean_banks = banks.to_vec();
    for bank in &mut clean_banks {
        for q in &mut bank.questions {
            q.answer = None;
            q.judge = None;
        }
    }
    validate_session_item_ids(&clean_banks, sessions)?;

    // 2. 清单自身校验（时间窗、重复学号、场次编号）。
    //    用静默版：builder 层已校验并打印过警告，这里重复打印会让管理员困惑。
    validate_sessions_silent(sessions)?;

    // 3. 逐场生成：会话密钥 → 题库密文 → 每生信封。
    let mut blob_area: Vec<u8> = Vec::new();
    let mut session_headers = Vec::with_capacity(sessions.len());

    for s in sessions {
        let session_secret = crypto::random_key();
        let bank_key = crypto::hkdf_derive(&session_secret, salt, "bank");

        // 本场的抽题数：**必须按场次独立解析**。
        // 早期实现用全局 exam_id→pick 映射并取 max，导致场次 1 设 2 题
        // 会被场次 2 的 5 题污染（实测：清单要求 2 题，实际抽了 5 题）。
        let picks = resolve_session_picks(&clean_banks, s)?;
        let mut ranges: BTreeMap<String, (u8, u8)> = BTreeMap::new();
        for e in &s.exams {
            if e.difficulty_min.is_some() != e.difficulty_max.is_some() {
                return Err(ContainerError::Format(format!(
                    "场次 {} 的题库 {} 平均难度必须同时设置最小值和最大值",
                    s.session_id, e.file
                )));
            }
            if let (Some(lo), Some(hi)) = (e.difficulty_min, e.difficulty_max) {
                let bank = match_bank(&e.file, &clean_banks).ok_or_else(|| {
                    ContainerError::Format(format!(
                        "场次 {} 引用的题库 {} 匹配不到（请检查清单的 file 与题库 exam_id）",
                        s.session_id, e.file
                    ))
                })?;
                if lo > hi {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的题库 {} 平均难度区间 {lo}–{hi} 不合法（最小值大于最大值）",
                        s.session_id, bank.exam_id
                    )));
                }
                let missing = bank
                    .questions
                    .iter()
                    .filter(|q| q.difficulty.is_none_or(|d| d == 0))
                    .count();
                if missing > 0 {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的题库 {} 有 {missing} 道题未标注难度（1–255），无法按平均难度抽题",
                        s.session_id, bank.exam_id
                    )));
                }
                let k = picks.get(&bank.exam_id).copied().unwrap_or(bank.pick) as usize;
                let mut ds: Vec<u16> = bank
                    .questions
                    .iter()
                    .map(|q| q.difficulty.unwrap() as u16)
                    .collect();
                ds.sort_unstable();
                if k == 0 || k > ds.len() {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的题库 {} 抽题数 {k} 超出题量 {}",
                        s.session_id,
                        bank.exam_id,
                        ds.len()
                    )));
                }
                let min_mean = ds[..k].iter().map(|&d| d as f32).sum::<f32>() / k as f32;
                let max_mean = ds[ds.len() - k..].iter().map(|&d| d as f32).sum::<f32>() / k as f32;
                let diffs_u8: Vec<u8> = ds.iter().map(|&d| d as u8).collect();
                if !crate::picker::feasible_average(&diffs_u8, k, lo, hi) {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的题库 {} 抽 {k} 题的可达平均难度为 {min_mean:.2}–{max_mean:.2}，无法满足设置的 {lo}–{hi}",
                        s.session_id, bank.exam_id
                    )));
                }
                ranges.insert(bank.exam_id.clone(), (lo, hi));
            }
        }

        // 本场引用的题库（按清单顺序）
        let mut session_banks = Vec::new();
        let mut session_index = Vec::new();
        for e in &s.exams {
            let bank = match_bank(&e.file, &clean_banks).ok_or_else(|| {
                ContainerError::Format(format!(
                    "场次 {} 引用的题库 {} 匹配不到（请检查清单的 file 与题库 exam_id）",
                    s.session_id, e.file
                ))
            })?;
            let pick = picks.get(&bank.exam_id).copied().unwrap_or(bank.pick);
            if pick as usize > bank.questions.len() {
                return Err(ContainerError::Format(format!(
                    "场次 {} 的题库 {} 要求抽 {pick} 题，但只有 {} 题",
                    s.session_id,
                    bank.exam_id,
                    bank.questions.len()
                )));
            }
            session_banks.push(bank.clone());
            session_index.push(BankIndex {
                exam_id: bank.exam_id.clone(),
                title: bank.title.clone(),
                total: bank.questions.len(),
                pick,
            });
        }
        let mut section_need: std::collections::HashMap<(String, u8), u32> =
            std::collections::HashMap::new();
        let mut bank_need: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();
        for sec in &s.sections {
            let bank = match_bank(&sec.file, &clean_banks).ok_or_else(|| {
                ContainerError::Format(format!(
                    "场次 {} 的大题 {} 引用的题库 {} 匹配不到",
                    s.session_id, sec.title, sec.file
                ))
            })?;
            for part in sec.effective_parts() {
                let available = bank
                    .questions
                    .iter()
                    .filter(|q| q.difficulty == Some(part.difficulty))
                    .count();
                let key = (bank.exam_id.clone(), part.difficulty);
                let need = section_need.entry(key).or_insert(0);
                *need += part.count;
                let bank_total = bank_need.entry(bank.exam_id.clone()).or_insert(0);
                *bank_total += part.count;
                if *need as usize > available {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的题库 {} 难度 {} 多个部分共需 {} 题，只有 {} 题",
                        s.session_id, bank.exam_id, part.difficulty, need, available
                    )));
                }
                if *bank_total as usize > bank.questions.len() {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的题库 {} 多个部分共需 {} 题，题库只有 {} 题",
                        s.session_id,
                        bank.exam_id,
                        bank_total,
                        bank.questions.len()
                    )));
                }
            }
            if !session_banks.iter().any(|b| b.exam_id == bank.exam_id) {
                session_banks.push(bank.clone());
                session_index.push(BankIndex {
                    exam_id: bank.exam_id.clone(),
                    title: bank.title.clone(),
                    total: bank.questions.len(),
                    pick: bank.pick,
                });
            }
        }

        let data = PayloadData {
            banks: session_banks,
            picks,
            bank_index: session_index,
            ranges,
        };
        let data_plain = serde_json::to_vec(&data)?;
        let data_ct = crypto::encrypt(&bank_key, &data_plain, b"session-data")?;

        let data_off = u32::try_from(blob_area.len())
            .map_err(|_| ContainerError::Format("题库数据区超过 4 GiB，超出容器格式上限".into()))?;
        let data_len = u32::try_from(data_ct.len())
            .map_err(|_| ContainerError::Format(format!("场次 {} 的题库密文过大", s.session_id)))?;
        blob_area.extend_from_slice(&data_ct);

        // 每生一个信封。
        //
        // **并行生成**：每生一次 Argon2id(64MiB, t=3) 约 91ms，
        // 1000 人串行要 91 秒（实测）。每个信封完全独立：
        // 输入只有 (sid, session_id, salt, kdf, session_secret)，
        // session_secret 在循环外生成且只读，Argon2id 无全局状态，
        // 因此并行化没有数据竞争风险。
        let envelopes: Vec<Envelope> = s
            .students
            .par_iter()
            .map(|&sid| -> Result<Envelope, ContainerError> {
                let pin = pins
                    .and_then(|m| m.get(&(s.session_id, sid)))
                    .map(String::as_str);
                let entry_key = crypto::session_entry_key(sid, s.session_id, salt, kdf, pin)?;
                let inner = EntryPayload {
                    student_id: sid,
                    session_secret: hex::encode(*session_secret),
                    exams: s.exams.clone(),
                    sections: s.sections.clone(),
                };
                let inner_plain = serde_json::to_vec(&inner)?;
                let blob = crypto::encrypt(&entry_key, &inner_plain, b"envelope-v2")?;
                Ok(Envelope {
                    tag: crypto::envelope_tag(&entry_key),
                    blob: base64_encode(&blob),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        session_headers.push(SessionHeader {
            session_id: s.session_id,
            start: s.start.clone(),
            end: s.end.clone(),
            data_off,
            data_len,
            envelopes,
        });
    }

    // 4. header 加密。K_manifest 用空 salt 派生（header 里才带真实 salt）。
    let k_manifest = manifest_key(master);
    let pins_ct = match pins {
        Some(map) => {
            let mut plain = std::collections::BTreeMap::new();
            for ((sid, stu), pin) in map {
                plain.insert(format!("{sid}:{stu}"), pin.clone());
            }
            let key = crypto::hkdf_derive(master, salt, "student-pins");
            let ct = crypto::encrypt(&key, &serde_json::to_vec(&plain)?, b"student-pins")?;
            Some(base64_encode(&ct))
        }
        None => None,
    };
    // 普通包继续写 v4，避免无谓地把旧学生端全部挡在门外。
    // 时间令牌需要 v5，大题需要 v6；旧客户端看到高版本会明确报错。
    let has_sections = sessions.iter().any(|s| !s.sections.is_empty());
    let has_parts = sessions
        .iter()
        .any(|s| s.sections.iter().any(|sec| !sec.parts.is_empty()));
    // 含代码题时升到 v8，旧客户端会明确拒绝而不是“题目空白”。
    let has_code = clean_banks
        .iter()
        .any(|b| b.questions.iter().any(|q| q.qtype == "code"));
    let version = if has_code {
        VERSION
    } else if has_parts {
        LEGACY_HIGH_VERSION
    } else if has_sections {
        6
    } else if time.is_some_and(|t| t.mode != "off") {
        5
    } else {
        4
    };
    let header = Header {
        version,
        salt: hex::encode(salt),
        kdf,
        sessions: session_headers,
        pins_ct,
        time: time.cloned().unwrap_or_default(),
        student_review,
        capture_guard,
    };
    let header_plain = serde_json::to_vec(&header)?;
    let header_ct = crypto::encrypt(&k_manifest, &header_plain, b"header-v3")?;

    // 5. 组装 payload。
    //    布局：MAGIC | version | header_len | header_ct | key_len | key_area | blob_area
    //    key_len = 0 表示未内嵌密钥（学生需自行提供 master）。
    let key_area: Vec<u8> = if embed_k_manifest {
        make_key_area(&k_manifest)
    } else {
        Vec::new()
    };
    let mut out = Vec::with_capacity(20 + header_ct.len() + key_area.len() + blob_area.len());
    // 长度字段是 u32：显式检查而不是 `as u32` 静默截断。
    // 截断会让偏移/长度错位，产出一个"能造出来但解不开"的包。
    let header_len = u32::try_from(header_ct.len()).map_err(|_| {
        ContainerError::Format(format!(
            "header 过大（{} 字节），超出格式上限",
            header_ct.len()
        ))
    })?;
    let key_len = u32::try_from(key_area.len())
        .map_err(|_| ContainerError::Format(format!("密钥区过大（{} 字节）", key_area.len())))?;
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&header_len.to_le_bytes());
    out.extend_from_slice(&header_ct);
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&key_area);
    out.extend_from_slice(&blob_area);
    Ok(out)
}

/// 解析**单个场次**内每个题库的实际抽题数。
///
/// 为什么必须按场次隔离：`picks` 会随本场题库一起加密进该场的 data 段，
/// 客户端抽题时读的就是这一份。早期实现用全局 `exam_id → pick` 映射并取
/// `max()`，导致场次 1 设 2 题被场次 2 的 5 题覆盖（实测：清单要求 2 题，
/// 实际抽出 5 题）。`validate_sessions` 已保证同一场次内不重复引用题库，
/// 因此这里 `insert` 不会互相覆盖。
fn resolve_session_picks(
    banks: &[crate::model::ExamBank],
    session: &Session,
) -> Result<BTreeMap<String, u32>, ContainerError> {
    if session.students.is_empty() {
        return Err(ContainerError::Format(format!(
            "场次 {} 的学号名单为空",
            session.session_id
        )));
    }
    let mut picks: BTreeMap<String, u32> = BTreeMap::new();
    for e in &session.exams {
        let bank = match_bank(&e.file, banks).ok_or_else(|| {
            ContainerError::Format(format!(
                "场次 {} 引用的题库 {} 匹配不到",
                session.session_id, e.file
            ))
        })?;
        let effective = e.pick.unwrap_or(bank.pick);
        if effective as usize > bank.questions.len() {
            return Err(ContainerError::Format(format!(
                "场次 {} 的题库 {} 要求抽 {effective} 题，但只有 {} 题",
                session.session_id,
                bank.exam_id,
                bank.questions.len()
            )));
        }
        picks.insert(bank.exam_id.clone(), effective);
    }
    Ok(picks)
}

/// 解析一个场次的起止时间；失败时给出**能直接给老师看**的中文错误。
///
/// 为什么需要它：`parse_rfc3339` 为了兼容旧包，会把「没有时区偏移」的时间当成 UTC
/// （`AGENTS.md` 的不变量是「时间必须带显式时区」）。包内 header 的时间是可被重加密的
/// （风险记录 R-04），网页服务端 / 客户端从包里读时间窗时必须按同一口径严格解析，
/// 并且把**场次号**写进报错——否则老师看到「时间格式错误」根本不知道说的是哪一场。
///
/// 返回 `(start, end)`（Unix 秒）；时区缺失、格式非法、或结束不晚于开始都返回 `Err`。
/// 解析场次时间窗（**严格**：必须显式时区偏移，且结束必须晚于开始）。
///
/// 构建期看到的是 `model::Session`，运行期看到的是 `container::SessionHeader`，
/// 两者只有字符串；共用这一个入口，避免「构建期严、运行期松」——
/// 无偏移时间会被当成 UTC，UTC+8 的考场整体偏 8 小时且不报错。
pub fn parse_session_window(session_id: u32, start: &str, end: &str) -> Result<(u64, u64), String> {
    // 用 `parse_rfc3339_strict_checked` 而不是返回 `Option` 的严格版：
    // 运行期错误要能区分「缺时区」「偏移非法」「格式非法」，老师/学生才知道下一步。
    let s = crate::timegate::parse_rfc3339_strict_checked(start)
        .map_err(|e| format!("场次 #{session_id} 的开始时间无效：{e}；实际 {start:?}"))?;
    let e = crate::timegate::parse_rfc3339_strict_checked(end)
        .map_err(|e| format!("场次 #{session_id} 的结束时间无效：{e}；实际 {end:?}"))?;
    if e <= s {
        return Err(format!(
            "场次 #{session_id} 的结束时间必须晚于开始时间（实际 {start:?} .. {end:?}）"
        ));
    }
    Ok((s, e))
}

/// `model::Session` 版本的便利入口（构建期校验用）。
pub fn session_times(session: &Session) -> Result<(u64, u64), String> {
    parse_session_window(session.session_id, &session.start, &session.end)
}

/// 构建期校验：这些错误必须在打包时炸，绝不能留到考场。
///
/// 与 `resolve_session_picks` 分开：这里的检查与题库无关，只依赖清单自身。
pub fn validate_sessions(sessions: &[Session]) -> Result<(), ContainerError> {
    validate_sessions_impl(sessions, true)
}

/// 同 [`validate_sessions`]，但可选是否打印警告。
///
/// `build_payload` 内部调用时传 `false`——因为 builder 层已经调用过一次
/// 并打印过警告了，重复打印会让管理员困惑。
pub fn validate_sessions_silent(sessions: &[Session]) -> Result<(), ContainerError> {
    validate_sessions_impl(sessions, false)
}

/// 时间字符串是否带显式时区（`Z` 或 `±HH:MM` / `±HHMM`）。
///
/// 不带偏移的时间两端都会当成 **UTC**：教师按北京时间手写就会静默偏移 8 小时，
/// 而且解析不报错——比直接报错更难查，所以在校验阶段就拦掉。
fn has_explicit_offset(s: &str) -> bool {
    let t = s.trim();
    if t.ends_with('Z') || t.ends_with('z') {
        return true;
    }
    let b = t.as_bytes();
    // ±HH:MM（末尾 6 字节）
    if b.len() >= 6 {
        let at = b.len() - 6;
        if (b[at] == b'+' || b[at] == b'-')
            && b[at + 1].is_ascii_digit()
            && b[at + 2].is_ascii_digit()
            && b[at + 3] == b':'
            && b[at + 4].is_ascii_digit()
            && b[at + 5].is_ascii_digit()
        {
            return true;
        }
    }
    // ±HHMM（末尾 5 字节，无冒号）
    if b.len() >= 5 {
        let at = b.len() - 5;
        return (b[at] == b'+' || b[at] == b'-')
            && b[at + 1].is_ascii_digit()
            && b[at + 2].is_ascii_digit()
            && b[at + 3].is_ascii_digit()
            && b[at + 4].is_ascii_digit();
    }
    false
}

fn validate_sessions_impl(sessions: &[Session], emit_warnings: bool) -> Result<(), ContainerError> {
    if sessions.is_empty() {
        return Err(ContainerError::Format("清单里没有任何场次".into()));
    }
    let mut seen_ids = std::collections::HashSet::new();
    for s in sessions {
        if !seen_ids.insert(s.session_id) {
            return Err(ContainerError::Format(format!(
                "场次编号 {} 重复",
                s.session_id
            )));
        }
        // 时间窗倒挂：学生永远解不开，属于"考场才炸"的错误。
        match (
            crate::timegate::parse_rfc3339(&s.start),
            crate::timegate::parse_rfc3339(&s.end),
        ) {
            (Some(a), Some(b)) => {
                for v in [&s.start, &s.end] {
                    if !has_explicit_offset(v) {
                        return Err(ContainerError::Format(format!(
                            "场次 {} 的时间必须带时区偏移（如 2026-10-23T11:00:00+08:00），\
                             当前 {v:?}；不带偏移会被当作 UTC，导致时间整体偏移",
                            s.session_id
                        )));
                    }
                }
                if a >= b {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的开始时间必须早于结束时间（{} >= {}）",
                        s.session_id, s.start, s.end
                    )));
                }
            }
            _ => {
                return Err(ContainerError::Format(format!(
                    "场次 {} 的时间无法解析为 RFC3339：start={:?} end={:?}",
                    s.session_id, s.start, s.end
                )));
            }
        }
        // 学号校验：必须是正整数。
        //
        // 上限**不设 INT_MAX**——真实学号常为 12 位（如 202312345678），
        // 早已超出 i32。内部用 u64，足以容纳任何真实学号。
        let mut seen_students = std::collections::HashSet::new();
        for &sid in &s.students {
            if sid == 0 {
                return Err(ContainerError::Format(format!(
                    "场次 {} 的学号为 0（学号必须是正整数）",
                    s.session_id
                )));
            }
            if !seen_students.insert(sid) {
                return Err(ContainerError::Format(format!(
                    "场次 {} 的学号 {} 重复出现",
                    s.session_id, sid
                )));
            }
        }
        // 同一场次不得重复引用同一题库：否则试卷里会出现两个同名科目，
        // 且抽题数按 max 取值，学生看到的是一份重复的卷子。
        let mut seen_exams = std::collections::HashSet::new();
        for e in &s.exams {
            let key = resolve_exam_key(&e.file);
            if !seen_exams.insert(key.clone()) {
                return Err(ContainerError::Format(format!(
                    "场次 {} 重复引用题库 {}（同一场次只能考一次）",
                    s.session_id, e.file
                )));
            }
        }
        if s.sections.is_empty() {
            if s.exams.is_empty() {
                return Err(ContainerError::Format(format!(
                    "场次 {} 没有任何考试科目",
                    s.session_id
                )));
            }
        } else {
            let mut seen_sections = std::collections::HashSet::new();
            let mut seen_titles = std::collections::HashSet::new();
            for sec in &s.sections {
                if sec.section_id.trim().is_empty()
                    || sec.title.trim().is_empty()
                    || sec.file.trim().is_empty()
                {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的大题编号/标题不能为空",
                        s.session_id
                    )));
                }
                if !seen_sections.insert(sec.section_id.clone()) {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的大题编号 {} 重复",
                        s.session_id, sec.section_id
                    )));
                }
                if !seen_titles.insert(sec.title.clone()) {
                    return Err(ContainerError::Format(format!(
                        "场次 {} 的大题标题 {} 重复",
                        s.session_id, sec.title
                    )));
                }
                if sec.parts.is_empty() {
                    if sec.count == 0 || !(1..=255).contains(&sec.difficulty) {
                        return Err(ContainerError::Format(format!(
                            "场次 {} 的大题 {} 题数/难度非法",
                            s.session_id, sec.title
                        )));
                    }
                } else {
                    let mut seen_parts = std::collections::HashSet::new();
                    let mut seen_part_titles = std::collections::HashSet::new();
                    for part in &sec.parts {
                        if part.part_id.trim().is_empty() || part.title.trim().is_empty() {
                            return Err(ContainerError::Format(format!(
                                "场次 {} 的大题 {} 有部分缺少编号/标题",
                                s.session_id, sec.title
                            )));
                        }
                        if !seen_parts.insert(part.part_id.clone()) {
                            return Err(ContainerError::Format(format!(
                                "场次 {} 的大题 {} 部分编号 {} 重复",
                                s.session_id, sec.title, part.part_id
                            )));
                        }
                        if !seen_part_titles.insert(part.title.clone()) {
                            return Err(ContainerError::Format(format!(
                                "场次 {} 的大题 {} 部分标题 {} 重复",
                                s.session_id, sec.title, part.title
                            )));
                        }
                        if part.count == 0 || !(1..=255).contains(&part.difficulty) {
                            return Err(ContainerError::Format(format!(
                                "场次 {} 的大题 {} 的部分 {} 题数/难度非法",
                                s.session_id, sec.title, part.title
                            )));
                        }
                    }
                }
            }
        }
    }

    // 时间窗重叠处理：
    //
    // - **同一学生**同时落在两个重叠场次里 → **报错**。客户端只能取
    //   session_id 最小的一场，学生既无法选择也不知道，这是配置歧义，
    //   不该让学生承担。
    // - 重叠但学生无交集 → 仅警告。这是合法用法（同一场次分两个班）。
    check_student_overlap(sessions)?;
    if emit_warnings {
        warn_overlapping_windows(sessions);
    }

    Ok(())
}

/// 检测"同一学生同时在两个重叠场次"的歧义配置。
fn check_student_overlap(sessions: &[Session]) -> Result<(), ContainerError> {
    for i in 0..sessions.len() {
        for j in (i + 1)..sessions.len() {
            let (a, b) = (&sessions[i], &sessions[j]);
            let (Some(a_start), Some(a_end)) = (
                crate::timegate::parse_rfc3339(&a.start),
                crate::timegate::parse_rfc3339(&a.end),
            ) else {
                continue;
            };
            let (Some(b_start), Some(b_end)) = (
                crate::timegate::parse_rfc3339(&b.start),
                crate::timegate::parse_rfc3339(&b.end),
            ) else {
                continue;
            };
            if !(a_start < b_end && b_start < a_end) {
                continue; // 时间窗不重叠
            }
            // 用 HashSet 把 O(m²) 的 `Vec::contains` 降到 O(m)。
            // 20 场次 × 500 学生时，原实现约 4750 万次比较（实测 ~100ms），
            // 改用 HashSet 后降到 190 万次比较。
            let b_set: std::collections::HashSet<u64> = b.students.iter().copied().collect();
            let common: Vec<u64> = a
                .students
                .iter()
                .filter(|s| b_set.contains(s))
                .copied()
                .collect();
            if !common.is_empty() {
                return Err(ContainerError::Format(format!(
                    "场次 {} 与 {} 时间窗重叠，且学生 {:?} 同时在两场。\n\
                     客户端无法判断该进哪一场。请调整时间窗，或把这些学生从其中一场移除。",
                    a.session_id, b.session_id, common
                )));
            }
        }
    }
    Ok(())
}

/// 检测并警告时间窗重叠的场次对。
fn warn_overlapping_windows(sessions: &[Session]) {
    for i in 0..sessions.len() {
        for j in (i + 1)..sessions.len() {
            let a = &sessions[i];
            let b = &sessions[j];
            let (Some(a_start), Some(a_end)) = (
                crate::timegate::parse_rfc3339(&a.start),
                crate::timegate::parse_rfc3339(&a.end),
            ) else {
                continue;
            };
            let (Some(b_start), Some(b_end)) = (
                crate::timegate::parse_rfc3339(&b.start),
                crate::timegate::parse_rfc3339(&b.end),
            ) else {
                continue;
            };
            // 两个闭区间相交：a_start < b_end && b_start < a_end
            if a_start < b_end && b_start < a_end {
                eprintln!(
                    "⚠ 警告：场次 {}（{} ~ {}）与场次 {}（{} ~ {}）时间窗重叠。\n\
                     学生若同时在这两场，客户端会取 session_id 较小的一场。",
                    a.session_id, a.start, a.end, b.session_id, b.start, b.end
                );
            }
        }
    }
}

// 时间解析统一到 `crate::timegate::parse_rfc3339`。
// 这里曾有一份逐字节相同的副本（含 days_from_civil），属于复制粘贴冗余，
// 已删除——两处实现若将来不同步会引发隐蔽 bug。

/// 由 master 派生 **header 加密密钥**（K_manifest）。
///
/// 这是 master 在容器格式中的**唯一用途**：题库与信封都用每场独立的
/// `session_secret` 加密，与 master 无关。
///
/// 因此"让学生端免输 master"只需嵌入这一个 32 字节密钥：
/// - 泄漏后果：攻击者可读场次时间与人数；有合法学号的学生可解本场题干（答案/judge 已剥离），不能读其他场次或标准答案；
/// - 对比现状：现在管理员要把 master 交给每个学生，危害大得多。
///
/// **K_manifest 的用途不止「加密 header」**（文档口径曾漏写，P3-8）：
/// 1. 本函数：header 的 AES-GCM 密钥（AAD `header-v3`）；
/// 2. `answer_sheet::answer_key`：答题卡密钥 IKM
///    （`HKDF(K_manifest, 试卷指纹, "ees-answer-sheet-v1")`）；
/// 3. 客户端 `submission_ledger`：提交账本的 IKM
///    （`HKDF(K_manifest, salt = "", "submitted-ledger-v1")`；
///    **学生/场次绑定在 AEAD 的 AAD `student||session`（12 字节）里**，
///    不在 HKDF 的 salt 里——文档曾误写成「学生+场次作 HKDF salt」，与实现不符）；
///    账本只含学生/场次/试卷指纹/交卷时间。
///
/// 账本与本机 `focus-*.jsonl` 都是**本机威慑**，不是强边界：拿到 `K_manifest`
/// 的人可以按上面同一派生规则解密/重封答题卡、或直接重置账本（R-02 已接受）。
///
/// 注意：salt 必须为空串。若用真实 salt 派生，客户端会陷入
/// "要 salt 才能解 header、要解 header 才能拿 salt"的死锁。
pub fn manifest_key(master: &[u8; 32]) -> [u8; 32] {
    *crypto::hkdf_derive(master, b"", "manifest")
}

/// 给 exe 追加 payload，生成自解压学生端。
pub fn append_payload_to_exe(stub_bytes: &[u8], payload: &[u8]) -> Result<Vec<u8>, ContainerError> {
    // stub 本身已经是打包过的学生端时，直接拒绝。
    //
    // 实测过的事故：把上一场生成的学生端 exe 当 --stub 再用一次，builder 不报错，
    // 新 payload 直接追加在后面 —— 旧 payload（含它自己的 K_manifest 密钥区、
    // 全部信封、题目密文）完整留在文件里。教师把成品当模板重打包，
    // 就会把上一场一起发出去，而界面上看不出任何异常。
    //
    // P3-9：不能只查文件尾部 8 字节。把旧包**最后 16 字节**（payload_len + EXAMTAIL）
    // 截掉后，尾部魔数就消失，但旧 payload 仍完整留在文件里——这种「被截断/搬运不完整」
    // 的旧包同样必须拒绝。`looks_already_packed` 会扫描全文件找结构自洽的 payload 头。
    if looks_already_packed(stub_bytes) {
        return Err(ContainerError::Format(
            "stub 本身已经是打包好的学生端（检测到已内嵌的 payload，文件尾部可能是 EXAMTAIL）。\n\
             请用未打包的 stub-template.exe 作为模板；\
             把已打包的 exe（包括末尾被截断的旧包）当模板会把上一场的数据一起打进新包。"
                .into(),
        ));
    }
    let mut out = stub_bytes.to_vec();
    out.extend_from_slice(payload);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(MAGIC_TAIL);
    Ok(out)
}

// ---------------------------------------------------------------- stub 模板检测（发布链门禁）

/// 学生端 stub（模板）的密钥状态。
///
/// 发布链（`make-release-zip` / `build_exe` / `verify-embed` / 发布预检）在选模板时
/// **必须拒绝 [`StubKeyState::Embedded`]**：那说明模板是拿真实 `K_manifest` 编译过的
/// 学生端，打进公开 Release 等于把该场的 header 加密密钥与答题卡 IKM 一起发出去；
/// 即便不是真实密钥，用它打出的包也会在学生机上报
/// 「编译期嵌入的 K_manifest 与包内嵌的不一致」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StubKeyState {
    /// 明确未内嵌密钥（`EXAMKEY:PLAIN` 标记）：可作发布模板。
    Plain,
    /// 内嵌了密钥（`EXAMKEY:EMBEDDED` 标记）：**不得**作发布模板。
    Embedded,
    /// 没有密钥状态标记：不是本项目 client 产物、版本过旧，或 AppImage（内容被压缩）。
    Unknown,
}

/// 在字节流里查找子串。
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// AppImage type-2 的魔数在 ELF e_ident 偏移 8 处：`AI\x02`。
///
/// AppImage 里的 client 二进制被 squashfs 压缩，标记扫描不可靠
/// （外层 runtime 里可能恰好有 `EXAMKEY:PLAIN` 字符串，也可能是旧 runtime 的残留），
/// 所以不能把 AppImage 当成可静态确认的模板。
fn is_appimage(bytes: &[u8]) -> bool {
    bytes.get(8..11) == Some(b"AI\x02".as_slice())
}

/// 只看字节：扫描学生端二进制里的密钥状态标记。
///
/// 标记约定来自 client `keys.rs::KEY_STATE_MARKER`：同一时刻只会出现
/// `EXAMKEY:PLAIN` 或 `EXAMKEY:EMBEDDED` 其中之一（那里用 `#[used] static` +
/// 常量折叠保证互斥，两个都出现是历史 bug）。AppImage 被 squashfs 压缩、
/// 标记不可见，返回 `Unknown` 而不是 `Plain`——不能把「读不到」当成「没有」。
pub fn stub_key_state(bytes: &[u8]) -> StubKeyState {
    // AppImage 的内容被压缩，标记扫描不可靠：一律 Unknown，由调用方按
    // 「这笔 AppImage 是不是本仓库构建流水线刚产出的」自行决定。
    if is_appimage(bytes) {
        return StubKeyState::Unknown;
    }
    let embedded = find_subslice(bytes, b"EXAMKEY:EMBEDDED").is_some();
    let plain = find_subslice(bytes, b"EXAMKEY:PLAIN").is_some();
    match (embedded, plain) {
        // 两个标记同时出现说明二进制状态自相矛盾（历史误判 bug），按更保守的 Embedded 处理：
        // 发布链会因此拒绝，宁可让维护者查清楚，也不发一个状态不明的模板。
        (true, _) => StubKeyState::Embedded,
        (false, true) => StubKeyState::Plain,
        (false, false) => StubKeyState::Unknown,
    }
}

/// stub 是否已经是打包好的学生端（**含尾部被截断的旧包**）。
///
/// 判定两步：
/// 1. 文件以 `EXAMTAIL` 结尾 —— 完整包；
/// 2. 否则在文件任意位置找「结构自洽的 payload 头」：`EXAMPKG3` + 受支持版本 +
///    合理的 header 长度 + 合法密钥区。被截断 16 字节的旧包 payload 仍完整，
///    因此会命中；普通 client 二进制里虽有 `EXAMPKG3` 字符串常量，但紧跟的字节
///    无法同时满足这些结构约束，不会误判（单测用典型 client 常量片段守护）。
pub fn looks_already_packed(bytes: &[u8]) -> bool {
    if bytes.len() >= MAGIC_TAIL.len() && bytes.ends_with(MAGIC_TAIL) {
        return true;
    }
    let mut search_from = 0usize;
    while let Some(rel) = find_subslice(&bytes[search_from..], MAGIC) {
        let at = search_from + rel;
        if plausible_payload_header(&bytes[at..]) {
            return true;
        }
        search_from = at + 1;
    }
    false
}

/// 结构扫描认的版本上界。
///
/// **故意高于当前 `VERSION`**（P3）：未来版本（例如 v9）的包被截掉尾部 16 字节后，
/// 尾部魔数与当前版本的结构扫描都不命中，会被当成普通 stub 继续打包，旧 payload
/// 就留在新 exe 中间（正是 P3-9 要防的泄漏）。判据只依赖 header/key 结构自洽，
/// 不应依赖「当前版本号」这个会随升级变化的常量。取 64：覆盖可预见版本，
/// 又足够小，随机字节碰巧通过的概率可忽略。
const MAX_PLAUSIBLE_VERSION: u32 = 64;

/// 判断 `rest`（从一处 `EXAMPKG3` 开始）是否像一个真实 payload 的头。
///
/// 不能只看魔数：client 二进制里就有 `EXAMPKG3`/`EXAMTAIL` 常量。
/// 真实 payload 的头部字段必须自洽：
/// - 版本在 `[MIN_SUPPORTED_VERSION, MAX_PLAUSIBLE_VERSION]`（含未来版本）；
/// - header 密文长度合理（AES-GCM 至少 28 字节，JSON header 实际远大于 32）；
/// - 密钥区长度只能是 0（未内嵌）或 `KEY_AREA_LEN`，内嵌时必须以 `EXAMKEY1` 开头；
/// - 整个「头部 + 密钥区」必须真的落在文件内。
fn plausible_payload_header(rest: &[u8]) -> bool {
    const MIN_HEADER_CT_LEN: usize = 32; // 少于 nonce(12)+tag(16) 不可能是 AEAD 密文
    if rest.len() < 20 {
        return false;
    }
    let version = u32::from_le_bytes(rest[8..12].try_into().expect("4 字节"));
    if !(MIN_SUPPORTED_VERSION..=MAX_PLAUSIBLE_VERSION).contains(&version) {
        return false;
    }
    let header_len = u32::from_le_bytes(rest[12..16].try_into().expect("4 字节")) as usize;
    if header_len < MIN_HEADER_CT_LEN {
        return false;
    }
    let key_off = 16 + header_len;
    // header 区必须落在文件内（留出 key_len 字段）。
    if rest.len() < key_off + 4 {
        return false;
    }
    let key_len =
        u32::from_le_bytes(rest[key_off..key_off + 4].try_into().expect("4 字节")) as usize;
    if key_len != 0 && key_len != KEY_AREA_LEN {
        return false;
    }
    // 头 + 密钥区必须完整落在文件内（截断在密钥区中间时不能继续切片/panic）。
    let Some(key_area_end) = key_off.checked_add(4 + key_len) else {
        return false;
    };
    if rest.len() <= key_area_end {
        return false;
    }
    if key_len != 0 && rest[key_off + 4..key_off + 4 + KEY_MAGIC.len()] != *KEY_MAGIC {
        return false;
    }
    // 头 + 密钥区之后至少要有一点数据区（真实包至少有一场的加密题库数据）。
    true
}

/// 把清单里的 `file` 归一成候选键（仅文件名去 `.json`）。
pub fn resolve_exam_key(file: &str) -> String {
    let base = file.rsplit('/').next().unwrap_or(file);
    let stem = base.strip_suffix(".json").unwrap_or(base);
    stem.replace(['/', '_'], "-")
}

/// 在题库列表里按清单的 `file` 找到对应题库。
///
/// 匹配优先级：精确 stem → 完整路径归一 → 下划线归一。
/// 都匹配不到返回 `None`，由调用方报错——**绝不静默回退**。
pub fn match_bank<'a>(
    file: &str,
    banks: &'a [crate::model::ExamBank],
) -> Option<&'a crate::model::ExamBank> {
    let base = file.rsplit('/').next().unwrap_or(file);
    let stem = base.strip_suffix(".json").unwrap_or(base);
    let full_key = file
        .strip_suffix(".json")
        .unwrap_or(file)
        .replace(['/', '_'], "-");

    banks
        .iter()
        .find(|b| b.exam_id == stem)
        .or_else(|| banks.iter().find(|b| b.exam_id == full_key))
        .or_else(|| banks.iter().find(|b| b.exam_id == stem.replace('_', "-")))
}

/// 从自解压 exe 字节中提取 payload。
///
/// 所有长度计算都做边界检查：损坏/截断的文件返回错误而不是 panic。
pub fn extract_payload(exe_bytes: &[u8]) -> Result<&[u8], ContainerError> {
    const FOOTER: usize = 16; // payload_len(8) + magic_tail(8)
    if exe_bytes.len() < FOOTER + MAGIC.len() {
        return Err(ContainerError::Format("文件过小".into()));
    }
    let tail = &exe_bytes[exe_bytes.len() - 8..];
    if tail != MAGIC_TAIL {
        return Err(ContainerError::Format("缺少尾部魔数，非自解压包".into()));
    }
    let len_bytes = &exe_bytes[exe_bytes.len() - 16..exe_bytes.len() - 8];
    let payload_len = u64::from_le_bytes(len_bytes.try_into().expect("8 字节切片")) as usize;

    let available = exe_bytes.len() - FOOTER;
    if payload_len > available {
        return Err(ContainerError::Format(format!(
            "payload 长度 {payload_len} 超出文件可用范围 {available}（文件损坏或被截断）"
        )));
    }
    let start = available - payload_len;
    if &exe_bytes[start..start + MAGIC.len()] != MAGIC {
        return Err(ContainerError::Format("payload 魔数不匹配".into()));
    }
    Ok(&exe_bytes[start..start + payload_len])
}

/// 解析 payload 的 header（需要 K_manifest）。
/// 从 payload 里取出内嵌的 K_manifest。
///
/// 返回：
/// - `Ok(Some(k))`：包内嵌了密钥，学生端可直接用；
/// - `Ok(None)`：包未内嵌密钥（`--no-embed-key` 打的包），学生需提供 master；
/// - `Err(_)`：payload 本身损坏（**包括「有密钥区但被改坏」**）。
///
/// 这是学生端**双击即可运行**的关键：密钥随包分发，不需要教师重新编译 client。
pub fn embedded_k_manifest(payload: &[u8]) -> Result<Option<[u8; 32]>, ContainerError> {
    if payload.len() < 20 || &payload[..8] != MAGIC {
        return Err(ContainerError::Format("payload 魔数错误".into()));
    }
    let version = u32::from_le_bytes(payload[8..12].try_into().expect("4 字节"));
    if !(MIN_SUPPORTED_VERSION..=VERSION).contains(&version) {
        return Err(ContainerError::Format(format!(
            "不支持的版本 {version}（当前支持 {MIN_SUPPORTED_VERSION}–{VERSION}）"
        )));
    }
    let header_len = u32::from_le_bytes(payload[12..16].try_into().expect("4 字节")) as usize;
    let key_off = 16 + header_len;
    if payload.len() < key_off + 4 {
        return Err(ContainerError::Format("header 长度越界".into()));
    }
    let key_len =
        u32::from_le_bytes(payload[key_off..key_off + 4].try_into().expect("4 字节")) as usize;
    if key_len == 0 {
        return Ok(None);
    }
    let end = key_off + 4 + key_len;
    if end > payload.len() {
        return Err(ContainerError::Format("key 区长度越界".into()));
    }
    // P3-1：key_len > 0 但密钥区魔数/长度不对时，不能静默当成「未内嵌密钥」——
    // 那会让「包已损坏」显示成「请投放 kmanifest.txt」，把排障引向错误方向。
    read_key_area(&payload[key_off + 4..end])
        .map(Some)
        .ok_or_else(|| {
            ContainerError::Format(format!(
                "包内密钥区损坏（key_len={key_len}，应为 {KEY_AREA_LEN} 且以 EXAMKEY1 开头），\
             考试包可能已损坏或被篡改，请让老师重新打包"
            ))
        })
}

pub fn parse_header<'a>(
    payload: &'a [u8],
    k_manifest: &[u8; 32],
) -> Result<(Header, &'a [u8]), ContainerError> {
    if payload.len() < 16 || &payload[..8] != MAGIC {
        return Err(ContainerError::Format("payload 魔数错误".into()));
    }
    let version = u32::from_le_bytes(payload[8..12].try_into().expect("4 字节"));
    if !(MIN_SUPPORTED_VERSION..=VERSION).contains(&version) {
        return Err(ContainerError::Format(format!(
            "不支持的版本 {version}（当前支持 {MIN_SUPPORTED_VERSION}–{VERSION}）"
        )));
    }
    let header_len = u32::from_le_bytes(payload[12..16].try_into().expect("4 字节")) as usize;
    if payload.len() < 20 + header_len {
        return Err(ContainerError::Format("header/key 长度越界".into()));
    }
    let header_ct = &payload[16..16 + header_len];
    let key_off = 16 + header_len;
    let key_len =
        u32::from_le_bytes(payload[key_off..key_off + 4].try_into().expect("4 字节")) as usize;
    let blob_off = key_off + 4 + key_len;
    if blob_off > payload.len() {
        return Err(ContainerError::Format("key 区长度越界".into()));
    }
    let blob_area = &payload[blob_off..];

    let header_plain = crypto::decrypt(k_manifest, header_ct, b"header-v3")?;
    let header: Header = serde_json::from_slice(&header_plain)?;
    // KDF 参数来自不可信的包内容，必须在用之前校验范围。
    // 否则 m_cost 极大的包会让客户端申请巨量内存并直接 abort。
    header.kdf.validate().map_err(|e| {
        ContainerError::Format(format!("包内 KDF 参数异常（{e}），可能不是本系统生成的包"))
    })?;
    Ok((header, blob_area))
}

/// 用学号尝试解锁某个场次。
///
/// 返回 `Ok(None)` 表示该生不在这场；返回 `Err` 表示包损坏或密钥错误。
pub fn try_unlock_session(
    sh: &SessionHeader,
    header: &Header,
    blob_area: &[u8],
    student_id: u64,
    salt: &[u8],
) -> Result<Option<UnlockedSession>, ContainerError> {
    try_unlock_session_with_pin(sh, header, blob_area, student_id, salt, None)
}

/// 带 PIN 的解锁入口；`pin=None` 等价于旧行为。
pub fn try_unlock_session_with_pin(
    sh: &SessionHeader,
    header: &Header,
    blob_area: &[u8],
    student_id: u64,
    salt: &[u8],
    pin: Option<&str>,
) -> Result<Option<UnlockedSession>, ContainerError> {
    let entry_key = crypto::session_entry_key(student_id, sh.session_id, salt, header.kdf, pin)?;
    let tag = crypto::envelope_tag(&entry_key);

    // 按标签直接定位，只对命中的信封做一次 AEAD 解密。
    let Some(env) = sh.envelopes.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let Some(payload) = env.open(&entry_key)? else {
        return Ok(None);
    };
    // 双保险：标签碰撞（概率 2^-64）时再校验学号。
    if payload.student_id != student_id {
        return Ok(None);
    }

    let secret_bytes = hex::decode(&payload.session_secret)
        .map_err(|e| ContainerError::Format(format!("session_secret hex: {e}")))?;
    if secret_bytes.len() != 32 {
        return Err(ContainerError::Format("session_secret 长度错误".into()));
    }
    let mut session_secret = [0u8; 32];
    session_secret.copy_from_slice(&secret_bytes);

    // 切片本场题库密文。
    let off = sh.data_off as usize;
    let len = sh.data_len as usize;
    let end = off
        .checked_add(len)
        .ok_or_else(|| ContainerError::Format("data 偏移溢出".into()))?;
    if end > blob_area.len() {
        return Err(ContainerError::Format("data 偏移越界（包损坏）".into()));
    }

    Ok(Some(UnlockedSession {
        session_id: sh.session_id,
        start: sh.start.clone(),
        end: sh.end.clone(),
        exams: payload.exams,
        sections: payload.sections,
        data_ct: blob_area[off..end].to_vec(),
        session_secret: Zeroizing::new(session_secret),
    }))
}

/// 解密某场次的题库数据。
pub fn decrypt_data(
    session_secret: &[u8; 32],
    salt: &[u8],
    data_ct: &[u8],
) -> Result<PayloadData, ContainerError> {
    let bank_key = crypto::hkdf_derive(session_secret, salt, "bank");
    let plain = crypto::decrypt(&bank_key, data_ct, b"session-data")?;
    let data: PayloadData = serde_json::from_slice(&plain)?;
    Ok(data)
}

/// 教师侧（builder）用 master 解出每生 PIN 表。
pub fn decrypt_pins(master: &[u8; 32], header: &Header) -> Result<Option<PinMap>, ContainerError> {
    let Some(b64) = &header.pins_ct else {
        return Ok(None);
    };
    let salt = hex::decode(&header.salt)
        .map_err(|e| ContainerError::Format(format!("header.salt hex: {e}")))?;
    let key = crypto::hkdf_derive(master, &salt, "student-pins");
    let raw =
        base64_decode(b64).map_err(|e| ContainerError::Format(format!("PIN 表 base64: {e}")))?;
    let plain = crypto::decrypt(&key, &raw, b"student-pins")?;
    let raw: std::collections::BTreeMap<String, String> = serde_json::from_slice(&plain)?;
    let mut out = std::collections::HashMap::new();
    for (k, v) in raw {
        let (s, t) = k
            .split_once(':')
            .ok_or_else(|| ContainerError::Format("PIN 表键格式错误".into()))?;
        let sid: u32 = s
            .parse()
            .map_err(|_| ContainerError::Format("PIN 场次号错误".into()))?;
        let stu: u64 = t
            .parse()
            .map_err(|_| ContainerError::Format("PIN 学号错误".into()))?;
        out.insert((sid, stu), v);
    }
    Ok(Some(out))
}

fn base64_encode(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn base64_decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s)
}

/// 计算 payload 完整性哈希。
pub fn payload_hash(payload: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(payload))
}

/// 把 `[u8; 8]` 标签序列化为 hex 字符串，便于人工检查与跨语言兼容。
mod tag_serde {
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub fn serialize<S: Serializer>(tag: &[u8; 8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(tag))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 8], D::Error> {
        let s = String::deserialize(d)?;
        let raw = hex::decode(&s).map_err(de::Error::custom)?;
        if raw.len() != 8 {
            return Err(de::Error::custom("tag 必须是 8 字节"));
        }
        let mut out = [0u8; 8];
        out.copy_from_slice(&raw);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把已打包的 exe 当 stub 再打包必须报错。
    ///
    /// 否则旧 payload 会完整留在新文件里（含旧 K_manifest 与全部信封），
    /// 教师误用成品当模板就会把上一场一起发出去。
    #[test]
    fn refuses_to_pack_an_already_packed_stub() {
        let mut stub = vec![0u8; 64];
        stub.extend_from_slice(MAGIC_TAIL);
        let err = append_payload_to_exe(&stub, b"payload").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("EXAMTAIL"), "错误信息应说明原因: {msg}");
        assert!(msg.contains("stub-template"), "应给出可操作的建议: {msg}");
    }

    /// 正常 stub 仍然可以打包。
    #[test]
    fn packs_a_plain_stub() {
        let stub = b"MZ fake exe".to_vec();
        let out = append_payload_to_exe(&stub, b"payload").unwrap();
        assert_eq!(&out[..stub.len()], &stub[..]);
        assert!(out.ends_with(MAGIC_TAIL));
    }

    /// P3-9：**把旧包最后 16 字节截掉**当 stub 也必须拒绝。
    ///
    /// 旧实现只查文件尾部 8 字节的 `EXAMTAIL`：截断后尾部魔数消失，builder 不报错，
    /// 旧 payload（含旧 K_manifest 密钥区、全部信封、题库密文）完整留在新 exe 中间。
    #[test]
    fn truncated_packed_stub_is_rejected() {
        let banks = vec![bank("math", 20)];
        let sessions = vec![session(1, vec![2021001])];
        let payload = build_payload(&master(), &banks, &sessions, SALT, kdf(), true).unwrap();
        let packed = append_payload_to_exe(b"MZ real stub bytes", &payload).unwrap();
        // 完整包：尾部魔数判定
        assert!(looks_already_packed(&packed));
        // 去掉 payload_len(8) + EXAMTAIL(8)
        let truncated = &packed[..packed.len() - 16];
        assert!(!truncated.ends_with(MAGIC_TAIL), "前提：截断后尾部已无魔数");
        assert!(
            looks_already_packed(truncated),
            "截断的旧包必须被识别为已打包（不能当模板）"
        );
        let err = append_payload_to_exe(truncated, b"new payload").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("stub-template") && msg.contains("payload"),
            "错误信息必须说明原因并给出可操作建议: {msg}"
        );
    }

    /// 普通 stub 里也含 `EXAMPKG3` / `EXAMTAIL` / `EXAMKEY1` 常量（client 要解析自身尾部），
    /// 不能被「全文件搜字符串」误判成已打包。
    #[test]
    fn plain_stub_with_payload_constants_is_not_misdetected() {
        let stub = b"MZ\x90\x00 fake client: EXAMPKG3 EXAMTAIL EXAMKEY1 EXAMKEY:PLAIN EES-CAPABILITY:capture-guard-v1".to_vec();
        assert!(
            !looks_already_packed(&stub),
            "普通 stub 的常量字符串不能被当成已内嵌 payload"
        );
        assert_eq!(stub_key_state(&stub), StubKeyState::Plain);
        append_payload_to_exe(&stub, b"payload").expect("普通 stub 必须可以打包");
    }

    /// S-P2-2：密钥状态标记检测（发布链门禁用）。
    #[test]
    fn stub_key_state_detects_markers() {
        assert_eq!(
            stub_key_state(b"MZ EXAMKEY:EMBEDDED ..."),
            StubKeyState::Embedded
        );
        assert_eq!(stub_key_state(b"MZ EXAMKEY:PLAIN ..."), StubKeyState::Plain);
        assert_eq!(stub_key_state(b"MZ no markers"), StubKeyState::Unknown);
        // AppImage：内容被压缩，读不到标记 -> Unknown（不能当成 Plain 放行，也不能当 Embedded 拒绝）
        let mut appimage = b"\x7fELF\x02\x01\x01\x00AI\x02 rest".to_vec();
        appimage.extend_from_slice(b"EXAMKEY:PLAIN");
        assert_eq!(stub_key_state(&appimage), StubKeyState::Unknown);
        // 两个标记同时出现（历史误判 bug）：按更保守的 Embedded 处理
        assert_eq!(
            stub_key_state(b"EXAMKEY:PLAIN EXAMKEY:EMBEDDED"),
            StubKeyState::Embedded
        );
    }

    /// P3：`looks_already_packed` 的版本判据不能锚死在当前 `VERSION` 上。
    ///
    /// 未来版本（如 v9）的包被截掉尾 16 字节后，尾部魔数消失；若结构扫描也只认
    /// `..=VERSION`，就会把它当普通 stub 继续打包，旧 payload 留在新 exe 中间。
    /// 判据应只依赖「版本在合理范围 + header/key 结构自洽」。
    #[test]
    fn truncated_future_version_package_is_detected_as_packed() {
        fn payload_with_version(version: u32) -> Vec<u8> {
            let mut payload = Vec::new();
            payload.extend_from_slice(MAGIC);
            payload.extend_from_slice(&version.to_le_bytes());
            payload.extend_from_slice(&64u32.to_le_bytes());
            payload.extend_from_slice(&[0u8; 64]);
            payload.extend_from_slice(&0u32.to_le_bytes());
            payload.extend_from_slice(b"blob-area");
            payload
        }
        for future in [9u32, 10, 32, 64] {
            let packed = append_payload_to_exe(b"MZ EXAMKEY:PLAIN", &payload_with_version(future))
                .expect("构造未来版本包");
            let truncated = &packed[..packed.len() - 16];
            assert!(
                looks_already_packed(truncated),
                "未来版本 v{future} 的截断包必须被识别为已打包"
            );
        }
        // 明显不合理的版本仍不能被误判（避免把随机字节当成 payload）。
        for bogus in [0u32, 2, 65, u32::MAX] {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(MAGIC);
            bytes.extend_from_slice(&bogus.to_le_bytes());
            bytes.extend_from_slice(&64u32.to_le_bytes());
            bytes.extend_from_slice(&[0u8; 64]);
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(b"blob-area");
            assert!(
                !looks_already_packed(&bytes),
                "版本 {bogus} 结构自洽但版本不合理，不应判为已打包"
            );
        }
    }

    /// P3-1：「有密钥区但被改坏」必须报错，不能静默当成「未内嵌密钥」。
    #[test]
    fn corrupted_key_area_is_rejected() {
        let banks = vec![bank("math", 20)];
        let payload = build_payload(
            &master(),
            &banks,
            &[session(1, vec![2021001])],
            SALT,
            kdf(),
            true,
        )
        .unwrap();
        let header_len = u32::from_le_bytes(payload[12..16].try_into().unwrap()) as usize;
        let key_len_off = 16 + header_len;
        let key_area_off = key_len_off + 4;

        // 1) 密钥区长度被改成 33（不足 KEY_AREA_LEN）
        let mut bad_len = payload.clone();
        bad_len[key_len_off..key_len_off + 4].copy_from_slice(&33u32.to_le_bytes());
        let err = embedded_k_manifest(&bad_len).unwrap_err();
        assert!(
            err.to_string().contains("密钥区损坏"),
            "长度不符必须报「密钥区损坏」: {err}"
        );

        // 2) 魔数被改坏（长度还是 40）
        let mut bad_magic = payload.clone();
        bad_magic[key_area_off] ^= 0xff;
        let err = embedded_k_manifest(&bad_magic).unwrap_err();
        assert!(
            err.to_string().contains("密钥区损坏"),
            "魔数不符必须报「密钥区损坏」: {err}"
        );

        // 3) 未内嵌密钥的包仍然是 Ok(None)（不能被当成损坏）
        let no_key = build_payload(
            &master(),
            &banks,
            &[session(1, vec![2021001])],
            SALT,
            kdf(),
            false,
        )
        .unwrap();
        assert_eq!(embedded_k_manifest(&no_key).unwrap(), None);
    }

    /// P3-4：不可信文件读取必须带大小上限，超限直接拒绝（不分配内存）。
    #[test]
    fn read_file_capped_rejects_oversized_file() {
        let dir = tmp_dir("capped-read");
        let path = dir.join("big.eea");
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        let err = read_file_capped(&path, 4, "答题卡").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("异常大") && msg.contains("答题卡"),
            "超限错误必须说明是什么文件、多大: {msg}"
        );
        let bytes = read_file_capped(&path, 1024, "答题卡").unwrap();
        assert_eq!(bytes.len(), 64);
        assert!(read_file_capped(&dir.join("missing.eea"), 1024, "答题卡").is_err());
    }

    /// P3 加固：非普通文件（目录/管道/设备）必须直接拒绝，不能先看「长度 0」再尝试读。
    #[test]
    fn read_file_capped_rejects_non_regular_files() {
        let dir = tmp_dir("capped-non-regular");
        let err = read_file_capped(&dir, 1024, "答题卡").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("不是普通文件") && msg.contains("答题卡"),
            "目录必须被识别为非普通文件并说明原因: {msg}"
        );
    }

    /// P3：读取层与格式层的答题卡上限口径必须自洽。
    ///
    /// 答案内容上限 16 MiB，JSON 控制字符最坏 6 倍膨胀 → 文件上限必须是
    /// 内容上限的超集，否则一张「按内容合法」的卡会被当「异常大」拒绝。
    #[test]
    fn answer_sheet_file_cap_is_superset_of_content_cap() {
        use crate::answer_sheet::{
            MAX_ANSWER_SHEET_FILE_BYTES as FORMAT_CAP, MAX_TOTAL_ANSWER_BYTES,
        };
        // 用 let 承接常量：这是口径断言，不是死断言（clippy::assertions_on_constants）。
        let read_cap = MAX_ANSWER_SHEET_FILE_BYTES as usize;
        let format_cap = FORMAT_CAP;
        let content_cap = MAX_TOTAL_ANSWER_BYTES;
        let receipts_cap = MAX_RECEIPTS_FILE_BYTES;
        let package_cap = MAX_PACKAGE_FILE_BYTES;
        assert_eq!(
            read_cap, format_cap,
            "读取层与格式层必须是同一个上限（不允许两份常量漂移）"
        );
        assert!(
            format_cap >= content_cap * 6 + 1024 * 1024,
            "文件上限 {format_cap} 必须覆盖 16 MiB × 6 倍 JSON 转义膨胀 + 头部开销"
        );
        // 收据上限要覆盖文档最大规模（5 万条 × ≈300 B ≈ 15–16.5 MiB），并留余量。
        assert!(
            receipts_cap >= 64 * 1024 * 1024,
            "收据上限过小会让最大规模审计直接硬失败"
        );
        // 考试包上限：正常包是几十 MB；上限必须拦住会让教师机 OOM 的 2 GiB 级文件。
        assert!(
            package_cap <= 512 * 1024 * 1024,
            "考试包上限过高（append 时还会再复制一份，峰值翻倍）"
        );
    }

    /// 测试写盘只在 `target/` 下（仓库约定，禁止 `std::env::temp_dir()`）。
    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::path::Path::new("target")
            .join("container-tests")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 不带时区偏移的时间必须拒绝（否则被当成 UTC，静默偏移 8 小时）。
    #[test]
    fn validate_sessions_requires_explicit_offset() {
        let mut sess = Session {
            session_id: 1,
            start: "2026-10-23 11:00".into(),
            end: "2026-10-23 16:00".into(),
            students: vec![202108010217],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: Some(2),
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let err = validate_sessions_silent(&[sess.clone()]).unwrap_err();
        assert!(
            err.to_string().contains("时区偏移"),
            "应提示必须带时区: {err}"
        );

        sess.start = "2026-10-23T11:00:00+08:00".into();
        sess.end = "2026-10-23T16:00:00+08:00".into();
        assert!(validate_sessions_silent(&[sess]).is_ok());
    }

    #[test]
    fn duplicate_item_ids_across_banks_in_session_are_rejected() {
        let a = bank("a", 1);
        let mut b = bank("b", 1);
        b.questions[0].id = a.questions[0].id.clone();
        let session = Session {
            session_id: 7,
            start: "2026-10-23T11:00:00+08:00".into(),
            end: "2026-10-23T16:00:00+08:00".into(),
            students: vec![2021001],
            exams: vec![
                SessionExam {
                    file: "a.json".into(),
                    pick: Some(1),
                    difficulty_min: None,
                    difficulty_max: None,
                },
                SessionExam {
                    file: "b.json".into(),
                    pick: Some(1),
                    difficulty_min: None,
                    difficulty_max: None,
                },
            ],
            sections: Vec::new(),
        };
        let err = validate_session_item_ids(&[a, b], &[session]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("重复题目 ID"), "{msg}");
        // P1-7：跨库撞 id 与「同库被多个大题引用」必须可区分，否则教师无从定位。
        assert!(
            msg.contains("不同题库"),
            "跨库撞车应明确说「不同题库」：{msg}"
        );
    }

    /// P1-7：同一题库被两个 section（大题）引用是**文档承诺支持的用法**。
    ///
    /// 旧实现按「每个引用都遍历整库题目」查重，第二次引用必然每个 qid 都重复 →
    /// 把合法配置误判成「场次 N 的题库引用出现重复题目 ID」；Python 校验放行、
    /// 手册写「能拆」，真 builder 却拒绝（检查通过→打包失败）。
    #[test]
    fn same_bank_may_be_referenced_by_multiple_sections() {
        use crate::model::Section;
        let math = bank("math", 4);
        let session = Session {
            session_id: 3,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![2021001],
            exams: Vec::new(),
            sections: vec![
                Section {
                    section_id: "s1".into(),
                    title: "第1大题".into(),
                    file: "math.json".into(),
                    count: 2,
                    difficulty: 1,
                    parts: Vec::new(),
                },
                Section {
                    section_id: "s2".into(),
                    title: "第2大题".into(),
                    file: "math.json".into(),
                    count: 2,
                    difficulty: 1,
                    parts: Vec::new(),
                },
            ],
        };
        assert!(
            validate_session_item_ids(std::slice::from_ref(&math), std::slice::from_ref(&session))
                .is_ok(),
            "同一题库拆成多个大题必须通过校验"
        );
    }

    /// P1-7：同库内两道题 id 相同是**真错误**，文案必须与跨库撞车区分。
    #[test]
    fn duplicate_qid_within_one_bank_is_rejected_with_its_own_message() {
        let mut math = bank("math", 2);
        math.questions[1].id = math.questions[0].id.clone();
        let session = Session {
            session_id: 4,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![2021001],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: Some(1),
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let err = validate_session_item_ids(&[math], &[session]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("重复题目 ID"), "{msg}");
        assert!(
            msg.contains("同一题库") && msg.contains("内部"),
            "同库内重复必须明确说「同一题库内部」：{msg}"
        );
        assert!(
            !msg.contains("不同题库"),
            "同库内重复不能误导成跨库撞车：{msg}"
        );
    }

    /// P1-7 端到端：同库两 section 的清单必须真的能打包，且学生端抽题不重复。
    ///
    /// 旧实现会在 `build_payload_with_options` 开头就报「题库引用出现重复题目 ID」，
    /// 管理端 Python 校验却放行 —— 教师看到「检查通过」后打包失败。
    #[test]
    fn build_payload_accepts_same_bank_in_two_sections() {
        use crate::model::{Section, StudentReviewPolicy};
        let mut math = bank("math", 4);
        math.pick = 2;
        for q in &mut math.questions {
            q.difficulty = Some(1);
        }
        let session = Session {
            session_id: 5,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![2021001],
            exams: Vec::new(),
            sections: vec![
                Section {
                    section_id: "s1".into(),
                    title: "第1大题".into(),
                    file: "math.json".into(),
                    count: 2,
                    difficulty: 1,
                    parts: Vec::new(),
                },
                Section {
                    section_id: "s2".into(),
                    title: "第2大题".into(),
                    file: "math.json".into(),
                    count: 2,
                    difficulty: 1,
                    parts: Vec::new(),
                },
            ],
        };
        let payload = build_payload_with_options(
            &master(),
            std::slice::from_ref(&math),
            std::slice::from_ref(&session),
            SALT,
            kdf(),
            true,
            None,
            None,
            StudentReviewPolicy::None,
            true,
        )
        .expect("同库两 section 必须能打包（P1-7）");

        let unlocked = unlock(&payload, 2021001, 5)
            .expect("解锁信封")
            .expect("学生应在名单里");
        let data =
            decrypt_data(&unlocked.session_secret, SALT, &unlocked.data_ct).expect("解密题库");
        let paper = crate::picker::generate_paper_sections(
            2021001,
            5,
            SALT,
            &data.banks,
            &unlocked.sections,
        )
        .expect("同库两 section 应能抽题");
        assert_eq!(paper.sections.len(), 2);
        let mut ids = std::collections::HashSet::new();
        for sec in &paper.sections {
            assert_eq!(sec.items.len(), 2, "每个大题各 2 题");
            for item in &sec.items {
                assert!(ids.insert(item.id.clone()), "跨大题不得重复抽同一题");
            }
        }
        assert_eq!(ids.len(), 4);
    }

    #[test]
    fn has_explicit_offset_recognizes_forms() {
        assert!(has_explicit_offset("2026-10-23T11:00:00+08:00"));
        assert!(has_explicit_offset("2026-10-23T03:00:00Z"));
        assert!(has_explicit_offset("2026-10-23T03:00:00z"));
        assert!(has_explicit_offset("2026-10-23T03:00:00+0800"));
        assert!(!has_explicit_offset("2026-10-23 11:00"));
        assert!(!has_explicit_offset("2026-10-23T11:00:00"));
        assert!(!has_explicit_offset("2026-10-23"));
        assert!(!has_explicit_offset("2026-10-23T11:00:00+8"));
    }

    /// S-P2-1：运行期严格解析入口必须拒绝无时区/非法偏移，并给出可行动错误。
    #[test]
    fn parse_session_window_is_strict_and_actionable() {
        // 合法：Z / +08:00 / +0800 都接受
        let (s, e) =
            parse_session_window(1, "2026-12-20T09:00:00+08:00", "2026-12-20T11:00:00+08:00")
                .unwrap();
        assert_eq!(e - s, 2 * 3600);
        assert!(parse_session_window(1, "2026-12-20T01:00:00Z", "2026-12-20T03:00:00Z").is_ok());
        assert!(
            parse_session_window(1, "2026-12-20T09:00:00+0800", "2026-12-20T11:00:00+0800").is_ok()
        );

        // 无时区：拒绝，错误里必须带场次号 + 可行动提示
        let err =
            parse_session_window(7, "2026-12-20T09:00:00", "2026-12-20T11:00:00").unwrap_err();
        assert!(
            err.contains("场次 #7") && err.contains("时区"),
            "错误必须指出哪一场、缺什么: {err}"
        );

        // 非法偏移：单独一类错误，指出合法范围
        let err = parse_session_window(3, "2026-12-20T09:00:00+15:00", "2026-12-20T11:00:00+08:00")
            .unwrap_err();
        assert!(
            err.contains("场次 #3") && err.contains("偏移"),
            "非法偏移错误必须可行动: {err}"
        );

        // 结束不晚于开始仍然是独立错误
        let err = parse_session_window(1, "2026-12-20T11:00:00+08:00", "2026-12-20T11:00:00+08:00")
            .unwrap_err();
        assert!(err.contains("晚于开始"), "{err}");
    }

    use crate::model::{ExamBank, Question, SessionExam};

    fn bank(id: &str, n: usize) -> ExamBank {
        ExamBank {
            exam_id: id.into(),
            title: id.into(),
            pick: 5,
            questions: (0..n)
                .map(|i| Question {
                    id: format!("{id}-q{i}"),
                    qtype: "single".into(),
                    stem: "s".into(),
                    options: vec!["A".into()],
                    code_language: None,
                    code_languages: Vec::new(),
                    samples: Vec::new(),
                    body: Default::default(),
                    kp: None,
                    difficulty: None,
                    answer: Some(serde_json::json!("A")),
                    judge: None,
                    score: 2,
                })
                .collect(),
        }
    }

    fn session(id: u32, students: Vec<u64>) -> Session {
        Session {
            session_id: id,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students,
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        }
    }

    fn master() -> [u8; 32] {
        [0xAB; 32]
    }

    fn kdf() -> KdfParams {
        KdfParams::cheap_for_tests()
    }

    const SALT: &[u8] = b"test-salt-1234";

    fn k_manifest() -> [u8; 32] {
        *crypto::hkdf_derive(&master(), b"", "manifest")
    }

    fn unlock(
        payload: &[u8],
        sid: u64,
        session_id: u32,
    ) -> Result<Option<UnlockedSession>, ContainerError> {
        let (header, blob) = parse_header(payload, &k_manifest())?;
        let sh = header
            .sessions
            .iter()
            .find(|s| s.session_id == session_id)
            .ok_or_else(|| ContainerError::Format("场次不存在".into()))?;
        try_unlock_session(sh, &header, blob, sid, SALT)
    }

    #[test]
    fn build_and_unlock_roundtrip() {
        let banks = vec![bank("math", 50)];
        let sessions = vec![session(1, vec![2021001, 2021002])];
        let payload = build_payload(&master(), &banks, &sessions, SALT, kdf(), true).unwrap();

        let unlocked = unlock(&payload, 2021001, 1).unwrap().expect("应解锁成功");
        assert_eq!(unlocked.session_id, 1);
        let data = decrypt_data(&unlocked.session_secret, SALT, &unlocked.data_ct).unwrap();
        assert_eq!(data.banks[0].questions.len(), 50);
        assert!(
            data.banks[0].questions.iter().all(|q| q.answer.is_none()),
            "答案必须被剥离"
        );
        assert_eq!(data.bank_index[0].total, 50);
    }

    #[test]
    fn sections_build_v6_and_survive_unlock() {
        let mut bank = bank("math", 6);
        for (i, q) in bank.questions.iter_mut().enumerate() {
            q.difficulty = Some((i % 2 + 1) as u8);
        }
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![],
            sections: vec![crate::model::Section {
                section_id: "s1".into(),
                title: "第1大题".into(),
                file: "math.json".into(),
                count: 2,
                difficulty: 1,
                parts: vec![],
            }],
        };
        let payload = build_payload(&master(), &[bank], &[s], SALT, kdf(), true).unwrap();
        assert_eq!(u32::from_le_bytes(payload[8..12].try_into().unwrap()), 6);
        let u = unlock(&payload, 1, 1).unwrap().unwrap();
        assert_eq!(u.sections.len(), 1);
        assert_eq!(u.sections[0].title, "第1大题");
    }

    #[test]
    fn time_token_packages_are_v5_and_off_packages_stay_v4() {
        let banks = vec![bank("math", 50)];
        let sessions = vec![session(1, vec![2021001])];
        let off = build_payload(&master(), &banks, &sessions, SALT, kdf(), true).unwrap();
        assert_eq!(u32::from_le_bytes(off[8..12].try_into().unwrap()), 4);

        let time = crate::model::TimeConfig {
            mode: "require".into(),
            url: "https://time.example.com/time".into(),
            pubkey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            max_skew: 300,
        };
        let payload = build_payload_with_options(
            &master(),
            &banks,
            &sessions,
            SALT,
            kdf(),
            true,
            None,
            Some(&time),
            crate::model::StudentReviewPolicy::None,
            true,
        )
        .unwrap();
        assert_eq!(u32::from_le_bytes(payload[8..12].try_into().unwrap()), 5);
        let (header, _) = parse_header(&payload, &k_manifest()).unwrap();
        assert_eq!(header.time.mode, "require");
        assert!(header.capture_guard, "默认应开启截屏防护");
    }

    /// 截屏防护策略必须真的写进 header，且显式关闭能被解析回来。
    #[test]
    fn capture_guard_policy_round_trips_in_header() {
        let banks = vec![bank("math", 10)];
        let sessions = vec![session(1, vec![2021001])];
        let payload = build_payload_with_options(
            &master(),
            &banks,
            &sessions,
            SALT,
            kdf(),
            true,
            None,
            None,
            crate::model::StudentReviewPolicy::None,
            false,
        )
        .unwrap();
        let (header, _) = parse_header(&payload, &k_manifest()).unwrap();
        assert!(!header.capture_guard, "显式关闭必须写进 header");
    }

    /// v1.11 之前的 header 没有 `capture_guard` 字段：必须解析为 true。
    #[test]
    fn legacy_header_without_capture_guard_defaults_to_true() {
        let header = Header {
            version: 4,
            salt: "00".repeat(16),
            kdf: kdf(),
            sessions: Vec::new(),
            student_review: crate::model::StudentReviewPolicy::None,
            pins_ct: None,
            time: crate::model::TimeConfig::default(),
            capture_guard: true,
        };
        let mut json: serde_json::Value = serde_json::to_value(&header).unwrap();
        json.as_object_mut().unwrap().remove("capture_guard");
        let parsed: Header = serde_json::from_value(json).unwrap();
        assert!(parsed.capture_guard, "旧包缺字段必须按「开启」处理");
    }

    #[test]
    fn code_question_bumps_payload_to_v8() {
        let mut b = bank("math", 5);
        b.questions[0].qtype = "code".into();
        b.questions[0].options.clear();
        b.questions[0].body = Default::default();
        let sessions = vec![session(1, vec![2021001])];
        let payload = build_payload(&master(), &[b], &sessions, SALT, kdf(), true).unwrap();
        assert_eq!(
            u32::from_le_bytes(payload[8..12].try_into().unwrap()),
            8,
            "含 code 题的包必须用 v8，旧客户端才会明确拒绝"
        );
    }

    #[test]
    fn unknown_student_is_denied() {
        let banks = vec![bank("math", 50)];
        let payload = build_payload(
            &master(),
            &banks,
            &[session(1, vec![2021001])],
            SALT,
            kdf(),
            true,
        )
        .unwrap();
        assert!(unlock(&payload, 9999999, 1).unwrap().is_none());
    }

    /// v3 关键能力：内嵌密钥后，**不需要 master** 也能解出 header。
    ///
    /// 这是"学生双击即可使用"的技术基础。此前教师必须重新编译 client
    /// 才能产出可用的包，而教师没有 Rust 工具链。
    #[test]
    fn embedded_key_allows_unlock_without_master() {
        let banks = vec![bank("math", 20)];
        let sessions = vec![session(1, vec![2021001])];
        let payload = build_payload(&master(), &banks, &sessions, SALT, kdf(), true).unwrap();

        let k = embedded_k_manifest(&payload).unwrap().expect("应内嵌密钥");
        assert_eq!(k, manifest_key(&master()), "内嵌的应是 K_manifest");

        // 用内嵌密钥解 header —— 完全不碰 master
        let (header, _blob) = parse_header(&payload, &k).unwrap();
        assert_eq!(header.sessions.len(), 1);
    }

    /// `embed = false` 时不得写入密钥区。
    #[test]
    fn no_key_area_when_not_embedded() {
        let banks = vec![bank("math", 20)];
        let payload = build_payload(
            &master(),
            &banks,
            &[session(1, vec![1])],
            SALT,
            kdf(),
            false,
        )
        .unwrap();
        assert!(
            embedded_k_manifest(&payload).unwrap().is_none(),
            "未内嵌时不应有密钥区"
        );
    }

    /// 密钥区里不得出现 K_manifest 的 64-hex 明文（掩码后应搜不到）。
    #[test]
    fn key_area_is_obfuscated() {
        let banks = vec![bank("math", 20)];
        let payload =
            build_payload(&master(), &banks, &[session(1, vec![1])], SALT, kdf(), true).unwrap();
        let k = manifest_key(&master());
        assert!(
            !contains_bytes(&payload, hex::encode(k).as_bytes()),
            "payload 中出现了 K_manifest 的 hex 明文"
        );
        assert!(
            !contains_bytes(&payload, &k),
            "payload 中出现了 K_manifest 的原始字节"
        );
    }

    /// 密钥区被篡改时，header 解密必须失败（不能静默用坏密钥）。
    #[test]
    fn tampered_key_area_fails_to_decrypt_header() {
        let banks = vec![bank("math", 20)];
        let mut payload =
            build_payload(&master(), &banks, &[session(1, vec![1])], SALT, kdf(), true).unwrap();
        let k = embedded_k_manifest(&payload).unwrap().unwrap();
        // 翻转密钥区最后一个字节（密钥区紧跟在 header 之后）
        let header_len = u32::from_le_bytes(payload[12..16].try_into().unwrap()) as usize;
        let idx = 16 + header_len + 4 + KEY_AREA_LEN - 1;
        payload[idx] ^= 0xff;
        let bad = embedded_k_manifest(&payload).unwrap().unwrap();
        assert_ne!(bad, k);
        assert!(
            parse_header(&payload, &bad).is_err(),
            "坏密钥必须解不开 header"
        );
    }

    /// **核心安全验收**：payload 里不得出现任何学号的明文。
    #[test]
    fn student_ids_never_appear_in_payload() {
        let students: Vec<u64> = (2021001..2021011).collect();
        let banks = vec![bank("math", 50)];
        let payload = build_payload(
            &master(),
            &banks,
            &[session(1, students.clone())],
            SALT,
            kdf(),
            true,
        )
        .unwrap();

        for sid in &students {
            assert!(
                !contains_bytes(&payload, sid.to_string().as_bytes()),
                "payload 中出现了学号明文 {sid}"
            );
            assert!(
                !contains_bytes(&payload, &sid.to_le_bytes()),
                "payload 中出现了学号 LE 字节 {sid}"
            );
            assert!(
                !contains_bytes(&payload, &sid.to_be_bytes()),
                "payload 中出现了学号 BE 字节 {sid}"
            );
        }
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// 场次之间必须密码学隔离。
    #[test]
    fn sessions_are_cryptographically_isolated() {
        let banks = vec![bank("math", 30), bank("english", 20)];
        let s1 = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1001],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let s2 = Session {
            session_id: 2,
            start: "2026-12-20T14:00:00+08:00".into(),
            end: "2026-12-20T16:00:00+08:00".into(),
            students: vec![2002],
            exams: vec![SessionExam {
                file: "english.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let payload = build_payload(&master(), &banks, &[s1, s2], SALT, kdf(), true).unwrap();

        let u1 = unlock(&payload, 1001, 1).unwrap().expect("场次1应解锁");
        let u2 = unlock(&payload, 2002, 2).unwrap().expect("场次2应解锁");

        assert_ne!(*u1.session_secret, *u2.session_secret);
        assert!(
            decrypt_data(&u1.session_secret, SALT, &u2.data_ct).is_err(),
            "场次1的密钥竟能解开场次2的题库"
        );
        assert!(unlock(&payload, 1001, 2).unwrap().is_none());
    }

    #[test]
    fn explicit_pick_is_honored() {
        let banks = vec![bank("math", 50)];
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: Some(17),
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let payload = build_payload(&master(), &banks, &[s], SALT, kdf(), true).unwrap();
        let u = unlock(&payload, 1, 1).unwrap().unwrap();
        let data = decrypt_data(&u.session_secret, SALT, &u.data_ct).unwrap();
        assert_eq!(data.pick_for("math", 5), 17);
        assert_eq!(data.bank_index[0].pick, 17);
    }

    #[test]
    fn pick_exceeds_pool_is_build_error() {
        let banks = vec![bank("math", 6)];
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: Some(99),
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(build_payload(&master(), &banks, &[s], SALT, kdf(), true).is_err());
    }

    /// 打包入口必须自己校验题库：绕过 CLI 的调用（第三方脚本 / 旧工具）也要被拦住。
    ///
    /// 为什么重要：重复题号在网页端按 `qid` 存答案时会互相覆盖，教师端判分还会用
    /// 另一道题的标准答案去判——系统性错判，而表面完全看不出来。
    #[test]
    fn build_rejects_duplicate_question_ids() {
        let mut b = bank("math", 10);
        b.questions[1].id = b.questions[0].id.clone();
        let err = build_payload(&master(), &[b], &[session(1, vec![1])], SALT, kdf(), true)
            .expect_err("重复题号必须打包失败");
        let text = format!("{err}");
        assert!(text.contains("重复"), "错误要说明是重复题号：{text}");
        assert!(text.contains("math"), "错误要带 exam_id，便于定位：{text}");
    }

    /// `session_times`：严格解析（无时区即拒绝）且报错带场次号。
    #[test]
    fn session_times_requires_explicit_offset_and_names_the_session() {
        let mut s = session(7, vec![1]);
        s.start = "2026-12-20T09:00:00".into(); // 缺时区
        let err = session_times(&s).expect_err("缺时区的开始时间必须被拒绝");
        assert!(err.contains("场次 #7"), "报错要点出场次号：{err}");
        assert!(err.contains("开始时间"), "报错要指出是哪一端：{err}");
        assert!(err.contains("+08:00"), "报错要给出写法示例：{err}");

        let mut s = session(8, vec![1]);
        s.end = "2026-12-20 11:00".into();
        let err = session_times(&s).expect_err("缺时区的结束时间必须被拒绝");
        assert!(err.contains("场次 #8"), "报错要点出场次号：{err}");
        assert!(err.contains("结束时间"), "报错要指出是哪一端：{err}");
    }

    #[test]
    fn session_times_accepts_offset_forms_and_rejects_reversed_window() {
        let s = session(1, vec![1]); // 默认 +08:00
        let (start, end) = session_times(&s).expect("带偏移的时间应能解析");
        assert!(end > start);

        // Z 与 +0800 都应等价于 +08:00
        let mut z = session(1, vec![1]);
        z.start = "2026-12-20T01:00:00Z".into();
        z.end = "2026-12-20T03:00:00Z".into();
        assert_eq!(session_times(&z).expect("Z 应可解析"), (start, end));

        let mut compact = session(1, vec![1]);
        compact.start = "2026-12-20T09:00:00+0800".into();
        compact.end = "2026-12-20T11:00:00+0800".into();
        assert_eq!(
            session_times(&compact).expect("+0800 应可解析"),
            (start, end)
        );

        // 结束不晚于开始
        let mut bad = session(1, vec![1]);
        bad.end = bad.start.clone();
        let err = session_times(&bad).expect_err("结束等于开始必须报错");
        assert!(err.contains("晚于"), "报错要说清关系：{err}");
    }

    #[test]
    fn unknown_bank_reference_is_error() {
        let banks = vec![bank("math", 10)];
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![SessionExam {
                file: "nope.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(build_payload(&master(), &banks, &[s], SALT, kdf(), true).is_err());
    }

    #[test]
    fn empty_roster_is_build_error() {
        let banks = vec![bank("math", 10)];
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(build_payload(&master(), &banks, &[s], SALT, kdf(), true).is_err());
    }

    #[test]
    fn append_and_extract() {
        let payload = build_payload(
            &master(),
            &[bank("math", 20)],
            &[session(1, vec![1])],
            SALT,
            kdf(),
            true,
        )
        .unwrap();
        let sfx = append_payload_to_exe(b"FAKE_STUB_BYTES_1234567890", &payload).unwrap();
        assert_eq!(extract_payload(&sfx).unwrap(), payload.as_slice());
    }

    #[test]
    fn pin_envelopes_require_correct_pin() {
        use std::collections::HashMap;

        let mut pins = HashMap::new();
        pins.insert((1u32, 1u64), "123456".to_string());
        let payload = build_payload_with_pins(
            &master(),
            &[bank("math", 10)],
            &[session(1, vec![1])],
            SALT,
            kdf(),
            true,
            Some(&pins),
        )
        .unwrap();
        let (header, blob) = parse_header(&payload, &k_manifest()).unwrap();
        let salt = hex::decode(&header.salt).unwrap();
        let sh = &header.sessions[0];

        assert!(
            try_unlock_session_with_pin(sh, &header, blob, 1, &salt, None)
                .unwrap()
                .is_none()
        );
        assert!(
            try_unlock_session_with_pin(sh, &header, blob, 1, &salt, Some("000000"))
                .unwrap()
                .is_none()
        );
        assert!(
            try_unlock_session_with_pin(sh, &header, blob, 1, &salt, Some("123456"))
                .unwrap()
                .is_some()
        );

        let recovered = decrypt_pins(&master(), &header).unwrap().unwrap();
        assert_eq!(
            recovered.get(&(1u32, 1u64)).map(String::as_str),
            Some("123456")
        );
    }

    #[test]
    fn wrong_manifest_key_fails() {
        let payload = build_payload(
            &master(),
            &[bank("math", 10)],
            &[session(1, vec![1])],
            SALT,
            kdf(),
            true,
        )
        .unwrap();
        assert!(parse_header(&payload, &[0xCD; 32]).is_err());
    }

    #[test]
    fn corrupt_footer_returns_error() {
        let payload = build_payload(
            &master(),
            &[bank("math", 5)],
            &[session(1, vec![1])],
            SALT,
            kdf(),
            true,
        )
        .unwrap();
        let mut sfx = append_payload_to_exe(b"STUB", &payload).unwrap();
        let n = sfx.len();
        sfx[n - 16..n - 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(extract_payload(&sfx).is_err(), "超大长度应报错而非 panic");
    }

    #[test]
    fn truncated_file_returns_error() {
        assert!(extract_payload(b"").is_err());
        assert!(extract_payload(b"EXAMTAIL").is_err());
        assert!(extract_payload(b"short").is_err());
    }

    #[test]
    fn tampered_header_returns_error() {
        let mut payload = build_payload(
            &master(),
            &[bank("math", 10)],
            &[session(1, vec![1])],
            SALT,
            kdf(),
            true,
        )
        .unwrap();
        payload[20] ^= 0xFF;
        assert!(parse_header(&payload, &k_manifest()).is_err());
    }

    #[test]
    fn match_bank_prefers_exact_exam_id() {
        let banks = vec![bank("demo-math", 50), bank("math", 10)];
        assert_eq!(
            match_bank("demo/math.json", &banks).unwrap().exam_id,
            "math"
        );
    }

    #[test]
    fn match_bank_falls_back_to_full_path() {
        let banks = vec![bank("demo-math", 50)];
        assert_eq!(
            match_bank("demo/math.json", &banks).unwrap().exam_id,
            "demo-math"
        );
    }

    #[test]
    fn match_bank_returns_none_when_missing() {
        assert!(match_bank("nope.json", &[bank("math", 10)]).is_none());
    }

    /// 回归：同一场次重复引用同一题库必须报错（会产生两份同名试卷）。
    #[test]
    fn rejects_duplicate_exam_in_same_session() {
        use crate::model::SessionExam;
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![
                SessionExam {
                    file: "demo/math.json".into(),
                    pick: Some(2),
                    difficulty_min: None,
                    difficulty_max: None,
                },
                SessionExam {
                    file: "demo/math.json".into(),
                    pick: Some(3),
                    difficulty_min: None,
                    difficulty_max: None,
                },
            ],
            sections: Vec::new(),
        };
        let err = validate_sessions(&[s]).unwrap_err();
        assert!(
            matches!(err, ContainerError::Format(ref m) if m.contains("重复引用")),
            "实际: {err}"
        );
    }

    /// 不同题库的同一场次应当允许。
    #[test]
    fn allows_distinct_exams_in_same_session() {
        use crate::model::SessionExam;
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![
                SessionExam {
                    file: "math.json".into(),
                    pick: None,
                    difficulty_min: None,
                    difficulty_max: None,
                },
                SessionExam {
                    file: "english.json".into(),
                    pick: None,
                    difficulty_min: None,
                    difficulty_max: None,
                },
            ],
            sections: Vec::new(),
        };
        assert!(validate_sessions(&[s]).is_ok());
    }

    /// 场次没有任何科目应当报错。
    #[test]
    fn rejects_session_without_exams() {
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![],
            sections: Vec::new(),
        };
        assert!(validate_sessions(&[s]).is_err());
    }

    /// 时间窗重叠但**学生无交集** → 合法（同一场次分两个班），只警告。
    #[test]
    fn overlapping_windows_without_shared_students_is_ok() {
        use crate::model::SessionExam;
        let mk = |id: u32, start: &str, end: &str, students: Vec<u64>| Session {
            session_id: id,
            start: start.into(),
            end: end.into(),
            students,
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let a = mk(
            1,
            "2026-12-20T09:00:00+08:00",
            "2026-12-20T11:00:00+08:00",
            vec![1, 2],
        );
        let b = mk(
            2,
            "2026-12-20T10:00:00+08:00",
            "2026-12-20T12:00:00+08:00",
            vec![3, 4],
        );
        assert!(
            validate_sessions(&[a, b]).is_ok(),
            "学生无交集的重叠是合法分班，应只警告"
        );
    }

    /// **P0 回归**：不同场次引用同一题库时，pick 必须互不干扰。
    ///
    /// 早期实现用全局 exam_id→pick 映射并取 max，导致场次 1 设 2 题
    /// 被场次 2 的 5 题覆盖（实测：清单要求 2 题，实际抽出 5 题）。
    #[test]
    fn picks_are_isolated_per_session() {
        use crate::model::SessionExam;
        let banks = vec![bank("math", 50)];
        // 注意：必须用常量 SALT，因为下面的 unlock() 辅助函数内部用的是它。
        let salt = SALT;
        // 场次 1 抽 2 题，场次 2 抽 5 题，引用同一题库。
        // 学生不同、时间窗不重叠，避免触发其他校验。
        let s1 = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1001],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: Some(2),
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let s2 = Session {
            session_id: 2,
            start: "2026-12-20T14:00:00+08:00".into(),
            end: "2026-12-20T16:00:00+08:00".into(),
            students: vec![2002],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: Some(5),
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let payload = build_payload(&master(), &banks, &[s1, s2], salt, kdf(), true).unwrap();

        let u1 = unlock(&payload, 1001, 1).unwrap().expect("场次1应解锁");
        let d1 = decrypt_data(&u1.session_secret, salt, &u1.data_ct).unwrap();
        assert_eq!(
            d1.pick_for("math", 0),
            2,
            "场次1 必须抽 2 题，不能被场次2 的 5 题污染"
        );

        let u2 = unlock(&payload, 2002, 2).unwrap().expect("场次2应解锁");
        let d2 = decrypt_data(&u2.session_secret, salt, &u2.data_ct).unwrap();
        assert_eq!(d2.pick_for("math", 0), 5, "场次2 必须抽 5 题");
    }

    /// **回归**：时间窗重叠且**同一学生**在两场 → 必须报错。
    ///
    /// 客户端只能取 session_id 最小的一场，学生既无法选择也不知道，
    /// 这是配置歧义，不该让学生承担。
    #[test]
    fn overlapping_windows_with_shared_student_is_error() {
        use crate::model::SessionExam;
        let mk = |id: u32, start: &str, end: &str| Session {
            session_id: id,
            start: start.into(),
            end: end.into(),
            students: vec![2021001],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let a = mk(1, "2026-12-20T09:00:00+08:00", "2026-12-20T11:00:00+08:00");
        let b = mk(2, "2026-12-20T10:00:00+08:00", "2026-12-20T12:00:00+08:00");
        let err = validate_sessions(&[a, b]).unwrap_err();
        assert!(
            matches!(err, ContainerError::Format(ref m) if m.contains("同时在两场")),
            "实际: {err}"
        );
    }

    /// 学号为 0 必须报错（正整数约束）。
    #[test]
    fn rejects_zero_student_id() {
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![0],
            exams: vec![crate::model::SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let err = validate_sessions(&[s]).unwrap_err();
        assert!(
            matches!(err, ContainerError::Format(ref m) if m.contains("必须是正整数")),
            "实际: {err}"
        );
    }

    /// 学号可以超过 i32::MAX（真实学号常为 12 位）。
    #[test]
    fn allows_student_id_above_i32_max() {
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![202312345678],
            exams: vec![crate::model::SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(validate_sessions(&[s]).is_ok(), "12 位学号应当被接受");
    }

    #[test]
    fn rejects_reversed_time_window() {
        let s = Session {
            session_id: 1,
            start: "2026-12-20T11:00:00+08:00".into(),
            end: "2026-12-20T09:00:00+08:00".into(),
            students: vec![1],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(validate_sessions(&[s]).is_err(), "时间倒挂必须报错");
    }

    #[test]
    fn rejects_duplicate_students() {
        let s = Session {
            session_id: 1,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![2021001, 2021001],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(validate_sessions(&[s]).is_err(), "重复学号必须报错");
    }

    #[test]
    fn rejects_duplicate_session_ids() {
        let mk = |id: u32| Session {
            session_id: id,
            start: "2026-12-20T09:00:00+08:00".into(),
            end: "2026-12-20T11:00:00+08:00".into(),
            students: vec![1],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(validate_sessions(&[mk(1), mk(1)]).is_err());
        // 注意：两场用**不同学生**，否则会因时间窗重叠+学生交集而报错，
        // 掩盖这里真正要测的"场次编号重复"。
        let a = Session {
            session_id: 1,
            students: vec![1],
            ..mk(1)
        };
        let b = Session {
            session_id: 2,
            students: vec![2],
            ..mk(1)
        };
        assert!(validate_sessions(&[a, b]).is_ok());
    }

    #[test]
    fn rejects_unparseable_time() {
        let s = Session {
            session_id: 1,
            start: "tomorrow".into(),
            end: "next week".into(),
            students: vec![1],
            exams: vec![SessionExam {
                file: "math.json".into(),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        assert!(validate_sessions(&[s]).is_err());
    }

    #[test]
    fn parse_rfc3339_handles_offsets() {
        let a = crate::timegate::parse_rfc3339("2026-12-20T09:00:00+08:00").unwrap();
        let b = crate::timegate::parse_rfc3339("2026-12-20T01:00:00Z").unwrap();
        assert_eq!(a, b);
        assert_eq!(
            crate::timegate::parse_rfc3339("1970-01-01T00:00:00Z"),
            Some(0)
        );
    }

    #[test]
    fn resolve_exam_key_normalizes() {
        assert_eq!(resolve_exam_key("demo/math.json"), "math");
        assert_eq!(resolve_exam_key("math.json"), "math");
    }
}
