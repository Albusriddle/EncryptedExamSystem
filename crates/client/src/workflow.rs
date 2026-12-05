//! 解锁主干流程。**GUI 与 CLI 共用**，不依赖任何 UI 代码。
//!
//! 抽出来的目的有三个：
//!
//! 1. GUI 只是 `thread::spawn(move || unlock_with_pin(...))`，不必重复实现流程；
//! 2. 可以脱离 UI 直接测试（`scripts/verify-embed.sh` 走的就是 CLI 路径）；
//! 3. 顺序被固化在这里，**时间门禁一定在派生入场密钥之前**，不会因为
//!    某个界面的疏忽而跳过。

use anyhow::{Context, Result};
use common::container::{self, Header};
use common::crypto;
use common::picker::{self, Paper};
use common::timegate::{self, SessionWindow, decide_session};

use crate::keys;

/// 解锁参数。
#[derive(Debug, Clone, Default)]
pub struct UnlockOpts {
    /// 自解压包路径；`None` 表示读自身。
    pub package: Option<String>,
    /// 从文件读取主密钥（master 本身不允许进命令行）。
    pub master_file: Option<String>,
    /// 教师开考时下发的 **K_manifest** 文件路径（64 位 hex，不是 master）。
    ///
    /// 仅用于 `exam-builder --no-embed-key` 打的包：包内没有密钥，学生端
    /// 需要教师现场下发的密钥才能解 header。默认嵌入路径不受影响。
    pub kmanifest_file: Option<String>,
    /// 在门禁通过后进一步指定场次（**不能**绕过时间窗）。
    pub session: Option<u32>,
    /// 跳过时间门禁（仅 debug 构建有效，见 `main.rs` 的 cfg 处理）。
    pub skip_time_gate: bool,
}

/// 密钥来源，用于给用户准确的模式提示。
///
/// 早期实现只看"编译期是否内嵌"，导致 v3 包内嵌密钥时仍显示
/// "开发模式（密钥由命令行提供）"——与事实不符。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// 包（payload 密钥区）里带的，学生零配置
    Package,
    /// 编译期嵌入 client 二进制
    Binary,
    /// 教师开考时下发的 K_manifest 文件（`--kmanifest-file` / `EXAM_KMANIFEST` /
    /// 包同目录的 `kmanifest.txt`）。只用于 `--no-embed-key` 包。
    KeyFile,
    /// 命令行/环境变量提供（开发调试）
    Master,
}

impl KeySource {
    pub fn describe(self) -> &'static str {
        match self {
            KeySource::Package => "正式（密钥随包分发）",
            KeySource::Binary => "正式（密钥编译进程序）",
            KeySource::KeyFile => "正式（教师下发的 K_manifest 文件）",
            KeySource::Master => "开发（密钥由命令行提供）",
        }
    }
}

/// 解锁成功后的全部结果。CLI 打印它，GUI 渲染它。
#[derive(Debug, Clone)]
pub struct Unlocked {
    pub student_id: u64,
    pub session_id: u32,
    /// 场次起止（原始 RFC3339 字符串，便于原样展示）
    pub start: String,
    pub end: String,
    /// 场次结束时刻（Unix 秒）。GUI 用它判断"到点收卷"。
    pub end_unix: u64,
    /// 网络时间信息；跳过门禁时为 `None`
    pub net: Option<timegate::NetworkTime>,
    pub paper: Paper,
    /// 密钥来源（决定 UI 显示"正式/开发"模式）
    pub key_source: KeySource,
    /// K_manifest：答题卡加密用（它本来就嵌在包里，不构成新暴露）
    pub k_manifest: [u8; 32],
    /// 学生交卷后是否可免授权回看（教师端始终可 review-paper）。
    pub student_review: common::model::StudentReviewPolicy,
    /// 包策略：是否启用「窗口捕获排除」（防截屏/录屏）。
    ///
    /// 旧包没有该字段时按 true 解析（见 `container::Header`）；学生端需 v1.11+
    /// 才真正生效——旧学生端会忽略它。
    pub capture_guard: bool,
}

/// 完整解锁流程。
///
/// 顺序不可调换：
/// ```text
/// 读 payload → 解 header → 【时间门禁】 → 解锁信封 → 解密题库 → 确定性抽题
/// ```
/// 统一 PIN 输入：去空格；1–5 位纯数字左补 0；其它原样。
fn normalize_pin(raw: &str) -> String {
    let t = raw.trim();
    if (1..=5).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit()) {
        format!("{t:0>6}")
    } else {
        t.to_string()
    }
}

