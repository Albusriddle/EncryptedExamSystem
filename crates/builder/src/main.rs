//! exam-builder：把题库 + 场次清单打包成学生端自解压 exe。
//!
//! 用法：
//!   exam-builder build --manifest manifest.json --banks banks/ --stub stub.exe --out StudentClient.exe
//!   exam-builder keygen                          # 生成 64-hex 主密钥
//!   `EXAM_MASTER=<hex>` exam-builder verify --package StudentClient.exe   # 校验包可解

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use common::container;
use common::crypto;
use common::model::{ExamBank, Manifest};

#[derive(Parser)]
#[command(name = "exam-builder", version, about = "保密考试系统打包器")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 生成 64 位十六进制主密钥
    Keygen,
    /// 构建学生端自解压包
    Build {
        /// 构建清单（管理端导出）
        #[arg(long)]
        manifest: PathBuf,
        /// 题库目录（含若干 *.json）
        #[arg(long)]
        banks: PathBuf,
        /// 学生端 stub（client 编译产物）
        #[arg(long)]
        stub: PathBuf,
        /// 输出文件
        #[arg(long)]
        out: PathBuf,
        /// 允许使用低于生产强度的 KDF/salt（仅用于演示与自动化测试）。
        ///
        /// 默认拒绝：m=8/t=1 的包能正常构建，但枚举 10^5 个学号只需几秒，
        /// 名单保密形同虚设。这个开关存在的唯一目的是让测试不必等 91ms/人。
        #[arg(long)]
        allow_weak_kdf: bool,
        /// 每生 PIN 登录：为每个学生生成 6 位 PIN，信封用 PIN 派生密钥。
        #[arg(long)]
        pin_login: bool,
        /// PIN 导出 CSV（pin_login 时必填，教师发给学生）。
        ///
        /// 约定文件名 `pins.csv`（`.gitignore` 已忽略；含可直接冒名登录的 PIN，
        /// 不要放进仓库工作树、不要提交）。
        #[arg(long, requires = "pin_login")]
        emit_pins: Option<PathBuf>,
        /// 启用学生端「窗口捕获排除」（Win10 2004+ 截屏/录屏里窗口变黑）。
        ///
        /// 不写则取 manifest 里的 `capture_guard`（默认 true）。与
        /// `--no-capture-guard` 互斥；两个都给时后者优先（显式关闭更明确）。
        #[arg(long, conflicts_with = "no_capture_guard")]
        capture_guard: bool,
        /// 关闭学生端截屏防护（仅学校需要远程录屏巡考时使用）。
        #[arg(long)]
        no_capture_guard: bool,
        /// 允许覆盖已存在的输出文件。
        ///
        /// 默认拒绝：旧实现直接覆盖，教师可能把上一次的包（连同上一场数据）
        /// 静默换掉却不知道。GUI 会在用户确认后自动带上本开关。
        #[arg(long)]
        force: bool,
        /// 从文件读取主密钥（文件内容为 64-hex，末尾空白会被忽略）
        #[arg(long)]
        master_file: Option<PathBuf>,
        /// 额外输出 K_manifest 到指定文件（64-hex）。
        /// 该值供编译学生端时通过环境变量 `EXAM_KEYFILE` 嵌入，
        /// 使学生端免输 master。**注意：这是 K_manifest 而非 master**。
        ///
        /// 约定文件名 `kmanifest.txt`（`.gitignore` 已忽略；它是 header 加密密钥
        /// + 答题卡 IKM，不要放进仓库工作树、不要提交）。
        #[arg(long)]
        emit_keyfile: Option<PathBuf>,
        /// **不要**把 K_manifest 写进包（默认会写）。
        ///
        /// 默认写入时，学生双击 exe 即可解锁，无需任何参数。
        /// 加上本开关后，学生端需要教师开考时下发的 K_manifest（`--kmanifest-file`、
        /// 环境变量 `EXAM_KMANIFEST`，或与程序同目录的 `kmanifest.txt`）；用 `--emit-keyfile`
        /// 导出该文件即可（内容是 K_manifest，**不是 master**）。适合「开考时才下发密钥」
        /// 的高风险离线场景；不传密钥时学生端会报错并提示。
        #[arg(long)]
        no_embed_key: bool,
        /// 明确允许把「内嵌了 K_manifest 的学生端」当作 --stub 模板。
        ///
        /// 默认**拒绝**这种模板（S-P2-2）：内嵌密钥的客户端是给特定 `K_manifest`
        /// 编译的，拿它当模板打出的包会在学生机上报「编译期嵌入的 K_manifest
        /// 与包内嵌的不一致」，属于「全部学生都解不开」的现场事故；
        /// 若它内嵌的是真实密钥，还可能随包泄漏。只有在你**确认**编译期密钥
        /// 与本包 K_manifest 一致（例如刚用同一 master 的 `--emit-keyfile` 构建）
        /// 时才加本开关。
        #[arg(long)]
        allow_embedded_stub: bool,
    },
    /// 检查学生端模板（stub）能否用于发布（发布链门禁用）
    ///
    /// 退出码：0 = 可作发布模板（`EXAMKEY:PLAIN` 且未打包）；
    /// 2 = **不可用**（内嵌了 K_manifest 的 `EXAMKEY:EMBEDDED`、本身已是打包好的
    /// 学生端——包括末尾被截断的旧包；或加了 `--require-capture-guard` 但缺
    /// `EES-CAPABILITY:capture-guard-v1` 能力标记）；
    /// 3 = 无法确认（没有本项目标记：陌生 exe / 旧版 / AppImage 内容被压缩）。
    /// 发布脚本应按「0 通过，2 拒绝；3 由脚本按产物来源决定」使用。
    CheckStub {
        /// 待检查的 stub / stub-template 文件
        #[arg(long)]
        stub: PathBuf,
        /// 要求 stub 带截屏防护能力标记（v1.11+）。
        ///
        /// P2：默认行为保持兼容（PLAIN 即 0），但发布链若把 `check-stub` 当闸门，
        /// 旧版 client（有 PLAIN、无能力标记）会被判「可作发布模板」，而同一个文件
        /// 交给 `build`（默认开防护）会被硬拒——两道门禁自相矛盾。加本开关后，
        /// 缺能力标记一律返回 2（拒绝），AppImage 这种静态扫描读不到标记的也拒绝
        /// （由脚本按产物来源另行放行）。
        #[arg(long)]
        require_capture_guard: bool,
        /// 输出机器可读 JSON（供发布脚本解析，不依赖人类文案）。
        #[arg(long)]
        json: bool,
    },
    /// 解密并校验学生答题卡（教师用）
    VerifyAnswerSheet {
        /// 答题卡文件（.eea）
        file: PathBuf,
        /// 输出机器可读 JSON（供管理端调用）
        #[arg(long)]
        json: bool,
        /// 学生端包：提供时做交叉校验（试卷指纹与题目必须对得上）
        #[arg(long)]
        package: Option<PathBuf>,
        #[arg(long)]
        master_file: Option<PathBuf>,
    },
    /// 考后查看学生原卷（教师用，不过时间门禁）
    ReviewPaper {
        #[arg(long)]
        package: PathBuf,
        #[arg(long)]
        student: u64,
        #[arg(long)]
        session: u32,
        /// 可选：对应答题卡，用于核对题目/显示作答
        #[arg(long)]
        sheet: Option<PathBuf>,
        #[arg(long)]
        master_file: Option<PathBuf>,
    },
    /// 从包里导出 PIN 表（需要 master）
    ExportPins {
        #[arg(long)]
        package: PathBuf,
        /// 输出 CSV（不能与 `--package` 同路径；已存在时必须加 --force）
        #[arg(long)]
        out: PathBuf,
        /// 允许覆盖已存在的输出文件（与 `build --out` 同一语义）。
        #[arg(long)]
        force: bool,
        #[arg(long)]
        master_file: Option<PathBuf>,
    },
    /// 校验一个包能否被指定密钥解开
    Verify {
        #[arg(long)]
        package: PathBuf,
        #[arg(long)]
        master_file: Option<PathBuf>,
    },
    /// 校验网页模式答题卡收据（哈希链 + 文件哈希 + 可选绑定校验）
    ///
    /// 只证明「服务端封存之后没被改」，不证明「这份卡是学生本人填的」（R-02）。
    VerifyReceipts {
        /// 答题卡目录（server 的 `--answers-dir`）
        #[arg(long)]
        answers_dir: PathBuf,
        /// 输出机器可读 JSON（供管理端/脚本调用）
        #[arg(long)]
        json: bool,
        /// 学生端包：提供时对每张卡做「与包内原卷绑定」校验（需要 master）
        #[arg(long)]
        package: Option<PathBuf>,
        #[arg(long)]
        master_file: Option<PathBuf>,
    },
}

/// 按优先级取主密钥：--master-file > 环境变量 EXAM_MASTER（命令行不再接受 master）。
///
/// **显式参数优先于环境变量**。反过来（环境变量优先）会造成极危险的静默错误：
/// 管理员显式传了 A 密钥，但机器上残留的 EXAM_MASTER=B 被悄悄采用，
/// 包用 B 加密而管理员以为用的是 A。
///
/// P3-10：返回 `Zeroizing<String>`，调用方用完即清零——旧实现让 master 的 hex
/// 以普通 `String` 长驻内存，进程崩溃且系统开启 WER LocalDumps/全内存转储时，
/// dump 文件里可能包含 master。AGENTS §5 的「master 不进 argv/日志/子进程输出」
/// 不覆盖崩溃转储，这里补上内存侧的收口。
///
/// **口径如实**：这减少可被转储命中的窗口，不保证彻底——
/// `EXAM_MASTER` 在进程环境块里的副本无法清零，`std::env::var_os` 返回的
/// `OsString` 也由系统/标准库管理。能清的只有我们复制出来的那份。
fn resolve_master(master_file: Option<PathBuf>) -> Result<zeroize::Zeroizing<String>> {
    if let Some(path) = master_file {
        // 密钥文件是教师自己给的 64-hex 小文件，但读取同样走大小上限，
        // 防止误把大文件/日志当成 keyfile 读进内存（P3-4）。
        let bytes = container::read_file_capped(&path, container::MAX_SMALL_TEXT_BYTES, "主密钥")
            .with_context(|| format!("读取密钥文件 {}", path.display()))?;
        // from_utf8 直接**移动** Vec 的分配，不再额外复制一份明文缓冲区。
        let text = String::from_utf8(bytes)
            .with_context(|| format!("密钥文件 {} 不是 UTF-8 文本", path.display()))?;
        // P3：顺带剥掉 Windows 记事本常见的 UTF-8 BOM（否则 hex 解码报
        // `Odd number of digits`，教师完全不知道原因）。
        let text = strip_bom(&text);
        return Ok(zeroize::Zeroizing::new(text.trim().to_string()));
    }
    // P3：`std::env::var` 会先复制一份普通 `String` 再交给我们；用 `var_os`
    // 借出系统持有的值，只复制一份到 `Zeroizing`。环境块本身的副本无法清零。
    if let Some(raw) = std::env::var_os("EXAM_MASTER") {
        let Some(raw) = raw.to_str() else {
            anyhow::bail!("环境变量 EXAM_MASTER 不是合法 UTF-8 文本（应为 64 位十六进制字符）");
        };
        let trimmed = strip_bom(raw).trim();
        if !trimmed.is_empty() {
            return Ok(zeroize::Zeroizing::new(trimmed.to_string()));
        }
    }
    anyhow::bail!("缺少主密钥：请用 --master-file 或环境变量 EXAM_MASTER 提供")
}

/// 让"下游提前关闭管道"不再 panic。
///
/// 典型场景：`exam-client ... | head -3`，或脚本里 `grep -q` 命中后立即退出。
/// Rust 的 `println!` 在 stdout 写入失败时会 panic，打出
/// `failed printing to stdout: 管道正在被关闭`，但这不是程序错误。
/// 这里把这类 panic 静默转为正常退出（与 `yes | head` 行为一致）。
fn install_broken_pipe_guard() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info.to_string();
        if text.contains("failed printing to stdout") || text.contains("failed printing to stderr")
        {
            std::process::exit(0);
        }
        default(info);
    }));
}

/// 答题卡校验结论（不打印，便于测试断言 JSON 字段与退出码）。
///
/// 退出码约定：0 通过 / 2 解密失败 / 3 结构错误 / 4 绑定不匹配 / 5 IO 或参数错误
/// （**缺 master 也是 5**，且在 `--json` 下必须仍向 stdout 输出 JSON）。
#[derive(Debug)]
struct SheetVerifyReport {
    code: i32,
    ok: bool,
    message: String,
    sheet: Option<common::answer_sheet::AnswerSheet>,
    binding: Option<bool>,
}

impl SheetVerifyReport {
    fn fail(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            ok: false,
            message: message.into(),
            sheet: None,
            binding: None,
        }
    }

    fn fail_with_sheet(
        code: i32,
        message: impl Into<String>,
        sheet: &common::answer_sheet::AnswerSheet,
        binding: Option<bool>,
    ) -> Self {
        Self {
            code,
            ok: false,
            message: message.into(),
            sheet: Some(sheet.clone()),
            binding,
        }
    }

    /// `--json` 输出结构（字段增删算对外契约变更）。只在测试里断言形状。
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        result_json(self.ok, &self.message, self.sheet.as_ref(), self.binding)
    }
}

/// 校验结果的 JSON 形状：`ok / message / binding / sheet`。
///
/// 单独抽出来是为了让单测直接断言字段（而不用捕获 stdout）；
/// `focus_lost` 的「>0 才出现」由 `AnswerSheet` 的 serde 属性保证。
fn result_json(
    ok: bool,
    message: &str,
    sheet: Option<&common::answer_sheet::AnswerSheet>,
    binding: Option<bool>,
) -> serde_json::Value {
    serde_json::json!({
        "ok": ok,
        "message": message,
        // null = 没做绑定校验（未提供 --package），不能当成"校验通过"
        "binding": binding,
        "sheet": sheet,
    })
}

/// 校验答题卡并**不打印**，返回完整结论（退出码 + JSON 所需字段）。
///
/// 把 `resolve_master` 的错误也转成「code = 5 + 可展示消息」，而不是让 `?`
/// 把整个命令变成非 0 退出且 stdout 无 JSON——管理端脚本依赖 `--json` 永远是
/// 机器可读的（缺 master 是最常见的误用）。
fn verify_answer_sheet_report(
    file: &std::path::Path,
    package: Option<&std::path::Path>,
    master_file: Option<PathBuf>,
) -> SheetVerifyReport {
    use common::answer_sheet;

    let master_hex = match resolve_master(master_file) {
        Ok(hex) => hex,
        Err(e) => return SheetVerifyReport::fail(5, format!("{e:#}")),
    };
    let master = match crypto::master_from_hex(&master_hex) {
        Ok(master) => master,
        Err(e) => return SheetVerifyReport::fail(5, format!("解析主密钥：{e:#}")),
    };
    let k_manifest = container::manifest_key(&master);

    // P3-4：学生交来的 `.eea` 是不可信输入，读之前先按元数据限大小。
    let bytes =
        match container::read_file_capped(file, container::MAX_ANSWER_SHEET_FILE_BYTES, "答题卡")
        {
            Ok(b) => b,
            Err(e) => {
                return SheetVerifyReport::fail(5, format!("读取 {} 失败：{e}", file.display()));
            }
        };

    // L1 + L2：解密 + 结构校验（open 内部已做 validate）
    let sheet = match answer_sheet::open(&k_manifest, &bytes) {
        Ok(s) => s,
        Err(e) => {
            let code = match e {
                answer_sheet::AnswerSheetError::Decrypt => 2,
                _ => 3,
            };
            return SheetVerifyReport::fail(code, e.to_string());
        }
    };

    // L3：与包交叉校验。必须提供包；否则无法证明答题卡属于本包原卷。
    let Some(pkg) = package else {
        return SheetVerifyReport::fail_with_sheet(
            5,
            "verify-answer-sheet 必须指定 --package：没有包就无法校验答题卡与原卷的绑定",
            &sheet,
            None,
        );
    };
    let binding = match check_binding(pkg, &sheet, &k_manifest, &master) {
        Ok(true) => Some(true),
        Ok(false) => {
            return SheetVerifyReport::fail_with_sheet(
                4,
                "绑定校验失败：试卷指纹或题目列表与包内数据不一致",
                &sheet,
                Some(false),
            );
        }
        Err(e) => {
            // 包用不了（不是同一个 master 的包、包里没这个场次/学号）与
            // "指纹不一致"是两回事：前者是工具/环境问题，后者才是真的对不上。
            return SheetVerifyReport::fail_with_sheet(
                5,
                format!("无法完成绑定校验：{e:#}"),
                &sheet,
                None,
            );
        }
    };

    // 切屏次数只在 >0 时显示：旧卡 / 没切过屏不打扰教师；>0 时紧跟「已答 / 未答」，
    // 方便与监考页「切屏」列对读（#3 的取证值已随卡封存，之后计数冻结）。
    let focus_line = if sheet.focus_lost > 0 {
        format!(
            "\n  切屏次数：{}（考试期间离开窗口/页面）",
            sheet.focus_lost
        )
    } else {
        String::new()
    };
    let summary = format!(
        "答题卡 {}\n  学号 {}\n  场次 {}\n  题目 {}（已答 {}，未答 {}）{}\n  试卷指纹 {}\n  交卷 {}\n  解密 ✓  结构 ✓{}",
        file.display(),
        sheet.student_id,
        sheet.session_id,
        sheet.qids.len(),
        sheet.answered(),
        sheet.qids.len() - sheet.answered(),
        focus_line,
        sheet.paper_fingerprint,
        match sheet.submitted_unix {
            Some(t) => format!("{} 已冻结", common::timegate::format_unix_local_zoned(t)),
            None => "未交卷".to_string(),
        },
        match binding {
            Some(true) => "  绑定 ✓（与包一致）",
            _ => "  绑定 －（未提供 --package）",
        }
    );
    SheetVerifyReport {
        code: 0,
        ok: true,
        message: summary,
        sheet: Some(sheet),
        binding,
    }
}

/// 校验答题卡并打印结果，返回进程退出码。
fn verify_answer_sheet(
    file: &std::path::Path,
    as_json: bool,
    package: Option<&std::path::Path>,
    master_file: Option<PathBuf>,
) -> Result<i32> {
    let report = verify_answer_sheet_report(file, package, master_file);
    emit_result(
        as_json,
        report.ok,
        &report.message,
        report.sheet.as_ref(),
        report.binding,
    );
    Ok(report.code)
}