/// 带每生 PIN 的解锁；`pin=None` 等价于旧包（只凭学号）。
pub fn unlock_with_pin(student_id: u64, pin: Option<&str>, opts: &UnlockOpts) -> Result<Unlocked> {
    // Excel/CSV 会把 028879 显示成 28879；这里统一按 6 位数字补前导 0。
    let pin = pin.map(normalize_pin).filter(|p| !p.is_empty());
    if let Some(p) = pin.as_deref() {
        anyhow::ensure!(
            p.len() == 6 && p.bytes().all(|b| b.is_ascii_digit()),
            "PIN 格式不正确：请输入 6 位数字（不足 6 位会自动补 0）"
        );
    }

    // 1. 读自身 payload。
    let exe_path = match &opts.package {
        Some(p) => p.clone(),
        None => crate::paths::executable_path()
            .context("获取考试包路径")?
            .to_string_lossy()
            .into_owned(),
    };
    let bytes = std::fs::read(&exe_path).with_context(|| format!("读取 {exe_path}"))?;
    let payload = container::extract_payload(&bytes)
        .context("未找到内嵌 payload。请用 --package 指向 builder 生成的 exe")?;

    // 2. 解 header。密钥优先级见 resolve_manifest_key。
    let (k_manifest, key_source) = resolve_manifest_key(payload, opts)?;
    let (header, blob_area) = container::parse_header(payload, &k_manifest)
        .context("解析 header 失败（密钥不匹配？）")?;
    let salt = hex::decode(&header.salt).context("header.salt hex 解码")?;

    // 3. 【时间门禁】必须在派生入场密钥之前。
    let (session_id, net) = run_time_gate(&header, opts)?;
    let session = header
        .sessions
        .iter()
        .find(|s| s.session_id == session_id)
        .with_context(|| format!("内部错误：门禁返回了不存在的场次 {session_id}"))?;

    // 4. 解锁：Argon2id(学号, 场次, salt) → tag → 信封。
    let first = container::try_unlock_session_with_pin(
        session,
        &header,
        blob_area,
        student_id,
        &salt,
        pin.as_deref(),
    )
    .context("解锁失败（包损坏或 KDF 参数异常）")?;
    let mut unlocked = first;
    if unlocked.is_none() {
        // 显式指定 --session 时**不能**静默回退到其它场次：CLI/自动化验收里
        // 「指定了 A 却解锁了 B」是语义错误，也会让脚本误以为指定生效（C-P3-8）。
        // GUI（session=None）保留回退：重叠场次按时间窗取的一场可能不在该生名单里。
        if let Some(wanted) = opts.session {
            anyhow::bail!(
                "已显式指定 --session {wanted}，但学号 {student_id} 不在该场名单中\
                 （或该场不在时间窗内）。显式场次不会自动回退到其它场次；\
                 请核对场次/学号，或去掉 --session 让系统按时间窗自动选择。"
            );
        }
        // 重叠场次无交集时 decide_session 会取最小 session_id；若该场没有
        // 这个学生，继续尝试其他仍在时间窗内的场次。门禁已在前面执行。
        let strict_windows: Vec<SessionWindow> = if net.is_some() {
            session_windows_strict(&header.sessions)?
        } else {
            Vec::new()
        };
        for other in &header.sessions {
            if other.session_id == session_id {
                continue;
            }
            if let Some(n) = &net
                && timegate::decide_session(&strict_windows, Some(other.session_id), n.unix)
                    .is_err()
            {
                continue;
            }
            if let Some(found) = container::try_unlock_session_with_pin(
                other,
                &header,
                blob_area,
                student_id,
                &salt,
                pin.as_deref(),
            )
            .context("解锁失败（包损坏或 KDF 参数异常）")?
            {
                unlocked = Some(found);
                break;
            }
        }
    }
    let unlocked = unlocked.with_context(|| login_failure_message(student_id, session_id))?;

    // 5. 解密题库。
    let data = container::decrypt_data(&unlocked.session_secret, &salt, &unlocked.data_ct)
        .context("解密题库失败")?;

    // 6. 确定性抽题。
    let paper = if unlocked.sections.is_empty() {
        picker::generate_paper_ranged(
            student_id,
            unlocked.session_id,
            &salt,
            &data.banks,
            |exam_id, fallback| (data.pick_for(exam_id, fallback), data.range_for(exam_id)),
        )
        .context("抽题失败")?
    } else if unlocked.sections.iter().any(|s| !s.parts.is_empty()) {
        picker::generate_paper_parts(
            student_id,
            unlocked.session_id,
            &salt,
            &data.banks,
            &unlocked.sections,
        )
        .context("大题部分抽题失败")?
    } else {
        picker::generate_paper_sections(
            student_id,
            unlocked.session_id,
            &salt,
            &data.banks,
            &unlocked.sections,
        )
        .context("大题抽题失败")?
    };

    // 结束时刻必须能解析：validate_sessions 已经保证过，这里再兜一次，
    // 因为"到点自动收卷"依赖它——解析不出来就永远不收盘了。
    // 运行期用**严格**入口（必须带时区偏移）：header 可被重加密（R-04），
    // 宽松解析会把无偏移时间当 UTC，UTC+8 考场整体偏 8 小时且不报错（S-P2-1）。
    // 复用 `parse_session_window`：错误里带场次号与具体原因，旧包（v6/v7）
    // 合法时间都带 `+08:00`，不会误伤。
    let (_, end_unix) =
        container::parse_session_window(unlocked.session_id, &unlocked.start, &unlocked.end)
            .map_err(|e| anyhow::anyhow!("场次结束时间非法：{e}"))?;

    Ok(Unlocked {
        student_id,
        session_id: unlocked.session_id,
        start: unlocked.start.clone(),
        end: unlocked.end.clone(),
        end_unix,
        net,
        paper,
        key_source,
        k_manifest,
        student_review: header.student_review,
        capture_guard: header.capture_guard,
    })
}

/// 登录失败（学号/PIN 对不上或不在名单）时给学生看的文案。
///
/// 旧文案是教师口吻（「确认 exe 与 PIN 表来自同一次打包」）：学生不知道下一步做什么。
/// 必须同时给**学生**的下一步（举手找监考）与**监考**的核对建议。
fn login_failure_message(student_id: u64, session_id: u32) -> String {
    format!(
        "学号或 PIN 不正确，或学号 {student_id} 不在场次 {session_id} 的名单中。\n\
         请举手让监考老师核对名单与 PIN；监考可确认学生端 exe 与 PIN 表来自同一次打包。"
    )
}

/// 执行时间门禁，返回 (场次编号, 网络时间信息)。
fn fallback_network_time() -> anyhow::Result<timegate::NetworkTime> {
    // 默认三源由 `common::timegate` 统一提供：服务端启动校验用的是同一份，
    // 各写一份会让两端的取时口径悄悄分叉。
    let sources = timegate::default_sources();
    timegate::fetch_network_time_with_policy(
        &sources,
        timegate::FetchPolicy {
            min_sources: 2,
            max_spread: 60,
            rounds: 2,
        },
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "无法获取可信的网络时间：{e}\n\
             已自动重试一次仍失败。请再点一次【开始考试】，或改用手机热点。\n\
             为避免误判，本系统在取时失败时**拒绝解锁**。"
        )
    })
}

/// 严格解析 header 里每个场次的时间窗（运行期口径，S-P2-1）。
///
/// 为什么不能用 `timegate::parse_rfc3339`：宽松版把「没有时区偏移」的时间当 UTC。
/// 包内 header 可被重加密（R-04），运行期必须与网页服务端（`container::parse_session_window`）
/// 同一口径：无偏移/非法格式一律拒绝，报错里带场次号（老师才知道说的是哪一场）。
fn session_windows_strict(sessions: &[container::SessionHeader]) -> Result<Vec<SessionWindow>> {
    sessions
        .iter()
        .map(|s| {
            container::parse_session_window(s.session_id, &s.start, &s.end)
                .map(|(start, end)| SessionWindow {
                    session_id: s.session_id,
                    start,
                    end,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))
        })
        .collect()
}

fn run_time_gate(
    header: &Header,
    opts: &UnlockOpts,
) -> Result<(u32, Option<timegate::NetworkTime>)> {
    let windows = session_windows_strict(&header.sessions)?;

    #[cfg(debug_assertions)]
    if opts.skip_time_gate {
        eprintln!("⚠⚠⚠ 警告：已跳过时间门禁，仅限 debug 调试！⚠⚠⚠");
        let sid = match opts.session {
            Some(id) => id,
            None => windows
                .first()
                .map(|w| w.session_id)
                .context("包内没有场次")?,
        };
        return Ok((sid, None));
    }
    #[cfg(not(debug_assertions))]
    let _ = opts.skip_time_gate; // release 下没有这个开关

    let net = match header.time.mode.as_str() {
        "off" => fallback_network_time()?,
        "prefer" => match timegate::fetch_signed_time(&header.time) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("⚠ 签名时间令牌失败（回退 HTTPS Date）：{e}");
                fallback_network_time()?
            }
        },
        "require" => timegate::fetch_signed_time(&header.time).map_err(|e| {
            anyhow::anyhow!(
                "无法获取签名时间令牌：{e}\n\
                 本场要求必须验证时间令牌，已拒绝开考。"
            )
        })?,
        other => {
            return Err(anyhow::anyhow!(
                "包内时间令牌配置无效（mode={other}），拒绝开考。"
            ));
        }
    };

    let decision =
        decide_session(&windows, opts.session, net.unix).map_err(|e| anyhow::anyhow!("{e}"))?;
    if decision.overlapped {
        eprintln!(
            "⚠ 注意：有多个场次时间窗重叠，已取 session_id 最小的一场（#{}）。",
            decision.session_id
        );
    }
    Ok((decision.session_id, Some(net)))
}

/// 选项序号：A-Z，超过 26 个改用数字。
///
/// 原先用 `(b'A' + j.min(25))`，第 26 个之后全部显示为 Z，
/// 学生无法区分（实测：opt25 到 opt29 都是 `Z.`）。
pub fn option_label(j: usize) -> String {
    common::model::option_label(j)
}

/// 同目录密钥文件名：教师开考时把 `kmanifest.txt` 与考试包放在一起，学生双击即可用。
///
/// 只在「包内没有内嵌密钥、且没有显式来源」时才自动读取——默认嵌入路径完全不受影响。
pub const KMANIFEST_FILE_NAME: &str = "kmanifest.txt";

/// 解析 64 位 hex 的 **K_manifest**（不是 master，也不是 PIN 表）。
///
/// 错误只说明"哪里不对"，**绝不回显内容**：K_manifest 虽不是 master，但能解本场
/// 题干与答题卡，不能进日志/错误信息。
pub fn parse_kmanifest_hex(raw: &str) -> Result<[u8; 32]> {
    let text = raw.trim();
    if text.is_empty() {
        anyhow::bail!(
            "K_manifest 内容为空：kmanifest.txt 里应是 64 位十六进制\
             （由 exam-builder --emit-keyfile 生成）"
        );
    }
    if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!(
            "K_manifest 不是合法十六进制：应为 64 位 0-9/a-f（当前 {} 位）。\
             如果这是 master，请改用 --master-file——本参数要的是 K_manifest",
            text.len()
        );
    }
    if text.len() != 64 {
        anyhow::bail!(
            "K_manifest 长度不对：应为 64 位十六进制（32 字节），实际 {} 位。\
             请让监考用 exam-builder --emit-keyfile 重新导出",
            text.len()
        );
    }
    let bytes = hex::decode(text).context("K_manifest hex 解码失败")?;
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("K_manifest 长度不是 32 字节"))?;
    Ok(array)
}

/// 一个「外部 K_manifest 来源」：已解析的密钥 + 给人看的描述（文件路径/变量名）。
///
/// 描述会进错误信息（用于区分"哪个来源和哪个来源不一致"），但不含密钥内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCandidate {
    pub key: [u8; 32],
    pub label: String,
}

/// master 的来源：决定「与包内嵌 K_manifest 不一致」时是硬失败还是忽略。
///
/// 只有显式 `--master-file` 才是教师的明确意图；环境变量可能是机房镜像、
/// 上一位考生或 CI 残留（P2：考场里学生双击打不开的常见原因之一）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterOrigin {
    /// 显式 `--master-file`：意图明确，不一致必须硬失败。
    ExplicitFile,
    /// 环境变量 `EXAM_MASTER`：可能是残留值；包内已内嵌密钥时不一致只警告并忽略。
    Environment,
}

/// 一个已派生好的 master 候选（不是 master 本身，见 [`KeyMaterial`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MasterCandidate {
    pub key: [u8; 32],
    /// 给人看的来源描述（会进错误信息，不含密钥内容）。
    pub label: &'static str,
    pub origin: MasterOrigin,
}

/// 决定用哪把密钥所需的全部材料（纯数据，便于单测）。
///
/// `master` 是**已经派生好的 K_manifest**（`HKDF(master, "", "manifest")`），
/// 不是 master 本身——解析 master 的 I/O 在调用方完成。
#[derive(Debug, Default, Clone)]
pub struct KeyMaterial {
    /// 包内嵌的 K_manifest（默认路径）。
    pub package: Option<[u8; 32]>,
    /// `--kmanifest-file` 读出的值。
    pub explicit: Option<KeyCandidate>,
    /// `EXAM_KMANIFEST` 读出的值。
    pub env: Option<KeyCandidate>,
    /// 包同目录 `kmanifest.txt` 读出的值（仅包内无密钥且无显式来源时才会填）。
    pub same_dir: Option<KeyCandidate>,
    /// 编译期嵌入的 K_manifest（自定义构建）。
    pub compiled: Option<[u8; 32]>,
    /// 已派生好的 master 候选（开发调试），带来源信息。
    pub master: Option<MasterCandidate>,
}

/// 缺密钥时的可操作提示。
///
/// 文案是**学生可见**的：必须同时出现 `kmanifest.txt` 与 `--kmanifest-file`，
/// 否则学生只会看到"缺密钥"却不知道下一步做什么。
pub fn missing_key_hint() -> anyhow::Error {
    anyhow::anyhow!(
        "本考试包未内置密钥：请把监考下发的 kmanifest.txt 放到本程序同目录，\
         或用 --kmanifest-file 指定（机房脚本可用环境变量 EXAM_KMANIFEST）。\n\
         开发调试才用 --master-file / EXAM_MASTER 提供 master——不要把 master 分发给学生。"
    )
}

fn ensure_same(a: [u8; 32], b: [u8; 32], msg: String) -> Result<()> {
    anyhow::ensure!(a == b, "{msg}");
    Ok(())
}

/// 纯函数：按优先级选定内置来源；返回 `None` 表示需要回退到 master。
///
/// 优先级（与 SPEC 一致）：
/// 1. 包内嵌 key（默认；与显式/编译期来源同时存在时必须一致）；
/// 2. `--kmanifest-file` → `EXAM_KMANIFEST` → 同目录 `kmanifest.txt`（多个来源必须一致）；
/// 3. 编译期嵌入 key；
/// 4. 交给调用方回退 master（开发调试）。
pub fn resolve_from_material(m: &KeyMaterial) -> Result<([u8; 32], KeySource)> {
    // 1) 包内嵌优先：学生双击即用。显式来源只做"一致性核对"（防止拿错包/密钥）。
    if let Some(package) = m.package {
        for cand in [m.explicit.as_ref(), m.env.as_ref()].into_iter().flatten() {
            ensure_same(
                cand.key,
                package,
                format!(
                    "{} 与包内嵌的 K_manifest 不一致（可能拿错了包或密钥）；\
                     若这是 master，请改用 --master-file",
                    cand.label
                ),
            )?;
        }
        if let Some(compiled) = m.compiled {
            ensure_same(
                compiled,
                package,
                "编译期嵌入的 K_manifest 与包内嵌的不一致（可能是用另一场考试的 client 打开本包）"
                    .into(),
            )?;
        }
        if let Some(master) = m.master {
            match master.origin {
                MasterOrigin::ExplicitFile => ensure_same(
                    master.key,
                    package,
                    format!(
                        "{} 与包内嵌的 K_manifest 不匹配（可能拿错了包或密钥）",
                        master.label
                    ),
                )?,
                // 环境变量与包内嵌密钥不一致仍然**硬失败**：这是「拿错了包/密钥」的
                // 唯一信号（CI 的 e2e 把它当安全回归断言）。但错误文案必须告诉现场
                // 怎么做——机房里最常见的原因是镜像/上一位考生留下的 EXAM_MASTER。
                MasterOrigin::Environment => ensure_same(
                    master.key,
                    package,
                    "环境变量 EXAM_MASTER 与包内嵌的 K_manifest 不匹配（机房里常见原因是\
                     镜像/上一位考生残留）：请在命令行执行 `set EXAM_MASTER=`（PowerShell：\
                     `Remove-Item Env:EXAM_MASTER`）后重试；学生双击运行时不需要这个变量。"
                        .into(),
                )?,
            }
        }
        return Ok((package, KeySource::Package));
    }

    // 2) 包内没有 key：按显式 → 环境变量 → 同目录 的顺序取第一个，其余必须一致。
    let mut chosen: Option<KeyCandidate> = None;
    for cand in [m.explicit.as_ref(), m.env.as_ref(), m.same_dir.as_ref()]
        .into_iter()
        .flatten()
    {
        match &chosen {
            None => chosen = Some(cand.clone()),
            Some(prev) => ensure_same(
                cand.key,
                prev.key,
                format!(
                    "K_manifest 来源不一致：{} 与 {} 内容不同；\
                     请只保留一份正确的密钥（或删掉过期的 kmanifest.txt）",
                    prev.label, cand.label
                ),
            )?,
        }
    }
    if let Some(cand) = chosen {
        if let Some(compiled) = m.compiled {
            ensure_same(
                compiled,
                cand.key,
                format!(
                    "编译期嵌入的 K_manifest 与 {} 不一致（可能拿错了包或密钥）",
                    cand.label
                ),
            )?;
        }
        if let Some(master) = m.master {
            ensure_same(
                master.key,
                cand.key,
                format!(
                    "{} 与 {} 不匹配（可能拿错了包或密钥）",
                    master.label, cand.label
                ),
            )?;
        }
        return Ok((cand.key, KeySource::KeyFile));
    }

    // 3) 编译期嵌入（自定义构建）。
    if let Some(compiled) = m.compiled {
        if let Some(master) = m.master {
            ensure_same(
                master.key,
                compiled,
                format!(
                    "{} 与编译期嵌入的 K_manifest 不匹配（可能拿错了包或密钥）",
                    master.label
                ),
            )?;
        }
        return Ok((compiled, KeySource::Binary));
    }

    // 4) master（开发调试）。
    if let Some(master) = m.master {
        return Ok((master.key, KeySource::Master));
    }
    Err(missing_key_hint())
}