/// 考后查看原卷：教师工具，明确绕过时间门禁，但必须提供 master。
fn review_paper(
    package: &std::path::Path,
    student_id: u64,
    session_id: u32,
    sheet_path: Option<&std::path::Path>,
    master_file: Option<PathBuf>,
) -> Result<()> {
    use common::picker;

    let master_hex = resolve_master(master_file)?;
    let master = crypto::master_from_hex(&master_hex).context("解析主密钥")?;
    let k_manifest = container::manifest_key(&master);
    let bytes = container::read_file_capped(package, container::MAX_PACKAGE_FILE_BYTES, "考试包")
        .with_context(|| format!("读取包 {} 失败", package.display()))?;
    let payload = container::extract_payload(&bytes).context("包里没有 payload")?;
    let (header, blob) = container::parse_header(payload, &k_manifest)
        .context("解析 header 失败（包与主密钥不匹配？）")?;
    let salt = hex::decode(&header.salt).context("header.salt 不是 hex")?;
    let session = header
        .sessions
        .iter()
        .find(|s| s.session_id == session_id)
        .with_context(|| format!("包内没有场次 {session_id}"))?;
    let pins = container::decrypt_pins(&master, &header).context("解密 PIN 表")?;
    let pin = pins
        .as_ref()
        .and_then(|m| m.get(&(session_id, student_id)))
        .map(String::as_str);
    let unlocked =
        container::try_unlock_session_with_pin(session, &header, blob, student_id, &salt, pin)
            .context("解锁信封失败")?
            .with_context(|| format!("学号 {student_id} 不在场次 {session_id} 的名单中"))?;
    let data = container::decrypt_data(&unlocked.session_secret, &salt, &unlocked.data_ct)
        .context("解密题库失败")?;
    let paper = if unlocked.sections.is_empty() {
        picker::generate_paper_ranged(
            student_id,
            session_id,
            &salt,
            &data.banks,
            |exam_id, fallback| (data.pick_for(exam_id, fallback), data.range_for(exam_id)),
        )
        .context("生成原卷失败")?
    } else if unlocked.sections.iter().any(|s| !s.parts.is_empty()) {
        picker::generate_paper_parts(
            student_id,
            session_id,
            &salt,
            &data.banks,
            &unlocked.sections,
        )
        .context("生成原卷（大题部分）失败")?
    } else {
        picker::generate_paper_sections(
            student_id,
            session_id,
            &salt,
            &data.banks,
            &unlocked.sections,
        )
        .context("生成原卷（大题）失败")?
    };
    if let Some(sheet_path) = sheet_path {
        let sheet_bytes = container::read_file_capped(
            sheet_path,
            container::MAX_ANSWER_SHEET_FILE_BYTES,
            "答题卡",
        )
        .with_context(|| format!("读取答题卡 {}", sheet_path.display()))?;
        let sheet = common::answer_sheet::open(&k_manifest, &sheet_bytes)
            .context("解密答题卡失败（master 与答题卡不匹配？）")?;
        let paper_qids: Vec<String> = paper
            .sections
            .iter()
            .flat_map(|sec| sec.items.iter().map(|it| it.id.clone()))
            .collect();
        anyhow::ensure!(
            sheet.student_id == student_id
                && sheet.session_id == session_id
                && sheet.paper_fingerprint == paper.fingerprint()
                && sheet.qids == paper_qids,
            "答题卡与包内原卷不一致"
        );
        eprintln!(
            "答题卡：学号 {} 场次 {} 已答 {}/{}",
            sheet.student_id,
            sheet.session_id,
            sheet.answered(),
            sheet.qids.len()
        );
    }
    println!("{}", serde_json::to_string_pretty(&paper)?);
    Ok(())
}

/// 预读并解好 header 的考试包。
///
/// P3：`verify-receipts --package` 旧实现对每张 `.eea` 都重新读整个包、重新解
/// header、重新解 PIN 表——O(N × 包大小) 的 I/O 与 N 次 AES 解密。1000 人的场次
/// 意味着同量级 100 GB 读取。现在只读/解一次，循环里复用。
struct LoadedPackage {
    bytes: Vec<u8>,
    header: container::Header,
    k_manifest: [u8; 32],
    pins: Option<std::collections::HashMap<(u32, u64), String>>,
    /// `blob_area` 在 `bytes` 里的绝对偏移与 payload 结束位置。
    blob_off: usize,
    payload_end: usize,
    salt: Vec<u8>,
}

impl LoadedPackage {
    fn load(
        package: &std::path::Path,
        master: &[u8; 32],
        k_manifest: &[u8; 32],
    ) -> Result<LoadedPackage> {
        let bytes =
            container::read_file_capped(package, container::MAX_PACKAGE_FILE_BYTES, "考试包")
                .with_context(|| format!("读取包 {} 失败", package.display()))?;
        let payload = container::extract_payload(&bytes).context("包里没有 payload")?;
        let (header, _) = container::parse_header(payload, k_manifest)
            .context("解析 header 失败（包与主密钥不匹配？）")?;
        let payload_off = bytes.len() - 16 - payload.len();
        // `parse_header` 已校验 16 + header_len + 4 + key_len 落在 payload 内，
        // 这里重算 blob 相对偏移（避免保存指向已移动 Vec 的切片）。
        let header_len = u32::from_le_bytes(payload[12..16].try_into().expect("4 字节")) as usize;
        let key_off = 16 + header_len;
        let key_len =
            u32::from_le_bytes(payload[key_off..key_off + 4].try_into().expect("4 字节")) as usize;
        let blob_off = payload_off + key_off + 4 + key_len;
        let payload_end = payload_off + payload.len();
        let salt = hex::decode(&header.salt).context("header.salt 不是 hex")?;
        let pins = container::decrypt_pins(master, &header).context("解密 PIN 表")?;
        Ok(LoadedPackage {
            bytes,
            header,
            k_manifest: *k_manifest,
            pins,
            blob_off,
            payload_end,
            salt,
        })
    }

    fn blob(&self) -> &[u8] {
        &self.bytes[self.blob_off..self.payload_end]
    }
}

/// 用包内数据重算这名学生的试卷，核对指纹与题目列表（包已预先读/解好）。
fn check_binding_loaded(
    loaded: &LoadedPackage,
    sheet: &common::answer_sheet::AnswerSheet,
) -> Result<bool> {
    use common::picker;

    let session = loaded
        .header
        .sessions
        .iter()
        .find(|s| s.session_id == sheet.session_id)
        .with_context(|| format!("包内没有场次 {}", sheet.session_id))?;
    let pin = loaded
        .pins
        .as_ref()
        .and_then(|m| m.get(&(sheet.session_id, sheet.student_id)))
        .map(String::as_str);
    let unlocked = container::try_unlock_session_with_pin(
        session,
        &loaded.header,
        loaded.blob(),
        sheet.student_id,
        &loaded.salt,
        pin,
    )
    .context("解锁信封失败")?
    .with_context(|| {
        format!(
            "学号 {} 不在场次 {} 的名单中",
            sheet.student_id, sheet.session_id
        )
    })?;
    let data = container::decrypt_data(&unlocked.session_secret, &loaded.salt, &unlocked.data_ct)
        .context("解密题库失败")?;
    // 必须与学生端完全一致：旧包（无 sections）走平均难度；
    // v6 单层大题走 sections；v7 两层大题走 parts。
    // 之前这里固定用 generate_paper_ranged，导致所有 v0.15 大题包
    // 的答题卡都被误判为“指纹不一致”。
    let paper = if unlocked.sections.is_empty() {
        picker::generate_paper_ranged(
            sheet.student_id,
            unlocked.session_id,
            &loaded.salt,
            &data.banks,
            |exam_id, fallback| (data.pick_for(exam_id, fallback), data.range_for(exam_id)),
        )
        .context("重新生成试卷失败")?
    } else if unlocked.sections.iter().any(|s| !s.parts.is_empty()) {
        picker::generate_paper_parts(
            sheet.student_id,
            unlocked.session_id,
            &loaded.salt,
            &data.banks,
            &unlocked.sections,
        )
        .context("按大题部分重新生成试卷失败")?
    } else {
        picker::generate_paper_sections(
            sheet.student_id,
            unlocked.session_id,
            &loaded.salt,
            &data.banks,
            &unlocked.sections,
        )
        .context("按大题重新生成试卷失败")?
    };

    if paper.fingerprint() != sheet.paper_fingerprint {
        return Ok(false);
    }
    let qids: Vec<String> = paper
        .sections
        .iter()
        .flat_map(|s| s.items.iter().map(|i| i.id.clone()))
        .collect();
    Ok(qids == sheet.qids)
}

/// 用包内数据重算这名学生的试卷，核对指纹与题目列表。
///
/// **不经过时间门禁**：教师校验发生在考试结束之后，门禁必然已经关闭。
/// 这段逻辑只存在于 builder（教师工具），绝不能进学生端——否则等于给门禁开后门。
fn check_binding(
    package: &std::path::Path,
    sheet: &common::answer_sheet::AnswerSheet,
    k_manifest: &[u8; 32],
    master: &[u8; 32],
) -> Result<bool> {
    let loaded = LoadedPackage::load(package, master, k_manifest)?;
    check_binding_loaded(&loaded, sheet)
}

/// 把路径转成可比较的绝对路径（不存在时按当前目录拼接）。
///
/// 不做符号链接解析：这里防的是「同一次命令里输入=输出」的手误，不是安全边界。
fn abs_for_compare(path: &std::path::Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(path)
    })
}

/// 写输出前的统一保护（与 `build --out` 同一语义）：
///
/// 1. 输出不能与任一**输入**同路径——否则一次手误就把考试包/清单/密钥覆盖掉
///    （P2 实测：`export-pins --out` 误填成包名，1251 B 的包被 38 B CSV 静默替换）；
/// 2. 目标已存在时必须显式 `--force`，否则拒绝并给可行动提示。
fn ensure_safe_output(
    output: &std::path::Path,
    force: bool,
    label: &str,
    inputs: &[(&str, &std::path::Path)],
) -> Result<()> {
    let output_abs = abs_for_compare(output);
    for (input_label, input) in inputs {
        anyhow::ensure!(
            output_abs != abs_for_compare(input),
            "{label} 输出路径不能与 {input_label} 相同：{}\n\
             这会把输入文件原地覆盖掉（不可恢复），已拒绝；请换一个输出路径。",
            output.display()
        );
    }
    if output.exists() && !force {
        anyhow::bail!(
            "输出文件已存在：{}\n\
             加 --force 覆盖，或换一个文件名。\n\
             （直接覆盖会让人分不清手里的是哪一次导出的产物。）",
            output.display()
        );
    }
    Ok(())
}

/// 去掉 UTF-8 BOM（`\u{FEFF}`）。
///
/// Windows 记事本「UTF-8 with BOM」是教师最常见的保存格式。管理端 Python 侧用
/// `utf-8-sig` 能吃 BOM，Rust 侧若不去掉，`serde_json` 报 `expected value at line
/// 1 column 1`、`hex::decode` 报 `Odd number of digits`——教师完全不知道下一步。
/// 同一个仓库两端行为必须一致（P3）。
fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{FEFF}').unwrap_or(text)
}

fn export_pins(
    package: &std::path::Path,
    out: &std::path::Path,
    force: bool,
    master_file: Option<PathBuf>,
) -> Result<()> {
    // P2：先做输出保护再读包——误把包名填成 --out 时必须直接拒绝，
    // 而不是读完包后把包覆盖成 CSV。
    let mut inputs: Vec<(&str, &std::path::Path)> = vec![("考试包 --package", package)];
    if let Some(master) = master_file.as_deref() {
        inputs.push(("主密钥文件 --master-file", master));
    }
    ensure_safe_output(out, force, "PIN 表", &inputs)?;
    let master_hex = resolve_master(master_file)?;
    let master = crypto::master_from_hex(&master_hex).context("解析主密钥")?;
    let bytes = container::read_file_capped(package, container::MAX_PACKAGE_FILE_BYTES, "考试包")
        .with_context(|| format!("读取 {}", package.display()))?;
    let payload = container::extract_payload(&bytes).context("包里没有 payload")?;
    let k_manifest = container::manifest_key(&master);
    let (header, _) = container::parse_header(payload, &k_manifest).context("解析 header")?;
    let pins = container::decrypt_pins(&master, &header)?
        .context("这个包没有 PIN 表（旧包或未启用「每生 PIN 登录」）")?;
    let mut rows: Vec<((u32, u64), String)> = pins.into_iter().collect();
    rows.sort_by_key(|((s, t), _)| (*s, *t));
    let mut csv = String::from("\u{feff}场次,学号,PIN\n");
    for ((sid, stu), pin) in rows {
        csv.push_str(&format!("{sid},{stu},{pin}\n"));
    }
    write_private(out, csv.as_bytes())?;
    println!("PIN 表已导出：{}", out.display());
    Ok(())
}

fn emit_result(
    as_json: bool,
    ok: bool,
    message: &str,
    sheet: Option<&common::answer_sheet::AnswerSheet>,
    binding: Option<bool>,
) {
    if as_json {
        println!("{}", result_json(ok, message, sheet, binding));
    } else if ok {
        println!("{message}");
    } else {
        eprintln!("✗ {message}");
    }
}

fn main() -> Result<()> {
    install_broken_pipe_guard();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Keygen => {
            let key = crypto::generate_master_hex();
            println!("{key}");
            eprintln!("请立即把该密钥存入密码管理器；不要写入任何文件或提交进 git。");
        }
        Cmd::CheckStub {
            stub,
            require_capture_guard,
            json,
        } => {
            let code = check_stub(&stub, require_capture_guard, json)?;
            std::process::exit(code);
        }
        Cmd::VerifyAnswerSheet {
            file,
            json,
            package,
            master_file,
        } => {
            let code = verify_answer_sheet(&file, json, package.as_deref(), master_file)?;
            std::process::exit(code);
        }
        Cmd::ReviewPaper {
            package,
            student,
            session,
            sheet,
            master_file,
        } => {
            review_paper(&package, student, session, sheet.as_deref(), master_file)?;
        }
        Cmd::Build {
            manifest,
            banks,
            stub,
            out,
            allow_weak_kdf,
            force,
            master_file,
            emit_keyfile,
            no_embed_key,
            pin_login,
            emit_pins,
            capture_guard,
            no_capture_guard,
            allow_embedded_stub,
        } => {
            let key = resolve_master(master_file)?;
            // 三态：显式开 / 显式关 / 未指定（取 manifest）。
            let capture_guard = if no_capture_guard {
                Some(false)
            } else if capture_guard {
                Some(true)
            } else {
                None
            };
            build(BuildRequest {
                manifest_path: manifest,
                banks_dir: banks,
                stub_path: stub,
                out_path: out,
                allow_weak_kdf,
                force,
                master_hex: key,
                emit_keyfile,
                embed_key: !no_embed_key,
                pin_login,
                emit_pins,
                capture_guard,
                allow_embedded_stub,
            })?;
        }
        Cmd::ExportPins {
            package,
            out,
            force,
            master_file,
        } => {
            export_pins(&package, &out, force, master_file)?;
        }
        Cmd::Verify {
            package,
            master_file,
        } => {
            let key = resolve_master(master_file)?;
            verify(package, &key)?;
        }
        Cmd::VerifyReceipts {
            answers_dir,
            json,
            package,
            master_file,
        } => {
            let code = verify_receipts(&answers_dir, json, package.as_deref(), master_file)?;
            std::process::exit(code);
        }
    }
    Ok(())
}

/// 清单里的题库文件只能相对 `--banks` 目录；返回规范化后的真实路径。
///
/// S-P2-3：manifest 支持手工清单（文档化用法），`file` 是**不可信输入**。
/// 旧实现直接 `banks_dir.join(file)` 读文件，`../outside/x.json` 能越出 `--banks`
/// 只读任意可解析成 `ExamBank` 的 JSON（已动态复现）；Windows 上 `Path::join`
/// 遇到绝对路径还会直接替换。
///
/// 防线分两层：
/// 1. 组件级拒绝：绝对路径 / 盘符 / UNC / 根 / `..`（不依赖文件是否存在）；
/// 2. canonicalize 后前缀校验：符号链接按**解析结果**判断，逃出 `--banks` 即拒绝。
fn safe_bank_path(root: &Path, file: &str) -> Result<PathBuf> {
    let rel = Path::new(file);
    if file.trim().is_empty() {
        anyhow::bail!("清单里有空的题库文件路径");
    }
    if rel.is_absolute() {
        anyhow::bail!(
            "清单里的题库路径必须是相对 --banks 目录的相对路径，不能是绝对路径：{file:?}"
        );
    }
    for comp in rel.components() {
        use std::path::Component;
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => {
                anyhow::bail!("清单里的题库路径不能包含 `..`（禁止越出 --banks 目录）：{file:?}")
            }
            Component::RootDir | Component::Prefix(_) => anyhow::bail!(
                "清单里的题库路径不能是绝对路径/盘符/UNC 路径，必须相对 --banks 目录：{file:?}"
            ),
        }
    }
    let joined = root.join(rel);
    let canonical = joined.canonicalize().with_context(|| {
        format!(
            "读取题库 {} 失败（请确认文件存在，且清单里的 file 是相对 --banks 目录的路径）",
            joined.display()
        )
    })?;
    if !canonical.starts_with(root) {
        anyhow::bail!(
            "清单里的题库路径逃出了 --banks 目录（可能是符号链接指向外部文件），已拒绝：{file:?}"
        );
    }
    Ok(canonical)
}

fn load_banks(dir: &std::path::Path, files: &[String]) -> Result<Vec<ExamBank>> {
    // `--banks` 本身也必须先规范化，才能用它做前缀校验（符号链接的 /var vs /private/var 之类）。
    let root = dir
        .canonicalize()
        .with_context(|| format!("解析 --banks 目录 {} 失败（请确认目录存在）", dir.display()))?;
    let mut out = Vec::new();
    for f in files {
        let path = safe_bank_path(&root, f)?;
        // 题库是教师自己准备的文件，但「被替换成超大文件」同样能让打包机 OOM（P3-4）。
        let bytes = container::read_file_capped(&path, container::MAX_SMALL_TEXT_BYTES, "题库")
            .with_context(|| {
                format!(
                    "读取题库 {} 失败（请确认文件存在，且清单里的 file 是相对 --banks 目录的路径）",
                    path.display()
                )
            })?;
        // 单独处理编码错误：`read_to_string` 只会报 "stream did not contain
        // valid UTF-8"，管理员看到会一头雾水。中文题库最常见的坑就是用
        // 记事本存成了 GBK。
        let text = String::from_utf8(bytes).map_err(|_| {
            anyhow::anyhow!(
                "题库 {} 不是 UTF-8 编码。\n\
                 请用支持 UTF-8 的编辑器另存（Windows 记事本选「UTF-8」；\n\
                 VS Code 右下角点击编码 → Save with Encoding → UTF-8）。",
                path.display()
            )
        })?;
        let mut bank: ExamBank = serde_json::from_str(strip_bom(&text))
            .with_context(|| format!("解析题库 {}", path.display()))?;
        bank.normalize_qtypes();
        bank.validate()
            .map_err(|e| anyhow::anyhow!("题库 {f} 校验失败: {e}"))?;
        out.push(bank);
    }
    Ok(out)
}