/// 读 `--kmanifest-file` 指向的文件。
fn read_kmanifest_file(path: &str) -> Result<KeyCandidate> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "读取 K_manifest 文件失败：{path}\n\
             请确认监考下发的文件路径正确、文件未被杀毒软件隔离"
        )
    })?;
    let key =
        parse_kmanifest_hex(&text).with_context(|| format!("K_manifest 文件不可用：{path}"))?;
    Ok(KeyCandidate {
        key,
        label: format!("--kmanifest-file（{path}）"),
    })
}

/// 读 `EXAM_KMANIFEST`。未设置返回 `None`；设为空串视为错误（不静默）。
fn env_kmanifest() -> Result<Option<KeyCandidate>> {
    match std::env::var("EXAM_KMANIFEST") {
        Err(_) => Ok(None),
        Ok(raw) if raw.trim().is_empty() => {
            anyhow::bail!(
                "环境变量 EXAM_KMANIFEST 为空：应为 64 位十六进制 K_manifest（不是 master）"
            )
        }
        Ok(raw) => {
            let key = parse_kmanifest_hex(&raw).context("环境变量 EXAM_KMANIFEST 格式不正确")?;
            Ok(Some(KeyCandidate {
                key,
                label: "EXAM_KMANIFEST".into(),
            }))
        }
    }
}

/// 考试包所在目录（用于同目录 `kmanifest.txt` 发现）。
fn package_path(opts: &UnlockOpts) -> Result<std::path::PathBuf> {
    match &opts.package {
        Some(p) => Ok(std::path::PathBuf::from(p)),
        None => crate::paths::executable_path().context("获取考试包路径"),
    }
}

/// 同目录 `kmanifest.txt`（存在才读；读到坏文件必须报错，不能静默跳过）。
fn same_dir_kmanifest(opts: &UnlockOpts) -> Result<Option<KeyCandidate>> {
    let path = package_path(opts)?;
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let candidate = dir.join(KMANIFEST_FILE_NAME);
    if !candidate.is_file() {
        return Ok(None);
    }
    let key = read_kmanifest_file(&candidate.to_string_lossy())
        .with_context(|| "同目录 kmanifest.txt 不可用")?;
    Ok(Some(KeyCandidate {
        key: key.key,
        label: format!("同目录 {}", candidate.display()),
    }))
}

/// 取解 header 用的 K_manifest。
///
/// 优先级：包内嵌 →（`--kmanifest-file` / `EXAM_KMANIFEST` / 同目录 `kmanifest.txt`）
/// → 编译期嵌入 → master（开发调试）。多个来源同时存在时必须一致。
///
/// 为什么默认仍是「包内嵌」：学生双击就能用，不需要任何密钥文件。
/// `--no-embed-key` 包才走教师现场下发密钥这条路（本函数第二部分）。
pub fn resolve_manifest_key(payload: &[u8], opts: &UnlockOpts) -> Result<([u8; 32], KeySource)> {
    let package = container::embedded_k_manifest(payload)?;

    // 只有显式给了参数/环境变量才读文件：默认路径不该碰磁盘上的其它文件。
    let explicit = match opts.kmanifest_file.as_deref() {
        Some(path) => Some(read_kmanifest_file(path)?),
        None => None,
    };
    let env = env_kmanifest()?;
    // 同目录发现：仅当包内没有 key、且用户没有给显式来源（SPEC 契约）。
    let same_dir = if package.is_none() && explicit.is_none() && env.is_none() {
        same_dir_kmanifest(opts)?
    } else {
        None
    };

    // master 只作开发调试/一致性核对；解析失败时按既有语义处理：
    // 显式 --master-file 失败 → 硬错误（意图失败必须暴露）；
    // 环境变量 EXAM_MASTER 失败 → 警告后忽略（机房可能残留上一位考生的垃圾值）。
    let master: Option<MasterCandidate> = if let Some(path) = opts.master_file.as_deref() {
        let given = read_master_arg(Some(path))
            .with_context(|| format!("--master-file 无法使用（{path}）"))?;
        Some(MasterCandidate {
            key: container::manifest_key(&given),
            label: "显式传入的 master",
            origin: MasterOrigin::ExplicitFile,
        })
    } else if std::env::var("EXAM_MASTER").is_ok() {
        match read_master_arg(None) {
            Ok(given) => Some(MasterCandidate {
                key: container::manifest_key(&given),
                label: "环境变量 EXAM_MASTER",
                origin: MasterOrigin::Environment,
            }),
            Err(e) => {
                eprintln!("⚠ 已忽略无法解析的 EXAM_MASTER（不影响本次解锁）：{e:#}");
                None
            }
        }
    } else {
        None
    };

    let material = KeyMaterial {
        package,
        explicit,
        env,
        same_dir,
        compiled: keys::embedded_manifest_key(),
        master,
    };
    resolve_from_material(&material)
}

/// 预判密钥来源（不需要真的解锁）。
///
/// GUI 在启动时就要知道该不该显示"开发模式"/"教师下发密钥"横幅——
/// 等到学生输完学号再显示就太晚了。
///
/// 这里只看"有没有来源"，不解析内容（解析留给真正解锁，错误更具体）；
/// 任何读取失败都返回 [`KeySource::Master`]（最保守：提示学生可能缺密钥）。
pub fn peek_key_source(opts: &UnlockOpts) -> KeySource {
    let path = match package_path(opts) {
        Ok(p) => p,
        Err(_) => return KeySource::Master,
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return KeySource::Master;
    };
    let Ok(payload) = container::extract_payload(&bytes) else {
        return KeySource::Master;
    };
    match container::embedded_k_manifest(payload) {
        Ok(Some(_)) => KeySource::Package,
        Ok(None) => {
            let has_explicit = opts.kmanifest_file.is_some();
            let has_env = std::env::var("EXAM_KMANIFEST").is_ok_and(|v| !v.trim().is_empty());
            let has_same_dir = path
                .parent()
                .map(|dir| dir.join(KMANIFEST_FILE_NAME).is_file())
                .unwrap_or(false);
            if has_explicit || has_env || has_same_dir {
                KeySource::KeyFile
            } else if keys::is_embedded() {
                KeySource::Binary
            } else {
                KeySource::Master
            }
        }
        Err(_) => KeySource::Master,
    }
}