/// `build()` 的输入。参数超过 7 个时打包成结构体，避免一长串位置参数。
struct BuildRequest {
    manifest_path: PathBuf,
    banks_dir: PathBuf,
    stub_path: PathBuf,
    out_path: PathBuf,
    allow_weak_kdf: bool,
    force: bool,
    /// 主密钥 hex。用 `Zeroizing<String>` 持有：调用方转成 32 字节密钥后立即 drop，
    /// 不留 master 明文在堆上等进程崩溃转储（P3-10）。
    master_hex: zeroize::Zeroizing<String>,
    emit_keyfile: Option<PathBuf>,
    embed_key: bool,
    pin_login: bool,
    emit_pins: Option<PathBuf>,
    /// `Some(true/false)` = 命令行显式指定；`None` = 取 manifest。
    capture_guard: Option<bool>,
    /// 明确允许「内嵌了 K_manifest 的学生端」当模板（默认拒绝，S-P2-2）。
    allow_embedded_stub: bool,
}

/// 以「私有」方式写出敏感文本（K_manifest / PIN 表）。
///
/// S-P2-4（`.gitignore` 红线）的代码侧约定：builder 直接产出的敏感文件只有
/// 两种——`--emit-keyfile`（约定名 `kmanifest.txt`，header 加密密钥 + 答题卡 IKM）
/// 与 `--emit-pins`（约定名 `pins.csv`，可直接冒名登录）。两者都已写进
/// 仓库 `.gitignore`（含 `*.kmanifest`、`pins.csv` 等同类名），
/// `scripts/check-release-hygiene.sh` 会用 `git check-ignore` 自检；
/// 新增同类输出名时必须同步 `.gitignore`，否则教师 `git add -A` 会把密钥/名册提交进公开仓库。
///
/// P3：`OpenOptions::mode(0o600)` **只对新建文件生效**——目标已存在且被别的工具
/// 建成了 0644 时，再写还是 0644（同机其他用户可读 PIN → 可冒名登录）。
/// 旧实现只在 `emit_keyfile` 分支里补了一次 chmod，PIN 表两条路径都没有。
/// 现在统一在写完收窄一次，所有敏感输出一个语义。
///
/// Windows 侧没有 POSIX mode，也不做 DACL 收紧（R2-N2，`secure_fs` 统一实现属
/// 后续加固项）；调用方不要把文件输出到共享目录。
fn write_private(path: &std::path::Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .with_context(|| format!("写入 {}", path.display()))?;
    f.write_all(data)
        .with_context(|| format!("写入 {}", path.display()))?;
    drop(f);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(path)
            .with_context(|| format!("读取 {} 权限失败", path.display()))?
            .permissions();
        perm.set_mode(0o600);
        if let Err(e) = std::fs::set_permissions(path, perm) {
            // 收窄失败不阻断打包（文件已经写出去了），但必须让教师知道。
            eprintln!(
                "⚠ 警告：无法把 {} 的权限收紧到 0600（{e}）；请确认它不在共享目录里。",
                path.display()
            );
        }
    }
    Ok(())
}

/// 命令行三态与 manifest 的合并规则。
///
/// `Some(true/false)` = 命令行显式指定（`--capture-guard` / `--no-capture-guard`）；
/// `None` = 没给，沿用 manifest（管理端勾选框）。单独抽出来是为了能单测，
/// 不必真的打一个包。
fn effective_capture_guard(manifest_value: bool, flag: Option<bool>) -> bool {
    flag.unwrap_or(manifest_value)
}

/// 构建期信封生成的并行度：`min(rayon 线程数, 信封数)`。
///
/// P2 根因：旧实现用 `available_parallelism()` 估并行度，但真正并行的是 rayon 的
/// `par_iter`，而 rayon 线程数可被 `RAYON_NUM_THREADS` 覆盖：
///
/// - env 调大 ⇒ 实际峰值超过预算却按 CPU 数估 ⇒ OOM 保护被绕过；
/// - env 调小 ⇒ 仍按 CPU 数误拒，教师照建议设置后依然失败。
///
/// 所以这里与 rayon 读同一个环境变量。取值语义与 rayon 一致：
/// 0 / 非法值回落到默认并行度（可用核数）。
///
/// 信封数取 `total_envelopes`（总信封数）是保守上界：场次是串行 `for` 循环，
/// 真正同时生成的信封不会超过它，按它估不会低估峰值。
fn effective_parallelism(
    rayon_num_threads: Option<&str>,
    available_parallelism: usize,
    total_envelopes: usize,
) -> usize {
    let rayon_threads = rayon_num_threads
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(available_parallelism);
    rayon_threads.max(1).min(total_envelopes.max(1))
}

/// 从真实环境读取并行度（`RAYON_NUM_THREADS` 优先，其次可用核数）。
fn build_parallelism(total_envelopes: usize) -> usize {
    let env_value = std::env::var("RAYON_NUM_THREADS").ok();
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    effective_parallelism(env_value.as_deref(), available, total_envelopes)
}