/// 把参数解析成 master。`master_file` 存在时读文件。
fn read_master_arg(master_file: Option<&str>) -> Result<[u8; 32]> {
    let hex = if let Some(path) = master_file {
        std::fs::read_to_string(path)
            .with_context(|| format!("读取密钥文件 {path}"))?
            .trim()
            .to_string()
    } else if let Ok(v) = std::env::var("EXAM_MASTER") {
        if v.trim().is_empty() {
            anyhow::bail!("环境变量 EXAM_MASTER 为空");
        }
        v.trim().to_string()
    } else {
        anyhow::bail!(
            "缺少密钥：本包未内嵌密钥，且未提供 master。\n\
             请用 --master-file 或环境变量 EXAM_MASTER 提供（master 不进入命令行）。"
        );
    };
    let m = crypto::master_from_hex(&hex).context("解析主密钥")?;
    Ok(*m)
}

/// 离场次结束还剩多少秒（已结束返回 0）。
///
/// 单独抽出来是为了能脱离 GUI 测边界：`now == end` 必须算"已结束"。
pub fn remaining_secs(now: u64, end: u64) -> u64 {
    end.saturating_sub(now)
}

/// 是否已到/超过结束时刻。
pub fn is_expired(now: u64, end: u64) -> bool {
    now >= end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_is_left_padded_and_trimmed() {
        assert_eq!(normalize_pin(" 11125 "), "011125");
        assert_eq!(normalize_pin("028879"), "028879");
        assert_eq!(normalize_pin("550985"), "550985");
        assert_eq!(normalize_pin(""), "");
        assert_eq!(normalize_pin("1234567"), "1234567");
        assert_eq!(normalize_pin("abc123"), "abc123");
    }

    /// 收卷边界：now == end 必须算已结束（不能多给一秒）。
    #[test]
    fn expiry_boundary() {
        assert!(!is_expired(100, 200));
        assert!(!is_expired(199, 200));
        assert!(is_expired(200, 200), "到点即结束");
        assert!(is_expired(201, 200));
        assert_eq!(remaining_secs(100, 200), 100);
        assert_eq!(remaining_secs(200, 200), 0);
        assert_eq!(remaining_secs(300, 200), 0, "过期后不应下溢");
    }

    #[test]
    fn option_labels_are_unique_up_to_200() {
        let mut seen = std::collections::HashSet::new();
        for j in 0..200 {
            assert!(seen.insert(option_label(j)), "序号重复: j={j}");
        }
    }

    #[test]
    fn option_labels_a_to_z() {
        assert_eq!(option_label(0), "A");
        assert_eq!(option_label(25), "Z");
        assert_eq!(option_label(26), "27");
        assert_eq!(option_label(29), "30");
    }

    // ---------------------------------------------------------------- 密钥来源解析（B1）

    fn kb(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    fn cand(byte: u8, label: &str) -> KeyCandidate {
        KeyCandidate {
            key: kb(byte),
            label: label.to_string(),
        }
    }

    /// 显式 `--master-file` 来源的 master 候选（不一致时硬错）。
    fn explicit_master(byte: u8) -> MasterCandidate {
        MasterCandidate {
            key: kb(byte),
            label: "显式传入的 master",
            origin: MasterOrigin::ExplicitFile,
        }
    }

    /// 环境变量 `EXAM_MASTER` 来源的 master 候选（包内嵌密钥时不一致只警告）。
    fn env_master(byte: u8) -> MasterCandidate {
        MasterCandidate {
            key: kb(byte),
            label: "环境变量 EXAM_MASTER",
            origin: MasterOrigin::Environment,
        }
    }

    /// 造一个最小 payload：`EXAMPKG3 | version | header_len=0 | key_len | [key_area]`。
    ///
    /// `embedded_k_manifest()` 只解析到 key 区为止，不需要真的 header，足够测密钥来源。
    fn fake_payload(with_key: Option<&[u8; 32]>) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"EXAMPKG3");
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes()); // header_len
        match with_key {
            None => v.extend_from_slice(&0u32.to_le_bytes()),
            Some(k) => {
                let area = container::make_key_area(k);
                v.extend_from_slice(&(area.len() as u32).to_le_bytes());
                v.extend_from_slice(&area);
            }
        }
        v
    }

    /// 在 `target/` 下建测试目录（AGENTS §3：不用系统临时目录）。
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from("target")
            .join("kmanifest-tests")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 把 payload 伪装成一个自解压包文件（尾部 `payload_len + EXAMTAIL`）。
    fn write_package(dir: &std::path::Path, payload: &[u8]) -> std::path::PathBuf {
        let mut bytes = payload.to_vec();
        bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        bytes.extend_from_slice(b"EXAMTAIL");
        let path = dir.join("StudentClient.exe");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn hex_of(key: &[u8; 32]) -> String {
        key.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn opts_for(path: &std::path::Path) -> UnlockOpts {
        UnlockOpts {
            package: Some(path.display().to_string()),
            ..UnlockOpts::default()
        }
    }

    // ---- 纯解析 ----

    #[test]
    fn kmanifest_hex_accepts_64_hex_with_whitespace() {
        let text = format!("  \n{}\t\n ", "ab".repeat(32));
        let k = parse_kmanifest_hex(&text).expect("64 位 hex 应可解析");
        assert_eq!(k, kb(0xab));
    }

    #[test]
    fn kmanifest_hex_rejects_empty_short_and_non_hex() {
        let empty = parse_kmanifest_hex("   ").unwrap_err().to_string();
        assert!(empty.contains("为空"), "空内容要说明原因：{empty}");

        let short = parse_kmanifest_hex("abcd").unwrap_err().to_string();
        assert!(short.contains("长度"), "长度不对要说清：{short}");

        let non_hex = parse_kmanifest_hex(&"z".repeat(64))
            .unwrap_err()
            .to_string();
        assert!(
            non_hex.contains("十六进制"),
            "非 hex 要提示格式（并提示 master 用 --master-file）：{non_hex}"
        );
    }

    // ---- 纯解析决策 ----

    #[test]
    fn package_key_wins_and_ignores_same_dir() {
        let m = KeyMaterial {
            package: Some(kb(1)),
            same_dir: Some(cand(2, "同目录 kmanifest.txt")),
            ..KeyMaterial::default()
        };
        let (k, src) = resolve_from_material(&m).expect("包内密钥应可用");
        assert_eq!(k, kb(1));
        assert_eq!(src, KeySource::Package, "包内嵌优先，同目录文件应被忽略");
    }

    #[test]
    fn explicit_key_used_when_package_has_none() {
        let m = KeyMaterial {
            explicit: Some(cand(3, "--kmanifest-file（kmanifest.txt）")),
            ..KeyMaterial::default()
        };
        let (k, src) = resolve_from_material(&m).unwrap();
        assert_eq!(k, kb(3));
        assert_eq!(src, KeySource::KeyFile);
    }

    #[test]
    fn env_key_used_when_no_explicit() {
        let m = KeyMaterial {
            env: Some(cand(4, "EXAM_KMANIFEST")),
            ..KeyMaterial::default()
        };
        let (k, src) = resolve_from_material(&m).unwrap();
        assert_eq!(k, kb(4));
        assert_eq!(src, KeySource::KeyFile);
    }

    #[test]
    fn same_dir_key_used_last() {
        let m = KeyMaterial {
            same_dir: Some(cand(5, "同目录 kmanifest.txt")),
            ..KeyMaterial::default()
        };
        let (k, src) = resolve_from_material(&m).unwrap();
        assert_eq!(k, kb(5));
        assert_eq!(src, KeySource::KeyFile);
    }

    #[test]
    fn all_external_sources_agree_is_ok() {
        let m = KeyMaterial {
            explicit: Some(cand(6, "--kmanifest-file")),
            env: Some(cand(6, "EXAM_KMANIFEST")),
            same_dir: Some(cand(6, "同目录 kmanifest.txt")),
            ..KeyMaterial::default()
        };
        assert_eq!(resolve_from_material(&m).unwrap().0, kb(6));
    }

    #[test]
    fn conflicting_external_sources_are_rejected() {
        let m = KeyMaterial {
            explicit: Some(cand(6, "--kmanifest-file")),
            env: Some(cand(7, "EXAM_KMANIFEST")),
            ..KeyMaterial::default()
        };
        let err = resolve_from_material(&m).unwrap_err().to_string();
        assert!(
            err.contains("来源不一致"),
            "多个来源不一致必须直接报错：{err}"
        );
    }

    #[test]
    fn explicit_key_must_match_package() {
        let m = KeyMaterial {
            package: Some(kb(1)),
            explicit: Some(cand(2, "--kmanifest-file")),
            ..KeyMaterial::default()
        };
        let err = resolve_from_material(&m).unwrap_err().to_string();
        assert!(
            err.contains("不一致") && err.contains("--kmanifest-file"),
            "拿错密钥要指出是哪个来源：{err}"
        );
    }

    #[test]
    fn compiled_key_is_fallback() {
        let m = KeyMaterial {
            compiled: Some(kb(8)),
            ..KeyMaterial::default()
        };
        let (k, src) = resolve_from_material(&m).unwrap();
        assert_eq!(k, kb(8));
        assert_eq!(src, KeySource::Binary);
    }

    #[test]
    fn compiled_key_must_match_external_file() {
        let m = KeyMaterial {
            explicit: Some(cand(9, "--kmanifest-file")),
            compiled: Some(kb(10)),
            ..KeyMaterial::default()
        };
        let err = resolve_from_material(&m).unwrap_err().to_string();
        assert!(err.contains("编译期"), "要说明是编译期密钥不一致：{err}");
    }

    #[test]
    fn master_falls_back_last() {
        let m = KeyMaterial {
            master: Some(explicit_master(11)),
            ..KeyMaterial::default()
        };
        let (k, src) = resolve_from_material(&m).unwrap();
        assert_eq!(k, kb(11));
        assert_eq!(src, KeySource::Master);
    }

    #[test]
    fn master_must_match_package() {
        let m = KeyMaterial {
            package: Some(kb(1)),
            master: Some(explicit_master(2)),
            ..KeyMaterial::default()
        };
        let err = resolve_from_material(&m).unwrap_err().to_string();
        assert!(err.contains("不匹配"), "master 拿错包要报清楚：{err}");
    }

    /// 环境变量 EXAM_MASTER 与包内嵌密钥不一致必须**硬失败**（「拿错了包/密钥」的唯一信号；
    /// CI e2e 把它当安全回归断言），且错误文案要告诉现场怎么清除残留变量。
    #[test]
    fn env_master_mismatch_fails_and_tells_how_to_clear() {
        let m = KeyMaterial {
            package: Some(kb(1)),
            master: Some(env_master(2)),
            ..KeyMaterial::default()
        };
        let err = resolve_from_material(&m).unwrap_err().to_string();
        assert!(err.contains("不匹配"), "要说明拿错了包/密钥：{err}");
        assert!(
            err.contains("EXAM_MASTER") && (err.contains("Remove-Item") || err.contains("set ")),
            "要给现场可执行的清除方式：{err}"
        );
    }

    /// 环境变量与包内嵌密钥一致时也不应误报/不影响结果。
    #[test]
    fn env_master_match_is_harmless() {
        let m = KeyMaterial {
            package: Some(kb(1)),
            master: Some(env_master(1)),
            ..KeyMaterial::default()
        };
        let (k, src) = resolve_from_material(&m).unwrap();
        assert_eq!(k, kb(1));
        assert_eq!(src, KeySource::Package);
    }

    /// 显式 `--master-file` 与包内嵌密钥不一致仍是硬错：那是教师的明确意图。
    #[test]
    fn explicit_master_mismatch_still_fails_with_package() {
        let m = KeyMaterial {
            package: Some(kb(1)),
            master: Some(explicit_master(2)),
            ..KeyMaterial::default()
        };
        let err = resolve_from_material(&m).unwrap_err().to_string();
        assert!(err.contains("显式传入的 master"), "{err}");
        assert!(err.contains("不匹配"), "{err}");
    }

    /// 全部缺失时的文案是学生可见的：必须同时给出 `kmanifest.txt` 与 `--kmanifest-file`。
    #[test]
    fn missing_all_sources_explains_what_to_do() {
        let err = resolve_from_material(&KeyMaterial::default())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("kmanifest.txt"),
            "缺 key 提示要含 kmanifest.txt：{err}"
        );
        assert!(
            err.contains("--kmanifest-file"),
            "缺 key 提示要含 --kmanifest-file：{err}"
        );
        assert!(
            err.contains("未内置密钥"),
            "要说清是「包内没有密钥」而不是笼统的缺 key：{err}"
        );
    }

    // ---- I/O：文件与同目录发现 ----

    #[test]
    fn read_kmanifest_file_roundtrip_and_errors() {
        let dir = scratch("read-file");
        let path = dir.join("kmanifest.txt");
        std::fs::write(&path, format!("{}\n", hex_of(&kb(0x3c)))).unwrap();
        let got = read_kmanifest_file(path.to_str().unwrap()).expect("合法文件应可读");
        assert_eq!(got.key, kb(0x3c));
        assert!(got.label.contains("kmanifest.txt"), "描述要能定位来源");

        std::fs::write(&path, "not-a-key").unwrap();
        let err = read_kmanifest_file(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("K_manifest"),
            "坏文件要报 K_manifest 格式问题：{err}"
        );

        let missing = read_kmanifest_file(dir.join("nope.txt").to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("读取"),
            "文件不存在要说读取失败：{missing}"
        );
    }

    #[test]
    fn same_dir_discovery_reads_file_next_to_package() {
        let dir = scratch("same-dir");
        let pkg = write_package(&dir, &fake_payload(None));
        let kfile = dir.join(KMANIFEST_FILE_NAME);
        std::fs::write(&kfile, hex_of(&kb(0x5e))).unwrap();

        let got = same_dir_kmanifest(&opts_for(&pkg))
            .expect("目录可读")
            .expect("同目录 kmanifest.txt 应被发现");
        assert_eq!(got.key, kb(0x5e));
        assert!(
            got.label.contains("同目录"),
            "描述要说明来自同目录：{}",
            got.label
        );

        std::fs::remove_file(&kfile).unwrap();
        assert!(
            same_dir_kmanifest(&opts_for(&pkg)).unwrap().is_none(),
            "文件不在时不应报错，交给后续来源"
        );

        std::fs::write(&kfile, "broken").unwrap();
        let err = same_dir_kmanifest(&opts_for(&pkg)).unwrap_err().to_string();
        assert!(
            err.contains("kmanifest") || err.contains("K_manifest"),
            "同目录坏文件要报错（不能静默跳过）：{err}"
        );
    }

    // ---- 包文件级：peek 与 resolve ----

    #[test]
    fn peek_prefers_package_key_even_if_file_exists() {
        let dir = scratch("peek-package");
        let pkg = write_package(&dir, &fake_payload(Some(&kb(0x11))));
        std::fs::write(dir.join(KMANIFEST_FILE_NAME), hex_of(&kb(0x22))).unwrap();
        assert_eq!(peek_key_source(&opts_for(&pkg)), KeySource::Package);
    }

    #[test]
    fn peek_reports_key_file_when_package_has_no_key() {
        let dir = scratch("peek-file");
        let pkg = write_package(&dir, &fake_payload(None));
        std::fs::write(dir.join(KMANIFEST_FILE_NAME), hex_of(&kb(0x33))).unwrap();
        assert_eq!(peek_key_source(&opts_for(&pkg)), KeySource::KeyFile);
    }

    #[test]
    fn peek_without_sources_is_binary_or_master() {
        let dir = scratch("peek-none");
        let pkg = write_package(&dir, &fake_payload(None));
        let expected = if keys::is_embedded() {
            KeySource::Binary
        } else {
            KeySource::Master
        };
        assert_eq!(peek_key_source(&opts_for(&pkg)), expected);
    }

    #[test]
    fn resolve_uses_same_dir_file_when_package_lacks_key() {
        let dir = scratch("resolve-same-dir");
        let pkg = write_package(&dir, &fake_payload(None));
        std::fs::write(dir.join(KMANIFEST_FILE_NAME), hex_of(&kb(0x44))).unwrap();
        let payload = fake_payload(None);
        let (k, src) = resolve_manifest_key(&payload, &opts_for(&pkg)).expect("应使用同目录密钥");
        assert_eq!(k, kb(0x44));
        assert_eq!(src, KeySource::KeyFile);
    }

    #[test]
    fn resolve_uses_explicit_file_over_package_dir_file() {
        let dir = scratch("resolve-explicit");
        let pkg = write_package(&dir, &fake_payload(None));
        std::fs::write(dir.join(KMANIFEST_FILE_NAME), hex_of(&kb(0x55))).unwrap();
        let explicit = dir.join("teacher-kmanifest.txt");
        std::fs::write(&explicit, hex_of(&kb(0x55))).unwrap();
        let payload = fake_payload(None);
        let mut opts = opts_for(&pkg);
        opts.kmanifest_file = Some(explicit.display().to_string());
        let (k, src) = resolve_manifest_key(&payload, &opts).expect("显式文件应与包同目录一致");
        assert_eq!(k, kb(0x55));
        assert_eq!(src, KeySource::KeyFile);

        // 显式文件与包内密钥不一致 → 明确报错（防止拿错包）。
        let pkg2 = write_package(
            &scratch("resolve-explicit-2"),
            &fake_payload(Some(&kb(0x66))),
        );
        let mut opts2 = opts_for(&pkg2);
        opts2.kmanifest_file = Some(explicit.display().to_string());
        let err = resolve_manifest_key(&fake_payload(Some(&kb(0x66))), &opts2)
            .unwrap_err()
            .to_string();
        assert!(err.contains("不一致"), "显式密钥与包内不一致要报错：{err}");
    }

    #[test]
    fn resolve_prefers_package_key() {
        let dir = scratch("resolve-package");
        let pkg = write_package(&dir, &fake_payload(Some(&kb(0x77))));
        let payload = fake_payload(Some(&kb(0x77)));
        let (k, src) = resolve_manifest_key(&payload, &opts_for(&pkg)).unwrap();
        assert_eq!(k, kb(0x77));
        assert_eq!(src, KeySource::Package);
    }

    /// 旧包 v6/v7 fixture（最小化）：客户端必须能解锁并生成对应试卷结构。
    ///
    /// 现有测试只覆盖「无大题」的 v4 包；v6（单层大题）与 v7（大题下的部分）
    /// 都是已发布格式——新版客户端不能因为升级就把旧包解不开（考场上无法重发）。
    #[cfg(debug_assertions)]
    #[test]
    fn unlocks_legacy_v6_v7_packages() {
        use common::model::{
            ExamBank, Question, QuestionBody, Section, SectionPart, Session, StudentReviewPolicy,
        };
        let dir = scratch("legacy-v6v7");
        for version in [6u32, 7] {
            let master = [0x21u8; 32];
            let salt = [0x7au8; 16];
            // 4 道单选题：难度 1/2 各 2 道（v7 两个部分各取 1 道）。
            let questions: Vec<Question> = (0..4)
                .map(|i| Question {
                    id: format!("q{i}"),
                    qtype: "single".into(),
                    stem: format!("第 {i} 题"),
                    options: vec!["1".into(), "2".into()],
                    body: QuestionBody::Text,
                    code_language: None,
                    code_languages: Vec::new(),
                    samples: Vec::new(),
                    kp: None,
                    difficulty: Some(u8::try_from(i % 2 + 1).expect("难度 1/2")),
                    answer: Some("A".into()),
                    judge: None,
                    score: 2,
                })
                .collect();
            let bank = ExamBank {
                exam_id: "m".into(),
                title: "数学".into(),
                pick: 4,
                questions,
            };
            let sections = if version == 7 {
                vec![Section {
                    section_id: "s1".into(),
                    title: "第1大题".into(),
                    file: "m.json".into(),
                    count: 0,
                    difficulty: 0,
                    parts: vec![
                        SectionPart {
                            part_id: "p1".into(),
                            title: "第一部分".into(),
                            count: 1,
                            difficulty: 1,
                        },
                        SectionPart {
                            part_id: "p2".into(),
                            title: "第二部分".into(),
                            count: 1,
                            difficulty: 2,
                        },
                    ],
                }]
            } else {
                vec![Section {
                    section_id: "s1".into(),
                    title: "第1大题".into(),
                    file: "m.json".into(),
                    count: 2,
                    difficulty: 1,
                    parts: Vec::new(),
                }]
            };
            let session = Session {
                session_id: 1,
                start: "2026-01-01T09:00:00+08:00".into(),
                end: "2026-12-31T11:00:00+08:00".into(),
                students: vec![2021001],
                exams: Vec::new(),
                sections,
            };
            let payload = container::build_payload_with_options(
                &master,
                &[bank],
                &[session],
                &salt,
                common::crypto::KdfParams {
                    m_cost: 8,
                    t_cost: 1,
                    p_cost: 1,
                },
                true,
                None,
                None,
                StudentReviewPolicy::None,
                true,
            )
            .expect("构造旧包 payload");
            assert_eq!(
                u32::from_le_bytes(payload[8..12].try_into().expect("版本字段")),
                version,
                "fixture 的包版本必须真的是 v{version}"
            );
            let pkg = dir.join(format!("legacy-v{version}.exe"));
            let bytes =
                container::append_payload_to_exe(b"legacy-stub", &payload).expect("追加 payload");
            std::fs::write(&pkg, bytes).expect("写旧包");

            let opts = UnlockOpts {
                package: Some(pkg.display().to_string()),
                session: Some(1),
                skip_time_gate: true,
                ..UnlockOpts::default()
            };
            let unlocked = unlock_with_pin(2021001, None, &opts).expect("旧包应能解锁");
            assert_eq!(unlocked.paper.sections.len(), 1, "v{version} 应有一个大题");
            assert_eq!(
                unlocked.paper.sections[0].items.len(),
                2,
                "v{version} 应抽出 2 道题"
            );
            if version == 7 {
                assert_eq!(
                    unlocked.paper.sections[0].parts.len(),
                    2,
                    "v7 必须保留「大题下的部分」结构"
                );
                assert!(
                    unlocked.paper.sections[0]
                        .parts
                        .iter()
                        .all(|part| part.items.len() == 1),
                    "v7 每个部分各 1 题"
                );
            } else {
                assert!(
                    unlocked.paper.sections[0].parts.is_empty(),
                    "v6 没有部分结构"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// UX P3：登录失败文案必须给学生**下一步**（举手找监考），不能只写给教师看。
    #[test]
    fn login_failure_message_is_actionable_for_student() {
        let msg = login_failure_message(2021001, 3);
        assert!(msg.contains("学号或 PIN 不正确"), "{msg}");
        assert!(msg.contains("2021001") && msg.contains("场次 3"), "{msg}");
        assert!(msg.contains("举手") && msg.contains("监考"), "{msg}");
        assert!(msg.contains("PIN 表"), "保留监考核对所需信息：{msg}");
    }

    /// S-P2-1：运行期时间窗必须**严格**解析——无时区偏移必须拒绝，
    /// 不能静默按 UTC 解释（UTC+8 考场会整体偏 8 小时且不报错）。
    ///
    /// 为什么用 `run_time_gate` 而不是只测辅助函数：生产代码路径就是它，
    /// 旧实现用 `filter_map(parse_rfc3339)` 会把无偏移时间静默接受。
    #[cfg(debug_assertions)]
    #[test]
    fn time_gate_rejects_times_without_offset() {
        let header = Header {
            version: 8,
            salt: "00".repeat(16),
            kdf: common::crypto::KdfParams {
                m_cost: 8,
                t_cost: 1,
                p_cost: 1,
            },
            sessions: vec![container::SessionHeader {
                session_id: 3,
                start: "2026-01-01 09:00".into(), // 没有时区偏移
                end: "2026-01-01T11:00:00+08:00".into(),
                data_off: 0,
                data_len: 0,
                envelopes: Vec::new(),
            }],
            student_review: common::model::StudentReviewPolicy::None,
            pins_ct: None,
            time: common::model::TimeConfig {
                mode: "off".into(),
                url: String::new(),
                pubkey: String::new(),
                max_skew: 0,
            },
            capture_guard: true,
        };
        // skip_time_gate 只跳过取时；窗口解析发生在它之前（顺序见 run_time_gate）。
        let opts = UnlockOpts {
            skip_time_gate: true,
            ..UnlockOpts::default()
        };
        let err = run_time_gate(&header, &opts).unwrap_err().to_string();
        assert!(
            err.contains("时区") && err.contains("开始时间无效"),
            "无偏移时间必须拒绝且指出缺什么：{err}"
        );
        assert!(err.contains("#3"), "报错必须带场次号：{err}");

        // 合法写法（Z 与 +08:00）必须通过，时区不同但时刻相同的起止时间要一致。
        let mut ok = header.clone();
        ok.sessions[0].start = "2026-01-01T09:00:00+08:00".into();
        ok.sessions[0].end = "2026-01-01T03:00:00Z".into();
        let (sid, net) = run_time_gate(&ok, &opts).expect("合法带偏移时间应通过");
        assert_eq!(sid, 3);
        assert!(net.is_none(), "跳过门禁时没有网络时间");

        // 结束不晚于开始也是非法场次（严格入口统一校验）。
        let mut bad_end = header;
        bad_end.sessions[0].start = "2026-01-01T09:00:00+08:00".into();
        bad_end.sessions[0].end = "2026-01-01T08:00:00+08:00".into();
        let err = run_time_gate(&bad_end, &opts).unwrap_err().to_string();
        assert!(err.contains("结束时间必须晚于开始时间"), "{err}");
    }

    /// C-P3-8：显式 `--session` 不能静默回退到其它活跃场次；
    /// GUI（`session=None`）仍保留「按时间窗取一场、该生不在时尝试其它场次」的兜底。
    #[cfg(debug_assertions)]
    #[test]
    fn explicit_session_does_not_silently_fall_back() {
        use common::model::{
            ExamBank, Question, QuestionBody, Session, SessionExam, StudentReviewPolicy,
        };
        let dir = scratch("explicit-session");
        let master = [0x31u8; 32];
        let salt = [0x11u8; 16];
        let make_bank = |exam_id: &str| ExamBank {
            exam_id: exam_id.into(),
            title: format!("题库 {exam_id}"),
            pick: 1,
            questions: (0..2)
                .map(|i| Question {
                    id: format!("{exam_id}q{i}"),
                    qtype: "single".into(),
                    stem: format!("第 {i} 题"),
                    options: vec!["1".into(), "2".into()],
                    body: QuestionBody::Text,
                    code_language: None,
                    code_languages: Vec::new(),
                    samples: Vec::new(),
                    kp: None,
                    difficulty: Some(1),
                    answer: Some("A".into()),
                    judge: None,
                    score: 2,
                })
                .collect(),
        };
        let make_session = |session_id: u32, bank: &str, student: u64| Session {
            session_id,
            start: "2026-01-01T09:00:00+08:00".into(),
            end: "2026-12-31T11:00:00+08:00".into(),
            students: vec![student],
            exams: vec![SessionExam {
                file: format!("{bank}.json"),
                pick: None,
                difficulty_min: None,
                difficulty_max: None,
            }],
            sections: Vec::new(),
        };
        let payload = container::build_payload_with_options(
            &master,
            &[make_bank("a"), make_bank("b")],
            &[make_session(1, "a", 2021001), make_session(2, "b", 2021002)],
            &salt,
            common::crypto::KdfParams {
                m_cost: 8,
                t_cost: 1,
                p_cost: 1,
            },
            true,
            None,
            None,
            StudentReviewPolicy::None,
            true,
        )
        .expect("构造双场次 payload");
        let pkg = dir.join("two-sessions.exe");
        std::fs::write(
            &pkg,
            container::append_payload_to_exe(b"stub", &payload).expect("追加 payload"),
        )
        .expect("写包");

        // 学生 2021002 只在场次 2。显式指定场次 1：必须报错，不能偷偷解锁场次 2。
        let mut opts = opts_for(&pkg);
        opts.session = Some(1);
        opts.skip_time_gate = true;
        let err = unlock_with_pin(2021002, None, &opts)
            .expect_err("显式场次不匹配时必须失败")
            .to_string();
        assert!(
            err.contains("显式场次不会自动回退"),
            "必须明确说明不回退：{err}"
        );
        assert!(err.contains("2021002") && err.contains("1"), "{err}");

        // 指定匹配的场次 2：正常解锁。
        opts.session = Some(2);
        let unlocked = unlock_with_pin(2021002, None, &opts).expect("场次 2 应能解锁");
        assert_eq!(unlocked.session_id, 2);

        // GUI 形态（不指定场次）：门禁取场次 1，该生不在场次 1 → 回退到场次 2。
        opts.session = None;
        let unlocked = unlock_with_pin(2021002, None, &opts).expect("GUI 形态应能回退");
        assert_eq!(unlocked.session_id, 2, "GUI 兜底必须保留");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