fn build(req: BuildRequest) -> Result<()> {
    let BuildRequest {
        manifest_path,
        banks_dir,
        stub_path,
        out_path,
        allow_weak_kdf,
        force,
        master_hex,
        emit_keyfile,
        embed_key,
        pin_login,
        emit_pins,
        capture_guard,
        allow_embedded_stub,
    } = req;

    // 输出/输入路径冲突保护：否则 `--emit-pins` 可以覆盖 exe，或 `--out`
    // 覆盖 manifest/stub，导致“打包成功但文件被 CSV/密钥覆盖”。
    let abs = abs_for_compare;
    let out_abs = abs(&out_path);
    for (label, p) in [
        ("manifest", manifest_path.as_path()),
        ("stub", stub_path.as_path()),
    ] {
        anyhow::ensure!(
            out_abs != abs(p),
            "输出路径不能与 {label} 相同：{}",
            out_path.display()
        );
    }
    // P2/P3：敏感输出（PIN 表 / K_manifest）此前**没有任何保护**——不查同路径、
    // 不要求 --force，直接 truncate 覆盖。一次手误就能把 manifest/stub/输出包
    // 换成几十字节文本，且退出码还是 0。这里统一套用 `build --out` 的语义：
    // 不能与任一输入同路径；目标已存在必须 --force。
    let input_files: Vec<(&str, &std::path::Path)> = vec![
        ("输出包 --out", out_path.as_path()),
        ("manifest", manifest_path.as_path()),
        ("stub", stub_path.as_path()),
    ];
    if let (Some(pins), Some(keyfile)) = (emit_pins.as_deref(), emit_keyfile.as_deref()) {
        anyhow::ensure!(
            abs(pins) != abs(keyfile),
            "--emit-pins 与 --emit-keyfile 不能是同一个文件（会互相覆盖）：{}",
            pins.display()
        );
    }
    if let Some(p) = emit_pins.as_deref() {
        ensure_safe_output(p, force, "PIN 表（--emit-pins）", &input_files)?;
    }
    if let Some(p) = emit_keyfile.as_deref() {
        let mut inputs = input_files.clone();
        if let Some(pins) = emit_pins.as_deref() {
            inputs.push(("PIN 表 --emit-pins", pins));
        }
        ensure_safe_output(p, force, "K_manifest（--emit-keyfile）", &inputs)?;
    }
    // P3-4：清单也是外部来源（管理端导出/手工清单），读取前限大小。
    let manifest_bytes =
        container::read_file_capped(&manifest_path, container::MAX_SMALL_TEXT_BYTES, "清单")
            .with_context(|| format!("读取清单 {}", manifest_path.display()))?;
    let manifest_text = String::from_utf8(manifest_bytes)
        .with_context(|| format!("清单 {} 不是 UTF-8 文本", manifest_path.display()))?;
    // P3：Windows 记事本「UTF-8 with BOM」是教师最常见的保存格式；管理端 Python
    // 用 utf-8-sig 能吃，Rust 侧不去掉就会报 `expected value at line 1 column 1`。
    let manifest: Manifest =
        serde_json::from_str(strip_bom(&manifest_text)).context("解析 manifest")?;

    // 构建期校验：场次引用的题库文件必须存在，且抽题数不能超过题量。
    // 这类错误必须在打包时就炸，绝不能留到考场上。
    let master = crypto::master_from_hex(&master_hex).context("解析主密钥")?;
    // P3-10：master 已转成 32 字节 `Zeroizing`，hex 字符串立即清零，不再长驻内存。
    drop(master_hex);
    let salt = hex::decode(&manifest.salt).context("manifest.salt 必须是 hex")?;
    // P3：argon2 的硬下限是 8 字节 salt。弱参数分支只警告、不校验长度，
    // 于是 `--allow-weak-kdf` + salt="00" 会先打印「开始打包」再以英文
    // `salt is too short` 失败；教师既看不懂也不知道改哪里。前置成中文校验。
    anyhow::ensure!(
        salt.len() >= 8,
        "manifest.salt 太短：{} 字节（至少 8 字节 = 16 个十六进制字符；生产要求 {} 字节 = 32 个十六进制字符）。\n\
         请修改清单里的 salt 后重新打包。",
        salt.len(),
        crypto::KdfParams::PROD_MIN_SALT_LEN
    );

    // 生产强度校验：管理端有同样的下限，但 `--manifest` 是文档化的官方
    // 用法，手工写清单会完全绕过 Python 校验。弱参数的包能被正常构建，
    // 但名单可在秒级被枚举完——必须在打包这一步拦住。
    let kdf = manifest.kdf;
    let weak =
        !kdf.meets_production_strength() || salt.len() < crypto::KdfParams::PROD_MIN_SALT_LEN;
    if weak {
        let detail = format!(
            "KDF: Argon2id(m={}, t={}, p={})，salt {} 字节",
            kdf.m_cost,
            kdf.t_cost,
            kdf.p_cost,
            salt.len()
        );
        if allow_weak_kdf {
            println!("⚠ 警告：使用弱 KDF/salt 打包（{detail}）——仅限演示，切勿分发。");
        } else {
            anyhow::bail!(
                "KDF/salt 低于生产强度，拒绝打包：{detail}\n\
                 要求 m_cost ≥ {}、t_cost ≥ {}、salt ≥ {} 字节。\n\
                 弱参数会让名单在几秒内被枚举完，等于放弃名单保密。\n\
                 仅用于演示/测试时，加 --allow-weak-kdf 显式放行。",
                crypto::KdfParams::PROD_MIN_M_COST,
                crypto::KdfParams::PROD_MIN_T_COST,
                crypto::KdfParams::PROD_MIN_SALT_LEN
            );
        }
    }
    // stub 是教师指定的文件：读之前先限大小（P3-4），再用统一 API 判密钥状态（S-P2-2）。
    //
    // **顺序很重要**：stub 的所有硬拒绝（已打包 / 内嵌密钥 / 旧版不支持截屏防护）
    // 都排在「⏳ 开始打包」与任何 Argon2 信封生成**之前**。旧实现只在这里查密钥
    // 标记，`looks_already_packed` 直到最后 append payload 才执行——误把上一场
    // 成品当模板时，先花几分钟/十几分钟生成几万个信封，最后一步才报错（P3）。
    let stub = container::read_file_capped(&stub_path, container::MAX_PACKAGE_FILE_BYTES, "stub")
        .with_context(|| format!("读取 stub {}", stub_path.display()))?;
    if container::looks_already_packed(&stub) {
        anyhow::bail!(
            "stub 本身已经是打包好的学生端（检测到已内嵌的 payload，文件尾部可能是 EXAMTAIL）：{}\n\
             请用未打包的 stub-template.exe 作为模板；\
             把已打包的 exe（包括末尾被截断的旧包）当模板会把上一场的数据一起打进新包。",
            stub_path.display()
        );
    }
    let stub_state = container::stub_key_state(&stub);
    // S-P2-2：**默认拒绝内嵌了 K_manifest 的学生端当模板**。
    //
    // 为什么：编译期嵌了密钥的 client 只对「同一把 K_manifest」的包有效；教师拿它
    // 复用打另一场包，学生会全部报「编译期嵌入的 K_manifest 与包内嵌的不一致」；
    // 若它嵌入的是真实密钥，还可能被当发布模板发出去（泄漏 K_manifest）。
    // 历史流程（`--emit-keyfile` → EXAM_KEYFILE 编译）确有需要的人，用
    // `--allow-embedded-stub` 显式放行（必须是同一把密钥）。
    if stub_state == container::StubKeyState::Embedded {
        if !allow_embedded_stub {
            anyhow::bail!(
                "stub 内嵌了 K_manifest（EXAMKEY:EMBEDDED），不能当模板：{}\n\
                 模板必须是**未内嵌的 stub-template**（发布包里的 stub-template.exe）；\
                 用内嵌密钥的学生端打另一场的包，学生机会全部报\
                 「编译期嵌入的 K_manifest 与包内嵌的不一致」，\
                 而把它作为发布模板还会泄漏 K_manifest。\n\
                 如果你确认这把编译期密钥与本包的 K_manifest 一致（例如刚用同一 master \
                 的 --emit-keyfile 构建），可加 --allow-embedded-stub 显式放行。",
                stub_path.display()
            );
        }
        // P3：放行不是「已验证」。builder 无法从混淆后的二进制里取出编译期密钥，
        // 必须把「没校验」和失败后果说出来，不能让维护者以为已经确认过。
        println!("{}", embedded_stub_allow_warning(&stub_path));
    }
    let stub_kind = classify_stub(&stub);
    // 旧 stub（本项目 client 产物、但没有 v1.11 能力标记）不认识包里的
    // `capture_guard` 字段：勾了「禁止截屏」也静默不生效，老师会拿到一个
    // 「看起来开了、实际没开」的包。这里在打包期就拒绝，并且错误里给出两条
    // 可操作出路（换 stub / 显式关闭）。
    //
    // **只拦「本项目旧 client」**：完全陌生的 exe 保持原来的「警告并继续」语义
    // （`scripts/verify-embed.sh` 有既有用例依赖它），否则等于回归了仓库验收脚本。
    let capture_guard_on = effective_capture_guard(manifest.capture_guard, capture_guard);
    if capture_guard_on && stub_kind == StubKind::LegacyClient {
        anyhow::bail!(
            "学生端 stub 不支持截屏防护（需 v1.11+），拒绝在「禁止截屏」开启时打包：{}\n\
             这个 stub 是本项目的旧版学生端（< v1.11）：包里写入了防护策略，但它会忽略，\
             现场表现为「勾了禁止截屏、学生照样能截屏/录屏」。\n\
             解决办法：\n\
             ① 换用 v1.11 及以上学生端作为 stub（发布包里的 stub-template.exe）；\n\
             ② 若确实需要关闭防护（例如远程录屏巡考），显式加 --no-capture-guard 重新打包。",
            stub_path.display()
        );
    }
    manifest.time.validate().map_err(anyhow::Error::msg)?;

    // 清单自身校验（时间窗倒挂、重复学号、场次编号重复）。
    // build_payload 内部也会做，这里提前给出带上下文的报错。
    container::validate_sessions(&manifest.sessions).context("清单校验失败")?;

    // 收集所有场次引用到的题库文件。
    let mut files: Vec<String> = manifest
        .sessions
        .iter()
        .flat_map(|s| {
            s.exams
                .iter()
                .map(|e| e.file.clone())
                .chain(s.sections.iter().map(|sec| sec.file.clone()))
        })
        .collect();
    files.sort();
    files.dedup();
    let banks = load_banks(&banks_dir, &files)?;

    // 构建期硬校验：清单引用的题库必须存在，且抽题数不能超过题量。
    // build_payload 内部也会校验，这里提前给出更友好的报错（带文件名）。
    for s in &manifest.sessions {
        for e in &s.exams {
            let bank = container::match_bank(&e.file, &banks).ok_or_else(|| {
                anyhow::anyhow!(
                    "场次 {} 引用的题库 {} 匹配不到（可用 exam_id: {}）",
                    s.session_id,
                    e.file,
                    banks
                        .iter()
                        .map(|b| b.exam_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            let pick = e.pick.unwrap_or(bank.pick);
            anyhow::ensure!(
                pick as usize <= bank.questions.len(),
                "场次 {} 的题库 {} 要求抽 {pick} 题，但题库只有 {} 题",
                s.session_id,
                e.file,
                bank.questions.len()
            );
        }
        let mut section_need: std::collections::HashMap<(String, u8), u32> =
            std::collections::HashMap::new();
        let mut bank_need: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();
        for sec in &s.sections {
            let bank = container::match_bank(&sec.file, &banks).ok_or_else(|| {
                anyhow::anyhow!(
                    "场次 {} 的大题 {} 引用的题库 {} 匹配不到",
                    s.session_id,
                    sec.title,
                    sec.file
                )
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
                anyhow::ensure!(
                    (*need as usize) <= available,
                    "场次 {} 的题库 {} 难度 {} 多个部分共需 {} 题，只有 {} 题",
                    s.session_id,
                    bank.exam_id,
                    part.difficulty,
                    need,
                    available
                );
                anyhow::ensure!(
                    (*bank_total as usize) <= bank.questions.len(),
                    "场次 {} 的题库 {} 多个部分共需 {} 题，题库只有 {} 题",
                    s.session_id,
                    bank.exam_id,
                    bank_total,
                    bank.questions.len()
                );
            }
        }
    }

    // 注意：不再在这里改写 bank.pick。清单的 pick 覆盖由 build_payload
    // 解析成 picks 表写入 data 段，客户端抽题时读取该表。
    // 之前在这里改写 bank.pick 的做法是错的：exam_id 与文件名对不上时会静默失效。
    //
    // 先报个预计耗时：每个学生每场都要跑一次 Argon2id，
    // 大规模清单（如 50 场 × 1000 人 = 5 万个信封）可能要好几分钟，
    // 没有提示的话管理员会以为程序卡死。
    let total_envelopes: usize = manifest.sessions.iter().map(|s| s.students.len()).sum();

    // P3-5：信封是并行生成的，**每个线程一份 Argon2 工作内存**（≈ m_cost KiB）。
    // m_cost 上限 1 GiB 是为了兼容包内参数，但「1 GiB × 20 线程 ≈ 20 GiB」会让
    // 教师机 OOM。构建前按**真实并行度**（rayon 线程数，尊重 RAYON_NUM_THREADS）
    // 估峰值并做预算检查；读取包内 header 时仍只按 KdfParams::validate 的范围校验
    // （旧包不能因构建机内存被拒）。
    let parallel_threads = build_parallelism(total_envelopes);
    crypto::check_build_kdf_budget(manifest.kdf, parallel_threads).map_err(anyhow::Error::msg)?;

    if total_envelopes > 0 {
        // 不估算总时长：Argon2 的实际耗时受内存带宽影响很大，
        // 估算值经常与实际差数倍，给错误数字比不给更糟。
        // 只报"单价 × 数量"，管理员自己就能判断量级。
        println!(
            "⏳ 开始打包：{} 个场次，{} 个学生信封，Argon2id(m={}KiB, t={}, p={})，并行生成（{} 线程）",
            manifest.sessions.len(),
            total_envelopes,
            manifest.kdf.m_cost,
            manifest.kdf.t_cost,
            manifest.kdf.p_cost,
            parallel_threads
        );
        println!("   参考：m=65536/t=3 时单次约 91ms；缓存命中前请耐心等待，不要中断。");
    }

    let pins = if pin_login {
        use rand::Rng;
        let mut map = std::collections::HashMap::new();
        for s in &manifest.sessions {
            for &sid in &s.students {
                // 100000–999999：始终 6 位且无前导 0，避免 Excel/CSV 把 028879 显示成 28879。
                let pin = format!("{:06}", rand::rng().random_range(100_000..1_000_000u32));
                map.insert((s.session_id, sid), pin.clone());
            }
        }
        if emit_pins.is_none() {
            anyhow::bail!("--pin-login 必须配合 --emit-pins 导出 PIN 表");
        }
        Some(map)
    } else {
        None
    };

    let payload = container::build_payload_with_options(
        &master,
        &banks,
        &manifest.sessions,
        &salt,
        manifest.kdf,
        embed_key,
        pins.as_ref(),
        Some(&manifest.time),
        manifest.student_review,
        capture_guard_on,
    )
    .context("构建 payload")?;

    // stub 身份提示：完全陌生的 exe 只警告（不拦），与 v1.11.0 的既有行为一致
    // ——`verify-embed.sh` 的「非本项目 exe 被正确识别」用例盯的就是这行文案。
    if let Some(warning) = stub_warning(stub_kind, &stub_path) {
        println!("{warning}");
    }

    let sfx = container::append_payload_to_exe(&stub, &payload)?;

    // 覆盖保护：默认不覆盖，避免"上一次的包被静默换掉"。
    if out_path.exists() && !force {
        anyhow::bail!(
            "输出文件已存在：{}\n\
             加 --force 覆盖，或换一个文件名。\n\
             （直接覆盖会让人分不清手里的是哪一次打包的产物。）",
            out_path.display()
        );
    }

    // 原子写：先写同目录的 .tmp，再 rename 覆盖目标。
    // 旧实现直接 fs::write，中途被打断（Ctrl-C / 磁盘满）会留下一个
    // 看起来正常、其实是截断的 exe —— 教师很可能直接发给学生。
    let tmp_path = out_path.with_file_name(format!(
        "{}.tmp",
        out_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "out.exe".into())
    ));
    let write_result = (|| -> Result<()> {
        std::fs::write(&tmp_path, &sfx)
            .with_context(|| format!("写出临时文件 {}", tmp_path.display()))?;

        // Unix 上必须补执行位：新建文件是 0644，学生端直接运行会
        // "Permission denied"（CI 实测退出码 126）。Windows 无此概念。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&tmp_path)?.permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&tmp_path, perm)?;
        }

        // Windows 上 rename 到已存在的文件会失败，先删掉目标。
        if out_path.exists() {
            std::fs::remove_file(&out_path).with_context(|| {
                format!(
                    "无法替换输出文件 {}（可能正在运行、被杀毒软件/OneDrive 占用或只读）。\
                     请关闭正在运行的学生端，或另存为新文件名。",
                    out_path.display()
                )
            })?;
        }
        std::fs::rename(&tmp_path, &out_path)
            .with_context(|| format!("移动到 {}", out_path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result?;

    if let (Some(path), Some(map)) = (&emit_pins, &pins) {
        let mut rows: Vec<((u32, u64), String)> =
            map.iter().map(|(k, v)| (*k, v.clone())).collect();
        rows.sort_by_key(|((s, t), _)| (*s, *t));
        let mut csv = String::from("\u{feff}场次,学号,PIN\n");
        for ((sid, stu), pin) in rows {
            csv.push_str(&format!("{sid},{stu},{pin}\n"));
        }
        write_private(path, csv.as_bytes())?;
        println!("PIN 表已导出：{}", path.display());
    }

    let total_students: usize = manifest.sessions.iter().map(|s| s.students.len()).sum();
    println!("✔ 已生成 {}", out_path.display());
    println!("  payload 大小: {} 字节", payload.len());
    println!("  payload SHA256: {}", container::payload_hash(&payload));
    println!("  场次: {}", manifest.sessions.len());
    if embed_key {
        println!("  ✔ 已内嵌密钥：学生双击 exe 输入学号即可，无需任何参数或密钥文件。");
    } else {
        println!(
            "  ⚠ 未内嵌密钥（--no-embed-key）：学生端需要教师下发的 K_manifest。\n\
             用 --emit-keyfile 导出 kmanifest.txt，开考时放到学生端同目录（或 --kmanifest-file /\n\
             EXAM_KMANIFEST）。这能阻止「开考前拿到包的人」直接解题，但开考后学生可读到该文件。"
        );
    }
    println!("  学生信封: {total_students} 个（每个学生一个，包内不含学号明文）");
    println!(
        "  KDF: Argon2id(m={}, t={}, p={})",
        manifest.kdf.m_cost, manifest.kdf.t_cost, manifest.kdf.p_cost
    );
    // 防护状态显式打印：管理端成功框/日志也要给老师一句「现在到底是开着还是关着」，
    // 避免「勾了但没生效」与「关了但以为开着」两种现场事故。
    if capture_guard_on {
        println!("  截屏防护：已启用（需 v1.11+ 学生端；Windows 上截图/录屏里窗口变黑）");
    } else {
        println!("  截屏防护：已关闭（学生可截屏/录屏）");
    }

    // 密钥状态在 payload 组装时已打印，这里只补一句分发提示。
    if embed_key {
        println!("  学生分发：把本文件发给学生，双击 → 输入学号 → 考试。");
    }

    // 输出 K_manifest，供学生端编译时嵌入（使其免输 master）。
    if let Some(path) = emit_keyfile {
        let k_manifest = container::manifest_key(&master);
        // write_private 内部统一收窄权限（P3：旧实现只在本分支补 chmod，
        // PIN 表路径没有，行为不一致）。
        write_private(&path, hex::encode(k_manifest).as_bytes())?;
        println!("\n✔ 已输出 K_manifest 到 {}", path.display());
        println!("  （可选）用它重新编译学生端，可让密钥编译进 binary 而非包内：");
        println!("    $env:EXAM_KEYFILE = \"{}\"", path.display());
        println!("    cargo build --release -p client");
        println!(
            "  ⚠ 编译期嵌了密钥的学生端**不能**直接当 --stub 模板（builder 默认拒绝）；\
             只有确认是同一把 K_manifest 时才加 --allow-embedded-stub。"
        );
        println!("  ⚠ 这是 K_manifest 而非 master：泄漏后只能看到场次安排，拿不到题目。");
    }
    Ok(())
}

/// 在字节流里查找子串（stub 里嵌入了状态标记，用于判断是否已内嵌密钥）。
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// 学生端 stub 里声明「支持 v1.11 截屏防护」的能力标记。
///
/// 与 `crates/client/src/capture_guard.rs::STUB_CAPABILITY_MARKER` 必须逐字一致
/// （client 用 `black_box` 保证它被链接进二进制，见那里的注释）。
const STUB_CAPTURE_GUARD_MARKER: &str = "EES-CAPABILITY:capture-guard-v1";

/// stub 能力分类。
///
/// 分「本项目新/旧 client」与「完全陌生 exe」是有原因的：
/// - 本项目 client 带 `EXAMKEY:PLAIN|EMBEDDED` 标记，能证明它是本项目的产物；
///   其中缺 v1.11 能力标记的就是**旧版**，开启截屏防护时必须拒绝打包（否则静默失效）；
/// - 完全陌生的 exe 保持 v1.11.0 的「⚠ 警告并继续」语义，不能一刀切拒绝——
///   `scripts/verify-embed.sh` 有既有验收用例依赖「陌生 exe 能打出包并给出警告」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StubKind {
    /// 本项目 v1.11+ client：带截屏防护能力标记。
    CurrentClient,
    /// AppImage 打包的学生端：内容在 squashfs 里被压缩，**静态扫描读不到能力标记**。
    /// 不能当旧版拒绝（会打断 Linux 发布流水线），也不能当已验证通过——
    /// 只能提示老师确认版本（AppImage 由本仓库 `scripts/build-linux.sh` 从当前源码构建）。
    UnverifiedAppImage,
    /// 本项目旧版 client（< v1.11）：有密钥状态标记、缺能力标记。
    LegacyClient,
    /// 完全陌生的 exe：没有任何本项目标记。
    Foreign,
}

/// AppImage type-2 的魔数在 ELF e_ident 偏移 8 处：`AI\x02`。
///
/// 为什么先认 AppImage 再认 `EXAMKEY` 标记：AppImage 里的 client 二进制被 squashfs
/// 压缩，`EXAMKEY:PLAIN` 可能出现在外层 runtime 的字符串里、能力标记却读不到——
/// 这正是 CI 上 `stub-template-x86_64.AppImage` 被误判成旧版并拒绝打包的原因。
fn is_appimage(bytes: &[u8]) -> bool {
    bytes.get(8..11) == Some(b"AI\x02".as_slice())
}

/// 判定 stub 属于哪一类（只做能力声明检测，不真正运行 stub）。
///
/// 为什么不跑 `stub --version`：打包机可能不是 Windows、无法执行 stub；
/// 且版本号无法证明该二进制真的实现了 capture_guard（fork/裁剪构建可能同版本号但缺功能）。
fn classify_stub(stub: &[u8]) -> StubKind {
    if contains_bytes(stub, STUB_CAPTURE_GUARD_MARKER.as_bytes()) {
        return StubKind::CurrentClient;
    }
    // AppImage 的内容被压缩：标记扫描必然失败，不能据此判成旧版。
    if is_appimage(stub) {
        return StubKind::UnverifiedAppImage;
    }
    // 有密钥状态标记 = 本项目的 client 产物（旧版），不是随便一个 exe。
    if contains_bytes(stub, b"EXAMKEY:PLAIN") || contains_bytes(stub, b"EXAMKEY:EMBEDDED") {
        return StubKind::LegacyClient;
    }
    StubKind::Foreign
}

/// `--allow-embedded-stub` 放行时的风险提示文案（抽成函数以便单测）。
///
/// 必须明确说出「没有校验编译期密钥与本包是否一致」——P3 的问题是旧实现放行时
/// **完全静默**，维护者会以为 builder 已经确认过一致性；一旦不一致，产物是
/// 「全部学生解不开」的现场事故。
fn embedded_stub_allow_warning(stub_path: &std::path::Path) -> String {
    format!(
        "⚠ 警告：已用 --allow-embedded-stub 放行内嵌 K_manifest 的 stub：{}\n\
         builder **无法校验**它编译期嵌入的密钥与本包 K_manifest 是否一致；\n\
         若不一致，全部学生会报「编译期嵌入的 K_manifest 与包内嵌的不一致」而打不开卷。\n\
         仅在能确认这就是同一把密钥时（例如刚用同一 master 构建）才应使用本开关。",
        stub_path.display()
    )
}

/// 打包时给老师的 stub 身份提示（`None` = 本项目 client，无需提示）。
fn stub_warning(kind: StubKind, stub_path: &std::path::Path) -> Option<String> {
    match kind {
        StubKind::CurrentClient | StubKind::LegacyClient => None,
        StubKind::UnverifiedAppImage => Some(
            "⚠ 警告：stub 是 AppImage（内容被压缩），无法静态确认它是否支持截屏防护。\n\
             如果它是用本仓库 v1.11+ 的 scripts/build-linux.sh 构建的，则支持；\n\
             若是旧 AppImage，包里的防护策略会被忽略（学生端照常可截屏）。\n\
             请确认学生端版本，或改用 v1.11+ 的 stub-template。"
                .to_string(),
        ),
        StubKind::Foreign => Some(format!(
            "⚠ 警告：stub 里没有密钥状态标记（{}）。\n\
             这可能不是本项目的 client 构建产物，或版本过旧。",
            stub_path.display()
        )),
    }
}

/// S-P2-2：检查一个 stub 能否用于发布，返回进程退出码
/// （0 通过 / 2 不可用 / 3 无法确认）。
///
/// 这是给 `make-release-zip.sh`、`build_exe.py`、`verify-embed.sh`、发布预检用的
/// **可复用闸门**：发布链在选模板前调用它，拒绝把内嵌真实 `K_manifest` 的学生端
/// 或「本身已是打包好的学生端」当公开 Release 的 stub-template。
/// 脚本侧按退出码判断（不解析人类文案；需要结构化输出时用 `--json`）。
///
/// 判据：
/// - **已打包优先**（`container::looks_already_packed`）：完整包（尾部 `EXAMTAIL`）
///   与**末尾被截断 16 字节的旧包**都算——后者只看尾部 8 字节会漏（P3-9），
///   而打包文件的前半段仍可能是 PLAIN stub，所以必须在密钥状态之前判断；
/// - `Plain`：`EXAMKEY:PLAIN` → 0；
/// - `Embedded`：`EXAMKEY:EMBEDDED` → 2（**拒绝**）；
/// - `Unknown`：AppImage（内容压缩）或非本项目产物 → 3，由脚本按产物来源决定；
/// - `--require-capture-guard`（P2）：凡缺 `EES-CAPABILITY:capture-guard-v1`
///   能力标记（含 AppImage 静态扫描读不到的情况）→ 2。默认关，保持旧行为兼容。
fn check_stub(path: &Path, require_capture_guard: bool, as_json: bool) -> Result<i32> {
    let bytes = container::read_file_capped(path, container::MAX_PACKAGE_FILE_BYTES, "stub")
        .with_context(|| format!("读取 stub {}", path.display()))?;
    let packed = container::looks_already_packed(&bytes);
    let key_state = container::stub_key_state(&bytes);
    let kind = classify_stub(&bytes);
    let capability = kind == StubKind::CurrentClient;

    // 已打包判断必须排在密钥标记之前：打包文件的 stub 前缀里仍有 EXAMKEY:PLAIN，
    // 先看密钥标记会把「拿旧包当模板」误判成可用模板。
    let (code, message, stream_stderr) = if packed {
        (
            2,
            format!(
                "✗ stub 本身已经是打包好的学生端（检测到已内嵌的 payload，文件尾部可能是 EXAMTAIL），\
                 不能作发布模板：{}\n\
                 模板必须是**未内嵌、未打包**的 stub-template；\
                 把已打包的 exe（包括末尾被截断的旧包）当模板会把上一场的数据一起打进新包。",
                path.display()
            ),
            true,
        )
    } else if key_state == container::StubKeyState::Embedded {
        (
            2,
            format!(
                "✗ stub 内嵌了 K_manifest（EXAMKEY:EMBEDDED），不能作发布模板：{}\n\
                 模板必须是未内嵌的 stub-template；用内嵌真实密钥的学生端发版会把该场\
                 header/答题卡密钥一起公开。",
                path.display()
            ),
            true,
        )
    } else if require_capture_guard && !capability {
        let reason = match kind {
            StubKind::CurrentClient => unreachable!("能力标记命中时 capability 为真"),
            StubKind::UnverifiedAppImage => {
                "它是 AppImage（内容被 squashfs 压缩），静态扫描读不到能力标记，无法确认"
            }
            StubKind::LegacyClient => {
                "它是本项目的旧版学生端（< v1.11，有密钥状态标记但缺能力标记）"
            }
            StubKind::Foreign => "它没有本项目的能力标记（陌生 exe 或版本过旧）",
        };
        (
            2,
            format!(
                "✗ stub 缺少截屏防护能力标记（{marker}）：{reason}：{}\n\
                 加了 --require-capture-guard 时，模板必须带该标记（v1.11+）；\
                 否则 build 在「禁止截屏」开启时会拒绝这个模板——发布链拿它作闸门会\
                 放过一个必然打包失败的模板。请换用 v1.11+ 的 stub-template（发布包内的 stub-template.exe）。",
                path.display(),
                marker = STUB_CAPTURE_GUARD_MARKER,
            ),
            true,
        )
    } else if key_state == container::StubKeyState::Plain {
        (
            0,
            format!(
                "✔ stub 未内嵌密钥（EXAMKEY:PLAIN）、未打包，可作发布模板：{}",
                path.display()
            ),
            false,
        )
    } else {
        (
            3,
            format!(
                "? 无法确认 stub 是否内嵌密钥（没有本项目标记：陌生 exe / 旧版 / AppImage）：{}\n\
                 发布链应确认它来自本仓库构建流水线，再决定是否放行。",
                path.display()
            ),
            true,
        )
    };

    if as_json {
        // 给发布脚本的结构化契约：退出码仍是权威，JSON 只提供原因分类。
        println!(
            "{}",
            serde_json::json!({
                "ok": code == 0,
                "exit_code": code,
                "stub": path.display().to_string(),
                "packed": packed,
                "key_state": match key_state {
                    container::StubKeyState::Plain => "plain",
                    container::StubKeyState::Embedded => "embedded",
                    container::StubKeyState::Unknown => "unknown",
                },
                "capability": capability,
                "stub_kind": match kind {
                    StubKind::CurrentClient => "current_client",
                    StubKind::UnverifiedAppImage => "unverified_appimage",
                    StubKind::LegacyClient => "legacy_client",
                    StubKind::Foreign => "foreign",
                },
                "require_capture_guard": require_capture_guard,
                "message": message,
            })
        );
    } else if stream_stderr {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
    Ok(code)
}

fn verify(package: PathBuf, master_hex: &str) -> Result<()> {
    let bytes = container::read_file_capped(
        package.as_path(),
        container::MAX_PACKAGE_FILE_BYTES,
        "考试包",
    )
    .with_context(|| format!("读取 {}", package.display()))?;
    let payload = container::extract_payload(&bytes).context("提取 payload")?;
    let master = crypto::master_from_hex(master_hex)?;
    // K_manifest 用空 salt 派生，所以这里能直接解开 header。
    let k_manifest = crypto::hkdf_derive(&master, b"", "manifest");
    let (header, blob_area) = container::parse_header(payload, &k_manifest)
        .context("解 header 失败：主密钥错误或包已损坏")?;
    let _salt = hex::decode(&header.salt).context("header.salt 不是合法 hex")?;

    println!("✔ 包结构校验通过");
    println!("  版本: {}", header.version);
    println!(
        "  KDF: Argon2id(m={}, t={}, p={})",
        header.kdf.m_cost, header.kdf.t_cost, header.kdf.p_cost
    );
    println!("  场次: {}", header.sessions.len());

    // ⚠ 以下信息属于**管理员视图**：只有持有 master 才能看到。
    // 这恰恰说明了 master 的敏感级别——一旦 master 泄漏，
    // 攻击者就能得到全部场次时间与每场人数（虽然仍拿不到学号）。
    // 因此 master 必须与考试包分开保管，绝不能随包分发。
    let mut total_env = 0usize;
    for s in &header.sessions {
        total_env += s.envelopes.len();
        println!(
            "    #{} {} ~ {}  信封 {} 个",
            s.session_id,
            s.start,
            s.end,
            s.envelopes.len()
        );
        let off = s.data_off as usize;
        let len = s.data_len as usize;
        anyhow::ensure!(
            off.checked_add(len)
                .is_some_and(|end| end <= blob_area.len()),
            "场次 {} 的 data 偏移越界（包损坏）",
            s.session_id
        );
    }

    println!("\n⚠ 以上为管理员视图：场次时间与人数只有持 master 者可读。");
    println!("   包里不含学号明文，信封内容无法在不猜中学号的情况下解开。");
    println!("   总信封数 {total_env} 个（= 各场考生数之和）。");
    Ok(())
}

// ---------------------------------------------------------------- 答题卡收据校验
//
// 服务端（网页模式）在每次新写出 `.eea` 时向 `<answers-dir>/receipts.jsonl` 追加一条
// 链式收据。这里离线校验它：链是否连续、文件哈希是否一致、目录里有没有未收录/缺失。
//
// **边界**：只证明「服务端封存之后没被改」，不证明「这份卡是学生本人填的」（R-02）；
// 服务端被完全控制时链可整条重造。

/// 一条收据需要的最小字段（与 `crates/server/src/receipt.rs` 的写入格式一一对应）。
struct ReceiptAudit {
    receipts: usize,
    /// 同一文件被重新封存时，旧行只是历史（校验以最后一条为权威）。
    superseded: usize,
    verified: usize,
    missing: Vec<String>,
    unlisted: Vec<String>,
    failures: Vec<String>,
    /// `Some(true/false)` = 给了 `--package` 且绑定全部通过/失败；`None` = 未要求。
    binding_ok: Option<bool>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 链式哈希：**必须与服务端 `receipt::chain_hash` 逐字对应**（字段顺序与分隔符固定）。
fn receipt_chain_hash(
    prev: &str,
    file: &str,
    sha256: &str,
    at: u64,
    student: u64,
    session: u32,
) -> String {
    sha256_hex(format!("{prev}|{file}|{sha256}|{at}|{student}|{session}").as_bytes())
}

fn audit_receipts(
    answers_dir: &std::path::Path,
    package: Option<&std::path::Path>,
    master_file: Option<PathBuf>,
) -> Result<ReceiptAudit> {
    use std::collections::{HashMap, HashSet};

    let meta = std::fs::metadata(answers_dir)
        .with_context(|| format!("读取答题卡目录 {}", answers_dir.display()))?;
    anyhow::ensure!(meta.is_dir(), "{} 不是目录", answers_dir.display());

    let mut audit = ReceiptAudit {
        receipts: 0,
        superseded: 0,
        verified: 0,
        missing: Vec::new(),
        unlisted: Vec::new(),
        failures: Vec::new(),
        binding_ok: None,
    };

    let receipt_path = answers_dir.join("receipts.jsonl");
    let mut values: Vec<serde_json::Value> = Vec::new();
    if receipt_path.is_file() {
        // P3-4：收据文件也由外部写入（服务端/被篡改的目录），读之前限大小。
        let bytes =
            container::read_file_capped(&receipt_path, container::MAX_RECEIPTS_FILE_BYTES, "收据")
                .with_context(|| format!("读取 {}", receipt_path.display()))?;
        let text = String::from_utf8(bytes)
            .with_context(|| format!("{} 不是 UTF-8 文本", receipt_path.display()))?;
        for (idx, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<serde_json::Value>(line) {
                Ok(value) => values.push(value),
                Err(e) => {
                    audit
                        .failures
                        .push(format!("收据第 {} 行不是合法 JSON：{e}", idx + 1));
                    // 坏行之后链无法继续校验；保留已解析的行，继续做文件级检查。
                    break;
                }
            }
        }
    } else if answers_dir
        .read_dir()
        .map(|mut it| {
            it.any(|e| {
                e.map(|x| x.file_name().to_string_lossy().ends_with(".eea"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
    {
        audit
            .failures
            .push("目录里有答题卡，但缺少 receipts.jsonl（无法证明这些卡是服务端封存的）".into());
    }

    // ---- 链校验 ----
    let mut prev = String::new();
    let mut chain_broken = false;
    // 权威行 = 每个文件的最后一条收据（索引）。
    let mut last_index: HashMap<String, usize> = HashMap::new();
    for (idx, value) in values.iter().enumerate() {
        let file = value.get("file").and_then(|v| v.as_str()).unwrap_or("");
        let sha256 = value.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
        let hash = value.get("hash").and_then(|v| v.as_str()).unwrap_or("");
        let prev_field = value.get("prev").and_then(|v| v.as_str()).unwrap_or("");
        let v = value.get("v").and_then(|v| v.as_u64()).unwrap_or(0);
        let at = value.get("at").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        let student = value
            .get("student")
            .and_then(|v| v.as_u64())
            .unwrap_or(u64::MAX);
        let session = value
            .get("session")
            .and_then(|v| v.as_u64())
            .unwrap_or(u64::MAX) as u32;
        if v != 1
            || at == u64::MAX
            || student == u64::MAX
            || session == u32::MAX
            || file.is_empty()
            || sha256.len() != 64
            || hash.len() != 64
        {
            audit
                .failures
                .push(format!("收据第 {} 条字段缺失或格式不对", idx + 1));
            chain_broken = true;
            continue;
        }
        if prev_field != prev {
            audit.failures.push(format!(
                "收据第 {} 条 prev 与上一条 hash 不连续（链断）",
                idx + 1
            ));
            chain_broken = true;
        }
        let expect = receipt_chain_hash(prev_field, file, sha256, at, student, session);
        if expect != hash {
            audit.failures.push(format!(
                "收据第 {} 条 hash 与内容重算不一致（链断/被改）",
                idx + 1
            ));
            chain_broken = true;
        }
        prev = hash.to_string();
        audit.receipts += 1;
        last_index.insert(file.to_string(), idx);
    }
    if chain_broken {
        // 失败已逐条记录；继续做文件级检查，让报告尽量完整。
    }

    // 被后续收据覆盖的旧行（同一文件重新封存）。
    let mut seen = HashSet::new();
    for (idx, value) in values.iter().enumerate() {
        let file = value.get("file").and_then(|v| v.as_str()).unwrap_or("");
        if last_index.get(file).copied() != Some(idx) {
            audit.superseded += 1;
        } else {
            seen.insert(file.to_string());
        }
    }

    // ---- 文件级校验（只校验每个文件的最后一条收据）----
    let mut binding_failed = false;
    // P3：包只读一次、header/PIN 表只解一次；循环里复用（旧实现每张卡重读整包）。
    let loaded: Option<LoadedPackage> = match package {
        Some(pkg) => {
            let master_hex = resolve_master(master_file)?;
            let master = crypto::master_from_hex(&master_hex).context("解析主密钥")?;
            let k_manifest = container::manifest_key(&master);
            Some(
                LoadedPackage::load(pkg, &master, &k_manifest)
                    .context("预读考试包（--package）失败")?,
            )
        }
        None => None,
    };
    let mut files_to_check: Vec<(String, String)> = Vec::new();
    for (idx, value) in values.iter().enumerate() {
        let file = value.get("file").and_then(|v| v.as_str()).unwrap_or("");
        if last_index.get(file).copied() != Some(idx) {
            continue;
        }
        let sha256 = value.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
        files_to_check.push((file.to_string(), sha256.to_string()));
    }
    for (file, sha256) in &files_to_check {
        if file.contains('/') || file.contains('\\') || file == "." || file == ".." {
            audit.failures.push(format!("收据里的文件名不合法：{file}"));
            continue;
        }
        let path = answers_dir.join(file);
        // P3-4：目录里的 `.eea` 不一定都由服务端写出（可能被替换成大文件）。
        let card_bytes = match container::read_file_capped(
            &path,
            container::MAX_ANSWER_SHEET_FILE_BYTES,
            "答题卡",
        ) {
            Ok(b) => b,
            Err(_) => {
                audit.missing.push(file.clone());
                continue;
            }
        };
        let actual = sha256_hex(&card_bytes);
        if actual != *sha256 {
            audit
                .failures
                .push(format!("{file} 的 sha256 与收据不一致（文件被改过）"));
            continue;
        }
        audit.verified += 1;

        if let Some(loaded) = loaded.as_ref() {
            match common::answer_sheet::open(&loaded.k_manifest, &card_bytes) {
                Ok(sheet) => match check_binding_loaded(loaded, &sheet) {
                    Ok(true) => {}
                    Ok(false) => {
                        binding_failed = true;
                        audit
                            .failures
                            .push(format!("{file} 与包内原卷绑定不一致（指纹/题目对不上）"));
                    }
                    Err(e) => {
                        binding_failed = true;
                        audit.failures.push(format!("{file} 无法完成绑定校验：{e}"));
                    }
                },
                Err(e) => {
                    binding_failed = true;
                    audit.failures.push(format!("{file} 解密失败：{e}"));
                }
            }
        }
    }
    if package.is_some() {
        audit.binding_ok = Some(!binding_failed);
    }

    // ---- 目录里未收录的 .eea ----
    for entry in std::fs::read_dir(answers_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".eea") && !seen.contains(&name) {
            audit.unlisted.push(name);
        }
    }
    audit.unlisted.sort();
    audit.missing.sort();

    Ok(audit)
}

/// `--json` 输出结构（单独抽出来便于测试字段稳定性；字段增删算对外契约变更）。
fn receipt_report_json(
    audit: &ReceiptAudit,
    answers_dir: &std::path::Path,
    ok: bool,
) -> serde_json::Value {
    serde_json::json!({
        "ok": ok,
        "answers_dir": answers_dir.display().to_string(),
        "receipts": audit.receipts,
        "superseded": audit.superseded,
        "verified": audit.verified,
        "missing": audit.missing,
        "unlisted": audit.unlisted,
        "failures": audit.failures,
        "binding": audit.binding_ok,
    })
}

fn verify_receipts(
    answers_dir: &std::path::Path,
    as_json: bool,
    package: Option<&std::path::Path>,
    master_file: Option<PathBuf>,
) -> Result<i32> {
    let audit = audit_receipts(answers_dir, package, master_file)?;
    let ok = audit.failures.is_empty()
        && audit.missing.is_empty()
        && audit.unlisted.is_empty()
        && audit.binding_ok != Some(false);
    if as_json {
        println!("{}", receipt_report_json(&audit, answers_dir, ok));
    } else {
        println!("答题卡收据校验：{}", answers_dir.display());
        println!(
            "  收据 {} 条（历史/被新收据覆盖 {} 条），文件哈希通过 {} 张",
            audit.receipts, audit.superseded, audit.verified
        );
        if !audit.missing.is_empty() {
            println!("  ✗ 清单里有、目录里缺失：{}", audit.missing.join(", "));
        }
        if !audit.unlisted.is_empty() {
            println!("  ✗ 目录里有、清单未收录：{}", audit.unlisted.join(", "));
        }
        match audit.binding_ok {
            Some(true) => println!("  绑定校验：✓ 与包内原卷一致"),
            Some(false) => println!("  绑定校验：✗ 有答题卡对不上包内原卷"),
            None => println!("  绑定校验：－（未提供 --package）"),
        }
        for failure in &audit.failures {
            println!("  ✗ {failure}");
        }
        println!(
            "结论：{}",
            if ok {
                "✓ 通过（收据链完整、文件与清单一致）"
            } else {
                "✗ 失败（见上面 ✗ 项；收据只证明封存后未被改，不证明作者身份）"
            }
        );
    }
    Ok(if ok { 0 } else { 2 })
}

#[cfg(test)]
mod capture_guard_tests {
    use super::*;

    /// 命令行显式开关必须压过 manifest；没给时沿用 manifest。
    #[test]
    fn cli_flag_overrides_manifest() {
        assert!(
            !effective_capture_guard(true, Some(false)),
            "--no-capture-guard 必须能关掉默认开启"
        );
        assert!(
            effective_capture_guard(false, Some(true)),
            "--capture-guard 必须能强行开启"
        );
        assert!(
            effective_capture_guard(true, None),
            "未指定时沿用 manifest（true）"
        );
        assert!(
            !effective_capture_guard(false, None),
            "未指定时沿用 manifest（false）"
        );
    }

    /// 两个开关都能从命令行解析出来，且同时给出会被 clap 拒绝。
    #[test]
    fn cli_parses_capture_guard_flags() {
        let base = [
            "exam-builder",
            "build",
            "--manifest",
            "m.json",
            "--banks",
            "b",
            "--stub",
            "s",
            "--out",
            "o",
        ];
        let on = Cli::try_parse_from(base.iter().copied().chain(["--capture-guard"]))
            .expect("--capture-guard 应可解析");
        assert!(matches!(
            on.cmd,
            Cmd::Build {
                capture_guard: true,
                ..
            }
        ));

        let off = Cli::try_parse_from(base.iter().copied().chain(["--no-capture-guard"]))
            .expect("--no-capture-guard 应可解析");
        assert!(matches!(
            off.cmd,
            Cmd::Build {
                no_capture_guard: true,
                ..
            }
        ));

        assert!(
            Cli::try_parse_from(
                base.iter()
                    .copied()
                    .chain(["--capture-guard", "--no-capture-guard"])
            )
            .is_err(),
            "两个开关同时出现应报错，避免语义含糊"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::answer_sheet::{AnswerSheet, seal, write_atomic};
    /// 打包策略必须真的写进 header：默认开、CLI 可关、CLI 显式开能压过 manifest。
    #[test]
    fn capture_guard_override_reaches_header() {
        fn header_of(pkg: &std::path::Path, k: &[u8; 32]) -> common::container::Header {
            let bytes = std::fs::read(pkg).unwrap();
            let payload = container::extract_payload(&bytes).unwrap();
            container::parse_header(payload, k).unwrap().0
        }

        let dir = tmpdir("capture-guard-policy");
        let salt = "00112233445566778899aabbccddeeff";

        // 默认：manifest 没写字段、CLI 没给 → 开启（安全选项默认开）。
        let (pkg, k) =
            make_package_with_policy(&dir, &master_hex(), "default.exe", salt, None, None);
        assert!(header_of(&pkg, &k).capture_guard, "默认应为开启");

        // CLI --no-capture-guard → header 里是 false。
        let (pkg, k) =
            make_package_with_policy(&dir, &master_hex(), "off.exe", salt, None, Some(false));
        assert!(
            !header_of(&pkg, &k).capture_guard,
            "--no-capture-guard 必须写进 header"
        );

        // manifest 显式关闭、CLI 显式开启 → CLI 优先。
        let (pkg, k) = make_package_with_policy(
            &dir,
            &master_hex(),
            "force-on.exe",
            salt,
            Some(false),
            Some(true),
        );
        assert!(
            header_of(&pkg, &k).capture_guard,
            "--capture-guard 必须能压过 manifest 的关闭"
        );
    }

    /// stub 分类：本项目新 client / 本项目旧 client / 完全陌生 exe 三条路径必须分清。
    ///
    /// 为什么「陌生 exe」不能被当成旧 client 拦掉：v1.11.0 的 builder 对陌生 stub
    /// 只警告并继续，`scripts/verify-embed.sh` 有一条既有验收用例依赖它。
    #[test]
    fn stub_classification() {
        assert_eq!(classify_stub(VALID_STUB_BYTES), StubKind::CurrentClient);
        assert_eq!(
            classify_stub(b"MZ EXAMKEY:EMBEDDED dummy stub"),
            StubKind::LegacyClient
        );
        assert_eq!(
            classify_stub(b"MZ EXAMKEY:PLAIN dummy stub"),
            StubKind::LegacyClient
        );
        assert_eq!(classify_stub(b"NOT_A_CLIENT"), StubKind::Foreign);
        assert_eq!(classify_stub(b""), StubKind::Foreign);

        // AppImage（squashfs 压缩）：外层能扫到 EXAMKEY、但扫不到能力标记。
        // 必须判成「无法静态确认」而不是旧版拒绝——否则 Linux AppImage 打包会被拦死
        // （CI `linux-appimage` job 正是这么红的）。
        let mut appimage = vec![0u8; 32];
        appimage[..4].copy_from_slice(b"\x7fELF");
        appimage[8..11].copy_from_slice(b"AI\x02");
        appimage.extend_from_slice(b"EXAMKEY:EMBEDDED");
        assert_eq!(classify_stub(&appimage), StubKind::UnverifiedAppImage);
        let warning = stub_warning(
            StubKind::UnverifiedAppImage,
            std::path::Path::new("stub.AppImage"),
        )
        .expect("AppImage 必须提示");
        assert!(
            warning.contains("AppImage") && warning.contains("无法静态确认"),
            "AppImage 警告要说清原因：{warning}"
        );

        // 旧 client 不提示（它确实是本项目的）；陌生 exe 必须给出「没有密钥状态标记」。
        let path = std::path::Path::new("stub.exe");
        assert!(stub_warning(StubKind::CurrentClient, path).is_none());
        assert!(stub_warning(StubKind::LegacyClient, path).is_none());
        let warning = stub_warning(StubKind::Foreign, path).expect("陌生 exe 必须警告");
        assert!(
            warning.contains("没有密钥状态标记"),
            "警告文案是与验收脚本的契约：{warning}"
        );
    }

    /// 完全陌生的 exe + 默认防护开启：保持 v1.11.0 的行为——**成功 + 警告**。
    #[test]
    fn foreign_stub_is_allowed_with_warning() {
        let dir = tmpdir("foreign-stub");
        let (pkg, k) = try_make_package_with_stub(
            &dir,
            &master_hex(),
            "foreign.exe",
            "00112233445566778899aabbccddeeff",
            None,
            None,
            b"NOT_A_CLIENT",
        )
        .expect("陌生 exe 必须只警告、不拒绝（verify-embed.sh 的既有用例）");
        let bytes = std::fs::read(&pkg).unwrap();
        let payload = container::extract_payload(&bytes).unwrap();
        assert!(
            container::parse_header(payload, &k)
                .unwrap()
                .0
                .capture_guard,
            "陌生 stub 的包仍按策略写入 capture_guard=true"
        );
    }

    /// 本项目 client（带能力标记）+ 默认防护开启：成功且 header 为 true。
    #[test]
    fn current_client_stub_builds_with_capture_guard_on() {
        let dir = tmpdir("current-stub");
        let (pkg, k) = try_make_package_with_stub(
            &dir,
            &master_hex(),
            "current.exe",
            "00112233445566778899aabbccddeeff",
            None,
            None,
            VALID_STUB_BYTES,
        )
        .expect("v1.11+ client 应可打包");
        let bytes = std::fs::read(&pkg).unwrap();
        let payload = container::extract_payload(&bytes).unwrap();
        assert!(
            container::parse_header(payload, &k)
                .unwrap()
                .0
                .capture_guard,
            "配套 client 的包应写入 capture_guard=true"
        );
    }

    /// 旧 stub（本项目 client，< v1.11，无能力标记）在「禁止截屏」开启时必须拒绝打包。
    ///
    /// 为什么必须拒绝：旧客户端不认识包里的 `capture_guard`，会静默忽略——老师
    /// 勾了「禁止截屏」，现场学生照样能截屏，而且界面上看不出任何异常。
    #[test]
    fn old_stub_rejected_when_capture_guard_on() {
        let dir = tmpdir("old-stub-rejected");
        let err = try_make_package_with_stub(
            &dir,
            &master_hex(),
            "old.exe",
            "00112233445566778899aabbccddeeff",
            None,
            None,
            b"MZ EXAMKEY:PLAIN dummy stub",
        )
        .expect_err("旧 stub 在防护开启时不得打包成功");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("不支持截屏防护"),
            "错误要说清是能力缺失：{msg}"
        );
        assert!(
            msg.contains("--no-capture-guard"),
            "错误必须给出可操作出路（换 stub 或显式关闭）：{msg}"
        );
        assert!(
            !dir.join("old.exe").exists(),
            "被拒绝时不能留下半个包：{}",
            dir.join("old.exe").display()
        );
    }

    /// 旧 stub + 显式关闭防护：允许打包，但 header 里必须是 false（不假装开启）。
    #[test]
    fn old_stub_allowed_when_capture_guard_off() {
        let dir = tmpdir("old-stub-guard-off");
        let (pkg, k) = try_make_package_with_stub(
            &dir,
            &master_hex(),
            "off.exe",
            "00112233445566778899aabbccddeeff",
            None,
            Some(false),
            b"MZ EXAMKEY:PLAIN dummy stub",
        )
        .expect("显式关闭防护后旧 stub 应可打包");
        let bytes = std::fs::read(&pkg).unwrap();
        let payload = container::extract_payload(&bytes).unwrap();
        assert!(
            !container::parse_header(payload, &k)
                .unwrap()
                .0
                .capture_guard,
            "旧 stub + --no-capture-guard：包策略必须是关闭，不能假装开启"
        );
    }

    /// S-P2-2：内嵌了 K_manifest 的学生端**默认拒绝**当模板。
    ///
    /// 用内嵌密钥的学生端打另一场的包，学生会全部报「编译期嵌入的 K_manifest
    /// 与包内嵌的不一致」；若嵌入的是真实密钥，还可能被当发布模板发出去。
    #[test]
    fn embedded_stub_is_rejected_by_default() {
        let dir = tmpdir("embedded-stub-rejected");
        let err = try_make_package_with_stub(
            &dir,
            &master_hex(),
            "embedded.exe",
            "00112233445566778899aabbccddeeff",
            None,
            None,
            b"MZ EXAMKEY:EMBEDDED EES-CAPABILITY:capture-guard-v1 dummy stub",
        )
        .expect_err("内嵌密钥的 stub 默认必须拒绝");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("未内嵌的 stub-template"),
            "错误必须点明模板要求: {msg}"
        );
        assert!(
            msg.contains("--allow-embedded-stub"),
            "错误必须给出显式放行开关: {msg}"
        );
        assert!(!dir.join("embedded.exe").exists(), "被拒绝时不能留下半个包");
    }

    /// S-P2-2：明确了「编译期密钥与本包一致」的维护者可显式放行内嵌模板。
    #[test]
    fn embedded_stub_allowed_with_explicit_opt_in() {
        let dir = tmpdir("embedded-stub-allowed");
        let (pkg, _k) = try_make_package_with_stub_opts(
            &dir,
            &master_hex(),
            "embedded-ok.exe",
            "00112233445566778899aabbccddeeff",
            None,
            None,
            b"MZ EXAMKEY:EMBEDDED EES-CAPABILITY:capture-guard-v1 dummy stub",
            true,
        )
        .expect("显式 --allow-embedded-stub 后应可打包");
        assert!(pkg.is_file(), "显式放行后应产出包");
    }

    /// S-P2-2：`exam-builder check-stub` 的退出码契约（发布链脚本按它判断）。
    #[test]
    fn check_stub_exit_codes() {
        let dir = tmpdir("check-stub");
        let plain = dir.join("plain.exe");
        let embedded = dir.join("embedded.exe");
        let unknown = dir.join("unknown.exe");
        std::fs::write(&plain, b"MZ EXAMKEY:PLAIN").unwrap();
        std::fs::write(&embedded, b"MZ EXAMKEY:EMBEDDED").unwrap();
        std::fs::write(&unknown, b"MZ NOT_A_CLIENT").unwrap();
        assert_eq!(check_stub(&plain, false, false).unwrap(), 0, "PLAIN 应通过");
        assert_eq!(
            check_stub(&embedded, false, false).unwrap(),
            2,
            "EMBEDDED 必须拒绝"
        );
        assert_eq!(
            check_stub(&unknown, false, false).unwrap(),
            3,
            "无法确认应返回 3"
        );
        assert!(check_stub(&dir.join("missing.exe"), false, false).is_err());

        // 已打包（完整包 / 被截断 16 字节的旧包）也必须拒绝：
        // 打包文件前半段仍含 EXAMKEY:PLAIN，只看密钥标记会漏（P3-9）。
        // 造一个「结构自洽的最小 payload」：MAGIC + 版本 + header 长度 + header 密文 + key_len=0 + 数据区。
        let mut payload = Vec::new();
        payload.extend_from_slice(container::MAGIC);
        payload.extend_from_slice(&4u32.to_le_bytes()); // 版本（3..=8 内）
        payload.extend_from_slice(&64u32.to_le_bytes()); // header 密文长度
        payload.extend_from_slice(&[0u8; 64]);
        payload.extend_from_slice(&0u32.to_le_bytes()); // 未内嵌密钥
        payload.extend_from_slice(b"blob-area");
        let packed_bytes = container::append_payload_to_exe(b"MZ EXAMKEY:PLAIN", &payload).unwrap();
        let packed = dir.join("packed.exe");
        std::fs::write(&packed, &packed_bytes).unwrap();
        assert_eq!(
            check_stub(&packed, false, false).unwrap(),
            2,
            "完整已打包文件必须拒绝"
        );
        let truncated = dir.join("packed-truncated.exe");
        std::fs::write(&truncated, &packed_bytes[..packed_bytes.len() - 16]).unwrap();
        assert_eq!(
            check_stub(&truncated, false, false).unwrap(),
            2,
            "末尾被截断的旧包也必须拒绝"
        );
    }

    /// **P2 回归**：`check-stub --require-capture-guard` 必须拒绝「PLAIN 但缺能力标记」。
    ///
    /// 旧行为：pre-v1.11 client（有 `EXAMKEY:PLAIN`、无 `EES-CAPABILITY`）被判 0
    /// 「可作发布模板」，可同一个文件交给 `build`（默认开防护）会被硬拒——
    /// 两个发布门禁自相矛盾，且发出去的 stub 会让「禁止截屏」静默失效。
    #[test]
    fn check_stub_require_capture_guard_rejects_plain_without_capability() {
        let dir = tmpdir("check-stub-guard");
        let old_plain = dir.join("old-plain.exe");
        let current = dir.join("current.exe");
        let foreign = dir.join("foreign.exe");
        let appimage = dir.join("stub.AppImage");
        std::fs::write(&old_plain, b"MZ EXAMKEY:PLAIN").unwrap();
        std::fs::write(
            &current,
            b"MZ EXAMKEY:PLAIN EES-CAPABILITY:capture-guard-v1",
        )
        .unwrap();
        std::fs::write(&foreign, b"MZ NOT_A_CLIENT").unwrap();
        let mut ai = vec![0u8; 32];
        ai[..4].copy_from_slice(b"\x7fELF");
        ai[8..11].copy_from_slice(b"AI\x02");
        std::fs::write(&appimage, ai).unwrap();

        // 默认行为保持兼容：PLAIN（无能力标记）仍是 0。
        assert_eq!(
            check_stub(&old_plain, false, false).unwrap(),
            0,
            "默认不加开关时必须保持旧行为（发布链升级前后都能用）"
        );
        // 加开关：缺能力标记一律拒绝（含旧 client / 陌生 exe / AppImage）。
        for path in [&old_plain, &foreign, &appimage] {
            assert_eq!(
                check_stub(path, true, false).unwrap(),
                2,
                "--require-capture-guard 必须拒绝缺能力标记的模板：{}",
                path.display()
            );
        }
        // 带能力标记的当前 client 仍通过。
        assert_eq!(check_stub(&current, true, false).unwrap(), 0);
        // 内嵌密钥的优先级更高：即使带能力标记也必须拒绝（2），不能因带开关变 0。
        let embedded = dir.join("embedded-cap.exe");
        std::fs::write(
            &embedded,
            b"MZ EXAMKEY:EMBEDDED EES-CAPABILITY:capture-guard-v1",
        )
        .unwrap();
        assert_eq!(check_stub(&embedded, true, false).unwrap(), 2);
    }

    /// S-P2-3：清单里的 `file` 只能解析到 `--banks` 之内。
    #[test]
    fn safe_bank_path_rejects_traversal_and_absolute() {
        let dir = tmpdir("safe-bank-path");
        let root = dir.canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.json"), b"{}").unwrap();
        std::fs::write(root.join("sub").join("b.json"), b"{}").unwrap();

        // 正常相对路径（含子目录）仍通过
        assert_eq!(
            safe_bank_path(&root, "a.json").unwrap(),
            root.join("a.json")
        );
        assert_eq!(
            safe_bank_path(&root, "sub/b.json").unwrap(),
            root.join("sub").join("b.json")
        );
        assert_eq!(
            safe_bank_path(&root, "./a.json").unwrap(),
            root.join("a.json")
        );

        // `..` 越界、绝对路径、空路径、盘符/根一律拒绝（不依赖文件是否存在）
        for bad in [
            "../outside.json",
            "sub/../../outside.json",
            "",
            "/etc/passwd",
        ] {
            let err = safe_bank_path(&root, bad).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("--banks") || msg.contains("空的题库"),
                "{bad:?} 必须被拒绝: {msg}"
            );
        }
        #[cfg(windows)]
        {
            let err = safe_bank_path(&root, r"C:\Windows\win.ini").unwrap_err();
            assert!(format!("{err:#}").contains("--banks"), "{err:#}");
        }

        // 符号链接逃逸：canonicalize 后不在 --banks 内 -> 拒绝（Unix 才能无特权建符号链接）
        #[cfg(unix)]
        {
            // 用 canonical 的 root 父目录做目标，避免把「相对目标」写进符号链接：
            // 相对符号链接会相对于链接所在目录解析，Linux 上会指向不存在的路径。
            let outside = root.parent().unwrap().join("safe-bank-outside.json");
            std::fs::write(&outside, b"{}").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("link.json")).unwrap();
            let err = safe_bank_path(&root, "link.json").unwrap_err();
            assert!(format!("{err:#}").contains("逃出了 --banks"), "{err:#}");
            let _ = std::fs::remove_file(&outside);
        }
    }

    fn tmpdir(name: &str) -> PathBuf {
        let dir = std::path::Path::new("target")
            .join("verify-tests")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn master_keyfile(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("master.txt");
        std::fs::write(&path, master_hex()).unwrap();
        path
    }

    fn master_hex() -> String {
        "11".repeat(32)
    }

    #[test]
    fn master_flag_is_rejected() {
        assert!(
            Cli::try_parse_from([
                "exam-builder",
                "verify",
                "--package",
                "x.exe",
                "--master",
                "aa",
            ])
            .is_err(),
            "命令行 --master 必须被拒绝"
        );
    }

    /// P2 回归：KDF 内存预算必须按**真实并行度**（rayon 线程数，尊重
    /// `RAYON_NUM_THREADS`）与信封数取小；旧实现只看 CPU 数，env 调小不生效
    /// （误拒）、调大也不生效（OOM 保护被绕过）。
    #[test]
    fn build_parallelism_respects_env_and_envelope_count() {
        // 默认（没设 env）：可用核数 与 信封数 取小。
        assert_eq!(effective_parallelism(None, 20, 1000), 20);
        assert_eq!(effective_parallelism(None, 20, 3), 3);
        // env 调大 → 必须参与计算（实际并行度变大，峰值更高）。
        assert_eq!(effective_parallelism(Some("64"), 20, 1000), 64);
        // env 调小 → 必须参与计算（旧实现仍按 20 线程误拒）。
        assert_eq!(effective_parallelism(Some("1"), 20, 1000), 1);
        assert_eq!(effective_parallelism(Some(" 4 "), 20, 1000), 4);
        // 0 / 非法值：与 rayon 语义一致，回落到可用核数。
        assert_eq!(effective_parallelism(Some("0"), 20, 1000), 20);
        assert_eq!(effective_parallelism(Some("junk"), 20, 1000), 20);
        assert_eq!(effective_parallelism(Some("-2"), 20, 1000), 20);
        // 没有信封 / 只有一个信封时按 1 计（除零保护 + 实际只有一个 Argon2）。
        assert_eq!(effective_parallelism(None, 20, 0), 1);
        assert_eq!(effective_parallelism(Some("64"), 8, 1), 1);
    }

    /// P2 回归（组合）：预算检查吃的是「env 解析后的并行度」，而不是 CPU 数。
    ///
    /// 用 256 MiB 参数：1 线程 ≈ 0.25 GiB（放行），64 线程 ≈ 16 GiB（拒绝）。
    /// 旧实现下 `RAYON_NUM_THREADS=1` 会按 CPU 数算 → 64 核机器误拒。
    #[test]
    fn kdf_budget_uses_environment_parallelism() {
        let kdf = crypto::KdfParams {
            m_cost: 262_144,
            ..crypto::KdfParams::default()
        };
        let one = effective_parallelism(Some("1"), 64, 100);
        assert!(
            crypto::check_build_kdf_budget(kdf, one).is_ok(),
            "RAYON_NUM_THREADS=1 时 256 MiB 参数应在预算内（旧实现按 64 核误拒）"
        );
        let many = effective_parallelism(Some("64"), 64, 100);
        assert!(
            crypto::check_build_kdf_budget(kdf, many).is_err(),
            "RAYON_NUM_THREADS=64 时必须按 64 线程拒绝（旧实现忽略 env，会漏放）"
        );
        // 真实环境读取入口也只是把 env 交给同一个纯函数，不引入第二套口径。
        let from_env = build_parallelism(100);
        assert!((1..=100).contains(&from_env), "{from_env}");
    }

    /// 造一个最小可用的包，返回 (包路径, K_manifest)。
    fn make_package(dir: &std::path::Path, master: &str, out_name: &str) -> (PathBuf, [u8; 32]) {
        make_package_with_salt(dir, master, out_name, "00112233445566778899aabbccddeeff")
    }

    fn make_package_with_salt(
        dir: &std::path::Path,
        master: &str,
        out_name: &str,
        salt: &str,
    ) -> (PathBuf, [u8; 32]) {
        make_package_with_policy(dir, master, out_name, salt, None, None)
    }

    /// 同 `make_package_with_salt`，但可指定 manifest 里的 `capture_guard`
    /// 与命令行覆盖值，用来断言「策略真的写进了 header」。
    fn make_package_with_policy(
        dir: &std::path::Path,
        master: &str,
        out_name: &str,
        salt: &str,
        manifest_guard: Option<bool>,
        flag: Option<bool>,
    ) -> (PathBuf, [u8; 32]) {
        try_make_package_with_stub(
            dir,
            master,
            out_name,
            salt,
            manifest_guard,
            flag,
            VALID_STUB_BYTES,
        )
        .unwrap()
    }

    /// v1.11+ 学生端 stub 的最小替身：带密钥状态标记与截屏防护能力标记。
    ///
    /// 测试不真的读 `target/release/exam-client`（打包机/CI 上不一定构建过），
    /// 只验证 builder 的能力声明检测；真实二进制由 `tests/admin_manifest_build.rs`
    /// 通过 `CARGO_BIN_EXE_exam-builder` 走 CLI 验证。
    ///
    /// 用 `EXAMKEY:PLAIN`（发布包 stub-template 的真实状态）：`EMBEDDED` 会被
    /// S-P2-2 的「内嵌密钥模板默认拒绝」挡住，另有用例专门覆盖那条路径。
    const VALID_STUB_BYTES: &[u8] = b"MZ EXAMKEY:PLAIN EES-CAPABILITY:capture-guard-v1 dummy stub";

    /// 同 `make_package_with_policy`，但可指定 stub 字节、并把错误抛给调用方。
    ///
    /// 拆出可失败版本是为了测「旧 stub 被拒」：那条用例必须拿到 `Err`，
    /// 而不是在 fixture 里 `unwrap` 成 panic。
    fn try_make_package_with_stub(
        dir: &std::path::Path,
        master: &str,
        out_name: &str,
        salt: &str,
        manifest_guard: Option<bool>,
        flag: Option<bool>,
        stub_bytes: &[u8],
    ) -> Result<(PathBuf, [u8; 32])> {
        try_make_package_with_stub_opts(
            dir,
            master,
            out_name,
            salt,
            manifest_guard,
            flag,
            stub_bytes,
            false,
        )
    }

    /// 同 `try_make_package_with_stub`，但可显式放行内嵌密钥的 stub（S-P2-2 测试用）。
    #[allow(clippy::too_many_arguments)]
    fn try_make_package_with_stub_opts(
        dir: &std::path::Path,
        master: &str,
        out_name: &str,
        salt: &str,
        manifest_guard: Option<bool>,
        flag: Option<bool>,
        stub_bytes: &[u8],
        allow_embedded_stub: bool,
    ) -> Result<(PathBuf, [u8; 32])> {
        let banks = dir.join("banks");
        std::fs::create_dir_all(&banks).unwrap();
        std::fs::write(
            banks.join("m.json"),
            r#"{"exam_id":"m","title":"数学","pick":2,"questions":[
                 {"id":"q1","type":"single","stem":"1+1?","options":["1","2"],"answer":"B","score":2},
                 {"id":"q2","type":"single","stem":"2+2?","options":["3","4"],"answer":"B","score":2}]}"#,
        )
        .unwrap();

        let extra = match manifest_guard {
            Some(value) => format!(r#","capture_guard":{value}"#),
            None => String::new(),
        };
        let manifest = dir.join("manifest.json");
        std::fs::write(
            &manifest,
            format!(
                r#"{{"version":2,"salt":"{salt}",
                "kdf":{{"m_cost":8,"t_cost":1,"p_cost":1}},
                "sessions":[{{"session_id":1,"start":"2026-01-01T00:00:00+08:00",
                             "end":"2026-12-31T23:59:59+08:00","students":[2021001],
                             "exams":[{{"file":"m.json","pick":2}}]}}]{extra}}}"#
            ),
        )
        .unwrap();

        let stub = dir.join("stub.exe");
        std::fs::write(&stub, stub_bytes).unwrap();

        let out = dir.join(out_name);
        build(BuildRequest {
            manifest_path: manifest,
            banks_dir: banks,
            stub_path: stub,
            out_path: out.clone(),
            allow_weak_kdf: true,
            force: true,
            master_hex: zeroize::Zeroizing::new(master.to_string()),
            emit_keyfile: None,
            embed_key: true,
            pin_login: false,
            emit_pins: None,
            capture_guard: flag,
            allow_embedded_stub,
        })?;

        let master_key = crypto::master_from_hex(master).unwrap();
        let k_manifest = container::manifest_key(&master_key);
        Ok((out, k_manifest))
    }

    /// 测试用最小题库 JSON（2 题、pick=2）。
    const SMALL_BANK_JSON: &str = r#"{"exam_id":"m","title":"数学","pick":2,"questions":[
         {"id":"q1","type":"single","stem":"1+1?","options":["1","2"],"answer":"B","score":2},
         {"id":"q2","type":"single","stem":"2+2?","options":["3","4"],"answer":"B","score":2}]}"#;

    /// 测试用最小清单 JSON（单场次、指定 salt 与学号）。
    fn fixture_manifest(salt: &str, students: &[u64]) -> String {
        let students = students
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(",");
        format!(
            r#"{{"version":2,"salt":"{salt}",
            "kdf":{{"m_cost":8,"t_cost":1,"p_cost":1}},
            "sessions":[{{"session_id":1,"start":"2026-01-01T00:00:00+08:00",
                         "end":"2026-12-31T23:59:59+08:00","students":[{students}],
                         "exams":[{{"file":"m.json","pick":2}}]}}]}}"#
        )
    }

    /// 可配置版打包 fixture：salt / 学号 / PIN / emit 路径 / --force 都可指定。
    ///
    /// 与 `try_make_package_with_stub_opts` 的区别是这里直接返回 `build()` 的错误，
    /// 用来测「输出保护 / 弱 salt / BOM」等失败路径。
    #[allow(clippy::too_many_arguments)]
    fn try_build_fixture(
        dir: &std::path::Path,
        out_name: &str,
        salt: &str,
        students: &[u64],
        pin_login: bool,
        force: bool,
        emit_keyfile: Option<PathBuf>,
        emit_pins: Option<PathBuf>,
    ) -> Result<PathBuf> {
        let banks = dir.join("banks");
        std::fs::create_dir_all(&banks).unwrap();
        std::fs::write(banks.join("m.json"), SMALL_BANK_JSON).unwrap();
        let manifest = dir.join("manifest.json");
        std::fs::write(&manifest, fixture_manifest(salt, students)).unwrap();
        let stub = dir.join("stub.exe");
        std::fs::write(&stub, VALID_STUB_BYTES).unwrap();
        let out = dir.join(out_name);
        build(BuildRequest {
            manifest_path: manifest,
            banks_dir: banks,
            stub_path: stub,
            out_path: out.clone(),
            allow_weak_kdf: true,
            force,
            master_hex: zeroize::Zeroizing::new(master_hex()),
            emit_keyfile,
            embed_key: true,
            pin_login,
            emit_pins,
            capture_guard: None,
            allow_embedded_stub: false,
        })?;
        Ok(out)
    }

    /// P3：Windows 记事本常见的 UTF-8 BOM 必须被接受（管理端 Python 用 utf-8-sig，
    /// 两端行为要一致）。覆盖 `--manifest` / 题库 / `--master-file` 三条教师输入。
    #[test]
    fn bom_inputs_are_accepted() {
        let dir = tmpdir("bom-inputs");
        let banks = dir.join("banks");
        std::fs::create_dir_all(&banks).unwrap();
        std::fs::write(banks.join("m.json"), format!("\u{FEFF}{SMALL_BANK_JSON}")).unwrap();
        let manifest = dir.join("manifest.json");
        std::fs::write(
            &manifest,
            format!(
                "\u{FEFF}{}",
                fixture_manifest("00112233445566778899aabbccddeeff", &[2021001])
            ),
        )
        .unwrap();
        let stub = dir.join("stub.exe");
        std::fs::write(&stub, VALID_STUB_BYTES).unwrap();
        let out = dir.join("bom.exe");
        build(BuildRequest {
            manifest_path: manifest,
            banks_dir: banks,
            stub_path: stub,
            out_path: out.clone(),
            allow_weak_kdf: true,
            force: true,
            master_hex: zeroize::Zeroizing::new(master_hex()),
            emit_keyfile: None,
            embed_key: true,
            pin_login: false,
            emit_pins: None,
            capture_guard: None,
            allow_embedded_stub: false,
        })
        .expect("带 BOM 的 manifest / 题库必须可打包（与 Python utf-8-sig 一致）");
        assert!(out.is_file(), "BOM 输入应能正常打包");

        // --master-file 带 BOM：resolve_master 必须剥掉并正常解析。
        let master_path = dir.join("master-bom.txt");
        std::fs::write(&master_path, format!("\u{FEFF}{}\n", master_hex())).unwrap();
        let resolved = resolve_master(Some(master_path)).expect("带 BOM 的 master 文件必须可读");
        assert_eq!(resolved.trim(), master_hex());
    }

    /// P3：salt 长度必须前置校验——`--allow-weak-kdf` 也不能绕过 argon2 的 8 字节
    /// 硬下限；旧行为是先打印「开始打包」，再以英文 `salt is too short` 失败。
    #[test]
    fn short_salt_is_rejected_with_actionable_chinese_error() {
        let dir = tmpdir("short-salt");
        let err = try_build_fixture(&dir, "short.exe", "00", &[2021001], false, true, None, None)
            .expect_err("1 字节 salt 必须被前置拒绝");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("salt") && msg.contains("至少 8 字节"),
            "错误必须用中文说明 salt 下限: {msg}"
        );
        assert!(
            msg.contains("16 个十六进制字符"),
            "错误必须给出怎么改（hex 字符数）: {msg}"
        );
        assert!(
            !msg.contains("salt is too short"),
            "不能让 argon2 的英文底层错误漏给教师: {msg}"
        );
        assert!(!dir.join("short.exe").exists(), "被拒绝时不能产出包");
    }

    /// P2/P3：`--emit-keyfile` / `--emit-pins` 已存在目标必须 `--force`；
    /// 且不能与输入（manifest / stub / out / 彼此）同路径。
    #[test]
    fn sensitive_emit_outputs_require_force_and_must_not_clobber_inputs() {
        let dir = tmpdir("emit-protect");
        let keyfile = dir.join("kmanifest.txt");
        std::fs::write(&keyfile, "PREVIOUS-KEY-CONTENT-DO-NOT-LOSE").unwrap();

        // 1) 已存在 + 不带 --force → 拒绝，且原文件一个字节都不能动。
        let err = try_build_fixture(
            &dir,
            "pkg1.exe",
            "00112233445566778899aabbccddeeff",
            &[2021001],
            false,
            false,
            Some(keyfile.clone()),
            None,
        )
        .expect_err("已存在的 emit-keyfile 不带 --force 必须拒绝");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("已存在") && msg.contains("--force"),
            "错误必须给可行动提示: {msg}"
        );
        assert_eq!(
            std::fs::read_to_string(&keyfile).unwrap(),
            "PREVIOUS-KEY-CONTENT-DO-NOT-LOSE",
            "被拒绝时不能已经覆盖旧密钥文件"
        );
        assert!(!dir.join("pkg1.exe").exists(), "被拒绝时不能产出包");

        // 2) 带 --force → 放行，内容是新 K_manifest（64 hex）。
        let out = try_build_fixture(
            &dir,
            "pkg2.exe",
            "00112233445566778899aabbccddeeff",
            &[2021001],
            false,
            true,
            Some(keyfile.clone()),
            None,
        )
        .expect("带 --force 应可覆盖");
        assert!(out.is_file());
        assert_eq!(std::fs::read_to_string(&keyfile).unwrap().len(), 64);

        // 3) emit-keyfile 指向 manifest → 拒绝（哪怕带 --force），manifest 不被毁。
        let manifest_path = dir.join("manifest.json");
        let manifest_before = std::fs::read(&manifest_path).unwrap();
        let err = try_build_fixture(
            &dir,
            "pkg3.exe",
            "00112233445566778899aabbccddeeff",
            &[2021001],
            false,
            true,
            Some(manifest_path.clone()),
            None,
        )
        .expect_err("emit-keyfile 与 manifest 同路径必须拒绝");
        assert!(
            format!("{err:#}").contains("manifest"),
            "错误必须点明与哪个输入冲突: {err:#}"
        );
        assert_eq!(
            std::fs::read(&manifest_path).unwrap(),
            manifest_before,
            "manifest 不能被覆盖"
        );

        // 4) emit-pins 与 emit-keyfile 同路径 → 拒绝（否则互相覆盖）。
        let same = dir.join("same.txt");
        let err = try_build_fixture(
            &dir,
            "pkg4.exe",
            "00112233445566778899aabbccddeeff",
            &[2021001],
            false,
            true,
            Some(same.clone()),
            Some(same),
        )
        .expect_err("emit-pins 与 emit-keyfile 同路径必须拒绝");
        assert!(
            format!("{err:#}").contains("--emit-pins"),
            "错误必须点明冲突的两个开关: {err:#}"
        );
    }

    /// P2：`export-pins --out` 与 `--package` 同路径必须拒绝（旧实现把 1251 B 的
    /// 考试包静默覆盖成 38 B 的 PIN CSV）；已存在目标也要 `--force`。
    #[test]
    fn export_pins_protects_package_and_existing_files() {
        let dir = tmpdir("export-pins");
        let pins = dir.join("pins.csv");
        let pkg = try_build_fixture(
            &dir,
            "pinpkg.exe",
            "00112233445566778899aabbccddeeff",
            &[2021001],
            true, // pin_login
            true,
            None,
            Some(pins.clone()),
        )
        .expect("带 PIN 的包应能构建");
        assert!(pins.is_file(), "构建时应导出 PIN 表");
        let pkg_before = std::fs::read(&pkg).unwrap();
        let master_path = master_keyfile(&dir);

        // 1) --out == --package：必须拒绝，不能把包写成 CSV。
        let err = export_pins(&pkg, &pkg, true, Some(master_path.clone()))
            .expect_err("--out 与 --package 同路径必须拒绝");
        assert!(
            format!("{err:#}").contains("不能与") && format!("{err:#}").contains("考试包"),
            "错误必须说明与输入冲突: {err:#}"
        );
        assert_eq!(
            std::fs::read(&pkg).unwrap(),
            pkg_before,
            "被拒绝时考试包不能被改写"
        );

        // 2) 目标已存在 + 不带 --force → 拒绝，旧内容保留。
        let existing = dir.join("existing-pins.csv");
        std::fs::write(&existing, "OLD-PIN-TABLE").unwrap();
        let err = export_pins(&pkg, &existing, false, Some(master_path.clone()))
            .expect_err("已存在目标不带 --force 必须拒绝");
        assert!(
            format!("{err:#}").contains("已存在"),
            "错误必须给可行动提示: {err:#}"
        );
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "OLD-PIN-TABLE");

        // 3) 带 --force → 正常导出（BOM + 表头 + 一行 PIN）。
        export_pins(&pkg, &existing, true, Some(master_path)).expect("带 --force 应可导出");
        let text = std::fs::read_to_string(&existing).unwrap();
        assert!(text.starts_with("\u{feff}场次,学号,PIN\n"), "{text}");
        assert!(text.contains("1,2021001,"), "必须导出 PIN 行: {text}");
    }

    /// P3：`--allow-embedded-stub` 放行时必须显式警告「未校验密钥一致性」，
    /// 不能静默——否则维护者会以为 builder 已经确认过。
    #[test]
    fn allow_embedded_stub_warning_is_explicit() {
        let dir = tmpdir("embedded-warning");
        let warning = embedded_stub_allow_warning(&dir.join("stub.exe"));
        assert!(warning.contains("无法校验"), "必须说明没有校验: {warning}");
        assert!(
            warning.contains("K_manifest") && warning.contains("全部学生"),
            "必须说明后果（全部学生解不开）: {warning}"
        );
    }

    /// P3：`write_private` 必须把**已存在**的敏感输出也收紧到 0600。
    ///
    /// `OpenOptions::mode(0o600)` 只在创建时生效；旧实现只在 emit-keyfile 分支
    /// 补了一次 chmod，PIN 表没有。这里在 Unix 上验证「先被建成 0644 的文件，
    /// write_private 之后变成 0600」（Windows 无 POSIX mode，跳过）。
    #[cfg(unix)]
    #[test]
    fn write_private_tightens_existing_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("write-private-mode");
        let path = dir.join("pins.csv");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "敏感输出必须收紧到 0600，实际 {mode:o}");
    }

    /// 用包内数据重新生成学生的试卷，造一张答题卡。
    fn make_sheet(pkg: &std::path::Path, k_manifest: &[u8; 32]) -> AnswerSheet {
        sheet_for_student(pkg, k_manifest, 2021001)
    }

    /// 同 `make_sheet`，但指定学号（多学号包 fixture 用）。
    fn sheet_for_student(
        pkg: &std::path::Path,
        k_manifest: &[u8; 32],
        student: u64,
    ) -> AnswerSheet {
        let bytes = std::fs::read(pkg).unwrap();
        let payload = container::extract_payload(&bytes).unwrap();
        let (header, blob) = container::parse_header(payload, k_manifest).unwrap();
        let salt = hex::decode(&header.salt).unwrap();
        let session = &header.sessions[0];
        let unlocked = container::try_unlock_session(session, &header, blob, student, &salt)
            .unwrap()
            .unwrap();
        let data =
            container::decrypt_data(&unlocked.session_secret, &salt, &unlocked.data_ct).unwrap();
        let paper = common::picker::generate_paper(student, 1, &salt, &data.banks, |e, f| {
            data.pick_for(e, f)
        })
        .unwrap();
        AnswerSheet::from_paper(&paper, student, 1, 1_700_000_000)
    }

    #[test]
    fn verify_sheet_ok_then_tamper_detected() {
        let dir = tmpdir("ok");
        let (pkg, k_manifest) = make_package(&dir, &master_hex(), "p.exe");
        let mut sheet = make_sheet(&pkg, &k_manifest);
        sheet.set_answer(0, Some("B".into()), 1_700_000_100);
        sheet.freeze(1_700_000_200);

        let file = dir.join("answers-2021001-1.eea");
        write_atomic(&file, &seal(&k_manifest, &sheet).unwrap(), true).unwrap();

        let code =
            verify_answer_sheet(&file, true, Some(&pkg), Some(master_keyfile(&dir))).unwrap();
        assert_eq!(code, 0, "正常答题卡应通过");

        // 改一个字节：必须解密失败（退出码 2）
        let mut bytes = std::fs::read(&file).unwrap();
        let n = bytes.len();
        bytes[n - 1] ^= 0x01;
        std::fs::write(&file, &bytes).unwrap();
        let code =
            verify_answer_sheet(&file, true, Some(&pkg), Some(master_keyfile(&dir))).unwrap();
        assert_eq!(code, 2, "被改动的文件必须解不开");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_sheet_wrong_package_is_rejected() {
        let dir = tmpdir("wrong-pkg");
        let (pkg_a, k_a) = make_package(&dir, &master_hex(), "a.exe");
        // 另一个 master 的包：指纹/密钥都对不上
        let other_master = "22".repeat(32);
        let (pkg_b, _k_b) = make_package(&dir, &other_master, "b.exe");

        let mut sheet = make_sheet(&pkg_a, &k_a);
        sheet.set_answer(0, Some("A".into()), 1);
        let file = dir.join("answers-2021001-1.eea");
        write_atomic(&file, &seal(&k_a, &sheet).unwrap(), true).unwrap();

        let code =
            verify_answer_sheet(&file, true, Some(&pkg_b), Some(master_keyfile(&dir))).unwrap();
        assert_eq!(
            code, 5,
            "拿错包（不同 master）属于'包用不了'，不是绑定不一致"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_sheet_with_same_master_but_other_paper_is_mismatch() {
        let dir = tmpdir("mismatch");
        let (pkg_a, k_a) = make_package(&dir, &master_hex(), "a.exe");
        // 同一个 master，但换一份 salt：密钥能解开，试卷指纹对不上
        let dir_b = dir.join("b");
        std::fs::create_dir_all(&dir_b).unwrap();
        let (pkg_b, _k_b) = make_package_with_salt(
            &dir_b,
            &master_hex(),
            "b.exe",
            "ffeeddccbbaa99887766554433221100",
        );

        let sheet = make_sheet(&pkg_a, &k_a);
        let file = dir.join("answers-2021001-1.eea");
        write_atomic(&file, &seal(&k_a, &sheet).unwrap(), true).unwrap();

        let code =
            verify_answer_sheet(&file, true, Some(&pkg_b), Some(master_keyfile(&dir))).unwrap();
        assert_eq!(code, 4, "同一 master 下换了一份卷：必须判绑定不一致");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_sheet_without_package_is_rejected() {
        let dir = tmpdir("no-pkg");
        let (pkg, k_manifest) = make_package(&dir, &master_hex(), "p.exe");
        let sheet = make_sheet(&pkg, &k_manifest);
        let file = dir.join("answers-2021001-1.eea");
        write_atomic(&file, &seal(&k_manifest, &sheet).unwrap(), true).unwrap();
        let code = verify_answer_sheet(&file, true, None, Some(master_keyfile(&dir))).unwrap();
        assert_eq!(code, 5, "不给包时必须拒绝，不能把未校验绑定当通过");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--json` 输出的 `sheet.focus_lost`：>0 时出现、=0 时省略。
    ///
    /// 这是管理端脚本/教师工具的最小输出契约：旧卡（字段缺失）与「没切过屏」
    /// 不应被强行塞一个 `focus_lost: 0`，否则外部脚本无法区分"没有这个字段"。
    #[test]
    fn verify_report_json_focus_lost_presence() {
        let dir = tmpdir("json-focus");
        let (pkg, k_manifest) = make_package(&dir, &master_hex(), "p.exe");
        let master_file = master_keyfile(&dir);
        for (focus_lost, expect_present) in [(3u32, true), (0u32, false)] {
            let mut sheet = make_sheet(&pkg, &k_manifest);
            sheet.set_answer(0, Some("B".into()), 1_700_000_100);
            sheet.focus_lost = focus_lost;
            sheet.freeze(1_700_000_200);
            let file = dir.join(format!("answers-focus-{focus_lost}.eea"));
            write_atomic(&file, &seal(&k_manifest, &sheet).unwrap(), true).unwrap();
            let report = verify_answer_sheet_report(&file, Some(&pkg), Some(master_file.clone()));
            assert_eq!(report.code, 0, "{}", report.message);
            assert!(report.ok);
            let json = report.json();
            assert_eq!(json["ok"], serde_json::json!(true));
            assert_eq!(json["binding"], serde_json::json!(true));
            let sheet_json = &json["sheet"];
            if expect_present {
                assert_eq!(
                    sheet_json["focus_lost"],
                    serde_json::json!(3),
                    "focus_lost=3 时 JSON 必须带该字段：{json}"
                );
            } else {
                assert!(
                    sheet_json.get("focus_lost").is_none(),
                    "focus_lost=0 时 JSON 必须省略该字段：{json}"
                );
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// master 不可用（空文件/非法 hex）也必须返回 code=5 + 可展示结论，
    /// 不能让 `?` 把整个命令变成「非 0 退出但没有 JSON」。
    #[test]
    fn verify_report_master_error_is_code_5() {
        let dir = tmpdir("json-bad-master");
        let file = dir.join("answers.eea");
        std::fs::write(&file, b"whatever").unwrap();
        let empty_master = dir.join("empty-master.txt");
        std::fs::write(&empty_master, "").unwrap();
        let report = verify_answer_sheet_report(&file, None, Some(empty_master));
        assert_eq!(report.code, 5, "{}", report.message);
        assert!(!report.ok);
        assert!(report.sheet.is_none());
        let json = report.json();
        assert_eq!(json["ok"], serde_json::json!(false));
        assert_eq!(json["sheet"], serde_json::Value::Null);
        assert!(
            json["message"]
                .as_str()
                .unwrap_or_default()
                .contains("主密钥"),
            "JSON message 要点明 master 有问题：{json}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---------------------------------------------------------------- 收据校验（B2）

    /// 按服务端 `receipt.rs` 的公式写一条合法收据链，返回每行 hash。
    fn write_receipt_chain(
        dir: &std::path::Path,
        entries: &[(String, Vec<u8>, u64, u32, u64)],
    ) -> Vec<String> {
        let mut prev = String::new();
        let mut hashes = Vec::new();
        let mut text = String::new();
        for (file, bytes, student, session, at) in entries {
            let sha = sha256_hex(bytes);
            let hash = receipt_chain_hash(&prev, file, &sha, *at, *student, *session);
            text.push_str(
                &serde_json::json!({
                    "v": 1,
                    "student": student,
                    "session": session,
                    "file": file,
                    "sha256": sha,
                    "at": at,
                    "prev": prev,
                    "hash": hash,
                })
                .to_string(),
            );
            text.push('\n');
            hashes.push(hash.clone());
            prev = hash;
        }
        std::fs::write(dir.join("receipts.jsonl"), text).unwrap();
        hashes
    }

    fn write_sheet(dir: &std::path::Path, name: &str, bytes: &[u8]) {
        std::fs::write(dir.join(name), bytes).unwrap();
    }

    #[test]
    fn verify_receipts_accepts_valid_chain() {
        let dir = tmpdir("receipt-ok");
        let a = b"sheet-a".to_vec();
        let b = b"sheet-b".to_vec();
        write_sheet(&dir, "answers-2021001-1-aaaaaaaa.eea", &a);
        write_sheet(&dir, "answers-2021002-1-bbbbbbbb.eea", &b);
        write_receipt_chain(
            &dir,
            &[
                ("answers-2021001-1-aaaaaaaa.eea".into(), a, 2021001, 1, 100),
                ("answers-2021002-1-bbbbbbbb.eea".into(), b, 2021002, 1, 200),
            ],
        );

        let audit = audit_receipts(&dir, None, None).unwrap();
        assert!(audit.failures.is_empty(), "{:?}", audit.failures);
        assert!(audit.missing.is_empty());
        assert!(audit.unlisted.is_empty());
        assert_eq!(audit.receipts, 2);
        assert_eq!(audit.verified, 2);
        assert_eq!(audit.superseded, 0);
        assert_eq!(
            verify_receipts(&dir, false, None, None).unwrap(),
            0,
            "完整链 + 文件一致 → 通过"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_receipts_detects_file_tamper() {
        let dir = tmpdir("receipt-tamper");
        let good = b"sheet-a".to_vec();
        write_sheet(&dir, "answers-1-1-aaaaaaaa.eea", &good);
        write_receipt_chain(&dir, &[("answers-1-1-aaaaaaaa.eea".into(), good, 1, 1, 10)]);
        // 收卷之后有人改了文件
        write_sheet(&dir, "answers-1-1-aaaaaaaa.eea", b"TAMPERED");

        let audit = audit_receipts(&dir, None, None).unwrap();
        assert!(
            audit.failures.iter().any(|f| f.contains("sha256")),
            "必须报哈希不符：{:?}",
            audit.failures
        );
        assert_eq!(verify_receipts(&dir, true, None, None).unwrap(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_receipts_detects_missing_sheet() {
        let dir = tmpdir("receipt-missing");
        let bytes = b"sheet-a".to_vec();
        write_receipt_chain(
            &dir,
            &[("answers-1-1-aaaaaaaa.eea".into(), bytes, 1, 1, 10)],
        );
        // 不写文件：清单有、目录没有
        let audit = audit_receipts(&dir, None, None).unwrap();
        assert_eq!(audit.missing, vec!["answers-1-1-aaaaaaaa.eea".to_string()]);
        assert_eq!(verify_receipts(&dir, true, None, None).unwrap(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_receipts_detects_broken_chain() {
        let dir = tmpdir("receipt-broken");
        let a = b"a".to_vec();
        let b = b"b".to_vec();
        write_sheet(&dir, "answers-1-1-aaaaaaaa.eea", &a);
        write_sheet(&dir, "answers-2-1-bbbbbbbb.eea", &b);
        write_receipt_chain(
            &dir,
            &[
                ("answers-1-1-aaaaaaaa.eea".into(), a, 1, 1, 10),
                ("answers-2-1-bbbbbbbb.eea".into(), b, 2, 1, 20),
            ],
        );
        // 改掉第二条的 hash：链断
        let path = dir.join("receipts.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let fake = "0".repeat(64);
        lines[1]["hash"] = serde_json::json!(fake);
        let text = lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, text + "\n").unwrap();

        let audit = audit_receipts(&dir, None, None).unwrap();
        assert!(
            audit.failures.iter().any(|f| f.contains("hash")),
            "必须报链断：{:?}",
            audit.failures
        );
        assert_eq!(verify_receipts(&dir, true, None, None).unwrap(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_receipts_lists_unlisted_sheets_as_failure() {
        let dir = tmpdir("receipt-unlisted");
        let a = b"a".to_vec();
        write_sheet(&dir, "answers-1-1-aaaaaaaa.eea", &a);
        write_receipt_chain(&dir, &[("answers-1-1-aaaaaaaa.eea".into(), a, 1, 1, 10)]);
        // 目录里多出一张没人封存过的卡（伪造/拷贝进来的）
        write_sheet(&dir, "answers-9-9-ffffffff.eea", b"forged");

        let audit = audit_receipts(&dir, None, None).unwrap();
        assert_eq!(audit.unlisted, vec!["answers-9-9-ffffffff.eea".to_string()]);
        assert_eq!(verify_receipts(&dir, false, None, None).unwrap(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_receipts_treats_superseded_lines_as_history() {
        let dir = tmpdir("receipt-superseded");
        let old = b"old".to_vec();
        let new = b"new".to_vec();
        // 同一张卡先写过 old（卡坏了），后又重写成 new；磁盘上现在是 new。
        write_sheet(&dir, "answers-1-1-aaaaaaaa.eea", &new);
        write_receipt_chain(
            &dir,
            &[
                ("answers-1-1-aaaaaaaa.eea".into(), old, 1, 1, 10),
                ("answers-1-1-aaaaaaaa.eea".into(), new, 1, 1, 20),
            ],
        );

        let audit = audit_receipts(&dir, None, None).unwrap();
        assert!(audit.failures.is_empty(), "{:?}", audit.failures);
        assert_eq!(audit.receipts, 2);
        assert_eq!(audit.superseded, 1, "旧行只是历史，不算失败");
        assert_eq!(audit.verified, 1, "只有最后一条收据是权威");
        assert_eq!(verify_receipts(&dir, true, None, None).unwrap(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verify_receipts_binding_mismatch_is_failure() {
        let dir = tmpdir("receipt-binding");
        let (pkg_a, k_a) = make_package(&dir, &master_hex(), "a.exe");
        // 同 master、换 salt：key 能解开，但试卷指纹对不上
        let sub = dir.join("b");
        std::fs::create_dir_all(&sub).unwrap();
        let (pkg_b, _k_b) = make_package_with_salt(
            &sub,
            &master_hex(),
            "b.exe",
            "ffeeddccbbaa99887766554433221100",
        );

        let sheet = make_sheet(&pkg_a, &k_a);
        let bytes = common::answer_sheet::seal(&k_a, &sheet).unwrap();
        let name = "answers-2021001-1-d2c621f5.eea".to_string();
        write_sheet(&dir, &name, &bytes);
        write_receipt_chain(&dir, &[(name, bytes, 2021001, 1, 10)]);

        let audit = audit_receipts(&dir, Some(&pkg_b), Some(master_keyfile(&dir))).unwrap();
        assert_eq!(audit.binding_ok, Some(false), "{:?}", audit.failures);
        assert!(
            audit.failures.iter().any(|f| f.contains("绑定")),
            "{:?}",
            audit.failures
        );
        assert_eq!(
            verify_receipts(&dir, true, Some(&pkg_b), Some(master_keyfile(&dir))).unwrap(),
            2
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// P3：`verify-receipts --package` 要读一次包、解一次 header，循环里对每张卡复用。
    ///
    /// 这里不给「复杂度」写断言（没法在单测里稳定测 I/O 次数），而是覆盖**多张卡
    /// 全部走绑定成功**的路径：旧实现每卡都重读包 + 重解 header/PIN 表，这段重构
    /// 万一破坏复用（例如把 loaded 读成空），多卡绑定校验会立刻红。
    #[test]
    fn verify_receipts_binding_succeeds_for_multiple_cards_with_one_loaded_package() {
        let dir = tmpdir("receipt-binding-ok");
        let pkg = try_build_fixture(
            &dir,
            "pkg.exe",
            "00112233445566778899aabbccddeeff",
            &[2021001, 2021002],
            false,
            true,
            None,
            None,
        )
        .expect("双学号包应能构建");
        let master = crypto::master_from_hex(&master_hex()).unwrap();
        let k_manifest = container::manifest_key(&master);

        let mut entries = Vec::new();
        for (idx, student) in [2021001u64, 2021002].into_iter().enumerate() {
            let mut sheet = sheet_for_student(&pkg, &k_manifest, student);
            sheet.set_answer(0, Some("B".into()), 1_700_000_100 + idx as u64);
            sheet.freeze(1_700_000_200 + idx as u64);
            let bytes = common::answer_sheet::seal(&k_manifest, &sheet).unwrap();
            let name = format!("answers-{student}-1-binding.eea");
            write_sheet(&dir, &name, &bytes);
            entries.push((name, bytes, student, 1u32, 10u64 + idx as u64));
        }
        write_receipt_chain(&dir, &entries);

        let audit = audit_receipts(&dir, Some(&pkg), Some(master_keyfile(&dir))).unwrap();
        assert!(
            audit.failures.is_empty(),
            "两张卡都应绑定一致: {:?}",
            audit.failures
        );
        assert_eq!(audit.binding_ok, Some(true));
        assert_eq!(audit.verified, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn receipt_json_shape_is_stable() {
        let dir = tmpdir("receipt-json");
        let audit = ReceiptAudit {
            receipts: 1,
            superseded: 0,
            verified: 1,
            missing: vec![],
            unlisted: vec![],
            failures: vec![],
            binding_ok: None,
        };
        let value = receipt_report_json(&audit, &dir, true);
        for key in [
            "ok",
            "answers_dir",
            "receipts",
            "superseded",
            "verified",
            "missing",
            "unlisted",
            "failures",
            "binding",
        ] {
            assert!(value.get(key).is_some(), "JSON 缺字段 {key}：{value}");
        }
        assert_eq!(value["ok"], serde_json::json!(true));
        assert_eq!(value["binding"], serde_json::Value::Null);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---------------------------------------------------------------- 旧包 v6/v7 fixture

    /// 造一个最小 v6（单层大题）/v7（大题下分部分）旧包 fixture。
    ///
    /// 为什么需要：`check_binding` 对旧包有三条分支（无大题 / v6 单层 / v7 两层），
    /// 现有测试只覆盖无大题（v4）。旧包分支一旦写错，考后校验会把正确的答题卡
    /// 判成「绑定不一致」——教师会以为学生改了卡。
    /// 这里直接构造 payload（不经过 `build()`，保持"最小化"），并断言版本号真的是 6/7。
    fn make_legacy_package(dir: &std::path::Path, version: u32) -> (PathBuf, [u8; 32], [u8; 32]) {
        use common::model::{
            Question, QuestionBody, Section, SectionPart, Session, StudentReviewPolicy,
        };
        let master: [u8; 32] = [0x33; 32];
        let salt = b"legacy-fixture-salt";
        let kdf = crypto::KdfParams {
            m_cost: 8,
            t_cost: 1,
            p_cost: 1,
        };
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
            salt,
            kdf,
            true,
            None,
            None,
            StudentReviewPolicy::None,
            true,
        )
        .expect("构造旧包 payload 失败");
        let actual = u32::from_le_bytes(payload[8..12].try_into().expect("版本字段"));
        assert_eq!(actual, version, "fixture 的包版本必须真的是 v{version}");
        let pkg = dir.join(format!("legacy-v{version}.exe"));
        let bytes =
            container::append_payload_to_exe(b"legacy-stub", &payload).expect("追加 payload");
        std::fs::write(&pkg, bytes).expect("写旧包 fixture");
        let k_manifest = container::manifest_key(&master);
        (pkg, k_manifest, master)
    }

    /// 按旧包里的数据重算试卷，造一张已交卷答题卡。
    fn sheet_for_legacy(pkg: &std::path::Path, k_manifest: &[u8; 32]) -> AnswerSheet {
        use common::picker;
        let bytes = std::fs::read(pkg).expect("读旧包");
        let payload = container::extract_payload(&bytes).expect("提取 payload");
        let (header, blob) = container::parse_header(payload, k_manifest).expect("解析 header");
        let salt = hex::decode(&header.salt).expect("salt 应是 hex");
        let session = &header.sessions[0];
        let unlocked = container::try_unlock_session(session, &header, blob, 2021001, &salt)
            .expect("解锁信封")
            .expect("学号应在名单里");
        let data = container::decrypt_data(&unlocked.session_secret, &salt, &unlocked.data_ct)
            .expect("解密题库");
        let paper = if unlocked.sections.iter().any(|s| !s.parts.is_empty()) {
            picker::generate_paper_parts(2021001, 1, &salt, &data.banks, &unlocked.sections)
                .expect("v7 按部分重算试卷")
        } else {
            picker::generate_paper_sections(2021001, 1, &salt, &data.banks, &unlocked.sections)
                .expect("v6 按大题重算试卷")
        };
        let mut sheet = AnswerSheet::from_paper(&paper, 2021001, 1, 1_700_000_000);
        sheet.set_answer(0, Some("A".into()), 1_700_000_100);
        sheet.freeze(1_700_000_200);
        sheet
    }

    /// 旧包 v6/v7 fixture：`check_binding` 必须按包内 sections/parts 重算试卷并判定一致。
    #[test]
    fn check_binding_accepts_legacy_v6_and_v7_packages() {
        let dir = tmpdir("legacy-v6v7");
        for version in [6u32, 7] {
            let (pkg, k_manifest, master) = make_legacy_package(&dir, version);
            let sheet = sheet_for_legacy(&pkg, &k_manifest);
            assert!(
                check_binding(&pkg, &sheet, &k_manifest, &master).expect("旧包应能解析"),
                "v{version} 旧包：按包内 section/parts 重算的试卷必须与答题卡绑定一致"
            );
            // 版本分支真的走到了：题目数/指纹与卡对得上。
            assert_eq!(
                sheet.qids.len(),
                2,
                "v{version} fixture 应抽出 2 道题（与卡一致）"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
