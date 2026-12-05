//! exam-client：学生端（合并版单 exe）。
//!
//! ## 两种运行模式
//!
//! - **无参数启动** → GUI（学生双击 exe，输入学号即可）
//! - **有参数启动** → CLI（CI 验收、脚本、调试）
//!
//! 两种模式共用 [`workflow::unlock_with_pin`] 同一套主干逻辑，
//! 因此 GUI 与学生实际考试走的是**完全相同的代码路径**，
//! 不存在"GUI 能用但 CLI 挂了"或反过来的情况。

// release 构建不弹控制台窗口；debug 保留控制台便于看日志。
//
// **CLI 可见性（P3，文档化不修）**：发布版是 `windows_subsystem = "windows"`，
// 没有控制台，`--reset-submission` 的每行输出默认看不见——教师必须重定向
// stdout（教师手册 §8.7 的 `*> reset.log` 兜底）。不引入 `AttachConsole`
// 是因为它会改变 GUI 启动行为（在资源管理器里双击时也可能附到父控制台并
// 影响窗口生命周期），收益只是"命令行输出更显眼"，不值得动发布形态。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture_guard;
mod code_editor;
mod focus_audit;
mod gui;
mod images;
mod keys;
mod markdown;
mod nav;
mod paths;
mod single_instance;
mod submission_ledger;
mod welcome;
mod workflow;

/// 诊断开关只存在于 debug 构建（AGENTS §5：所有 `EES_*` 必须经这里访问）。
///
/// 这些开关曾长期在发布版里生效：`EES_AUTOLOGIN` 可免输学号、
/// `EES_DEBUG_*` 可把内部状态写到任意路径。它们不构成越权
/// （时间门禁照常执行），但把测试钩子留在发给学生的二进制里不合适。
///
/// 集中放在 crate 根，而不是各模块各写一份：`gui` / `welcome` / `capture_guard`
/// 三处曾经各有一段 `std::env::var`，靠人肉记住"要包 cfg"不可靠（P3）。
#[cfg(debug_assertions)]
pub(crate) fn diag_env<T: std::str::FromStr>(key: &str) -> Option<T> {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
}

#[cfg(not(debug_assertions))]
pub(crate) fn diag_env<T: std::str::FromStr>(_key: &str) -> Option<T> {
    None
}

#[cfg(debug_assertions)]
pub(crate) fn diag_path(key: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(key).map(std::path::PathBuf::from)
}

#[cfg(not(debug_assertions))]
pub(crate) fn diag_path(_key: &str) -> Option<std::path::PathBuf> {
    None
}

use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;

use common::timegate;
use workflow::{UnlockOpts, Unlocked};

#[derive(Parser)]
#[command(name = "exam-client", version, about = "保密考试系统学生端")]
struct Cli {
    /// 学号（普通考试必填；`--reset-submission` 时仍必须显式给出——
    /// `--answers-dir` 只用于发现答题卡，不能代替身份）
    #[arg(long, required_unless_present = "reset_submission")]
    student: Option<u64>,
    /// 从文件读取主密钥（64-hex）；master 不允许出现在命令行。
    /// 仅开发调试用——正常学生端不需要 master。
    #[arg(long)]
    master_file: Option<String>,
    /// 教师开考时下发的 K_manifest 文件（64 位 hex；**不是 master**）。
    /// 仅用于 `--no-embed-key` 打的包；不传时自动找包同目录的 `kmanifest.txt`。
    #[arg(long)]
    kmanifest_file: Option<String>,
    /// 自解压包路径（默认读自身）
    #[arg(long)]
    package: Option<String>,
    /// 在门禁通过后，进一步指定场次（**不能**绕过时间窗）；
    /// `--reset-submission` 时表示要重置的场次
    #[arg(long)]
    session: Option<u32>,
    /// 每生登录 PIN（包启用 PIN 登录时必填；调试用，注意进程列表可见）
    #[arg(long)]
    pin: Option<String>,
    /// 从文件读取 PIN（推荐，避免进进程列表）
    #[arg(long, conflicts_with = "pin")]
    pin_file: Option<PathBuf>,
    /// 跳过时间门禁。**仅 debug 构建可用**，release 里不存在这个参数。
    #[cfg(debug_assertions)]
    #[arg(long, hide = true)]
    skip_timegate: bool,
    /// 教师在本机重置「一机一次提交」的提交账本（学生界面没有该入口）。
    ///
    /// 只删账本，不删答题卡；删除前必须能解密记录，或记录文件名匹配当前答题卡
    /// 指纹。需要配合 `--kmanifest-file`（账本用 K_manifest 派生密钥加密），
    /// 以及**显式**的 `--student` + `--session`（`--answers-dir` 只用于发现，
    /// 不能单独触发删除）。解不开且文件名对不上的记录只标记、不删，
    /// 加 `--force-clear-corrupted` 才清理。
    #[arg(long)]
    reset_submission: bool,
    /// 重置时可选：只重置这份试卷指纹对应的账本（前 8 位用于匹配文件名）。
    /// 省略 = 该学生该场次的所有试卷指纹一起重置。
    #[arg(long)]
    fingerprint: Option<String>,
    /// 重置时扫描该目录下的 `.eea` 答题卡，按明文头部推导学生/场次/试卷指纹。
    ///
    /// 只用于**发现**与「按当前答题卡指纹授权」：真正删除必须显式给
    /// `--student` + `--session`（防止一次误扫目录就删掉别人的账本）。
    #[arg(long)]
    answers_dir: Option<PathBuf>,
    /// 重置时允许清理「解不开、且文件名对不上当前答题卡指纹」的损坏记录。
    ///
    /// 默认不删这类记录（删除前必须有解密成功或当前卡指纹作授权）；
    /// 只有教师确认目录里的残留确实无关时才显式加上本开关。
    #[arg(long)]
    force_clear_corrupted: bool,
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

/// 是否进入命令行模式。
///
/// 只有出现 `--xxx` 形式的开关才算——拖拽文件、快捷方式带路径都会传
/// 裸路径参数，那些一律当作"想开图形界面"。
fn wants_cli(args: &[String]) -> bool {
    args.iter().any(|a| a.starts_with('-'))
}

/// 第二个实例的提示（P1）。
///
/// release 是 `windows_subsystem = "windows"`、没有控制台：只 `eprintln!` 的话
/// 学生看到的就是"双击没反应"。Windows 上必须弹系统消息框；其它平台打 stderr。
fn show_already_running() {
    let text = "本机已经有一个学生端窗口在运行。\n\n\
                请回到那个窗口继续作答（不要开两个窗口，两边会互相覆盖答题卡）。\n\
                如果找不到那个窗口，请按 Alt+Tab 切换，或先关闭本程序再重新打开。";
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let text = wide(text);
        let title = wide("学生端已在运行");
        // SAFETY: 两个宽字符串都以 NUL 结尾且在调用期间存活；hwnd=null 表示无父窗口。
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
            );
        }
    }
    #[cfg(not(windows))]
    eprintln!("⚠ {text}");
}

fn main() -> Result<()> {
    install_broken_pipe_guard();
    // 触碰标记常量，确保它被链接进二进制（builder 依赖它判断 stub 状态）。
    std::hint::black_box(keys::KEY_STATE_MARKER);
    // 同上：builder 用这个标记判断 stub 是否支持 v1.11 的截屏防护。
    // 没有这一行，release 的 LTO 会把它当死代码删掉。
    std::hint::black_box(capture_guard::STUB_CAPABILITY_MARKER);

    let args: Vec<String> = std::env::args().skip(1).collect();

    if !wants_cli(&args) {
        // GUI 模式：学生双击启动。
        //
        // 判据不是"没有参数"，而是"没有 -- 开关"：
        // 资源管理器里把文件拖到 exe 图标上会把文件路径塞进 argv，
        // 旧判据会因此进 CLI → clap 报错 → release 是 windows 子系统、
        // 没有控制台，学生看到的就是"双击没反应"。
        if !args.is_empty() {
            eprintln!("⚠ 忽略非选项参数：{args:?}（以图形界面启动）");
        }
        // P1：单实例互斥。必须持有到进程结束（`_instance_lock` 不能提前 drop）：
        // 两个 GUI 实例会共用同一张答题卡并互相覆盖，双击两次是真实操作。
        // 取锁失败（用户数据目录只读等）只警告不阻断——辅助保护不能变成新的
        // "考场打不开卷"原因。
        let _instance_lock = match single_instance::default_lock_path() {
            Some(path) => match single_instance::InstanceLock::acquire(&path) {
                Ok(Some(lock)) => Some(lock),
                Ok(None) => {
                    show_already_running();
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("⚠ 无法创建单实例锁（不影响启动）：{e}");
                    None
                }
            },
            None => None,
        };
        let opts = UnlockOpts::default();
        return gui::run(opts).map_err(|e| anyhow::anyhow!("GUI 启动失败: {e}"));
    }

    // CLI 模式。
    let cli = Cli::parse();
    if cli.reset_submission {
        return run_reset_submission(&cli);
    }
    // 重置参数在普通考试里没有意义：明确拒绝，避免老师以为"传了就生效"。
    anyhow::ensure!(
        cli.fingerprint.is_none(),
        "--fingerprint 只能与 --reset-submission 一起使用"
    );
    anyhow::ensure!(
        cli.answers_dir.is_none(),
        "--answers-dir 只能与 --reset-submission 一起使用"
    );
    anyhow::ensure!(
        !cli.force_clear_corrupted,
        "--force-clear-corrupted 只能与 --reset-submission 一起使用"
    );

    let opts = UnlockOpts {
        package: cli.package.clone(),
        master_file: cli.master_file.clone(),
        kmanifest_file: cli.kmanifest_file.clone(),
        session: cli.session,
        #[cfg(debug_assertions)]
        skip_time_gate: cli.skip_timegate,
        #[cfg(not(debug_assertions))]
        skip_time_gate: false,
    };
    let pin = match (cli.pin, cli.pin_file) {
        (Some(p), _) => Some(p),
        (None, Some(path)) => Some(
            std::fs::read_to_string(&path)
                .with_context(|| format!("读取 PIN 文件 {}", path.display()))?
                .trim()
                .to_string(),
        ),
        (None, None) => None,
    };
    let student = cli
        .student
        .context("缺少 --student（普通考试必须指定学号；只有 --reset-submission 可以不带）")?;
    let unlocked = workflow::unlock_with_pin(student, pin.as_deref(), &opts)?;
    print_result(&unlocked);
    Ok(())
}

fn print_paper_item(n: usize, item: &common::picker::PaperItem) {
    println!("  {}. ({}) {}", n, item.score, item.stem);
    match &item.body {
        common::model::QuestionBody::Options { options } => {
            for opt in options {
                println!("       {}. {}", opt.key, opt.text);
            }
        }
        common::model::QuestionBody::Template {
            template,
            blank_count,
        } => {
            println!("       [模板题 · {blank_count} 空]");
            for line in template.lines() {
                println!("       | {line}");
            }
        }
        common::model::QuestionBody::Code { code, blank_count } => {
            println!("       [改错题 · {blank_count} 处]");
            for (i, line) in code.iter().enumerate() {
                println!("       {:>3}| {line}", i + 1);
            }
        }
        common::model::QuestionBody::Text => {
            for (j, opt) in item.options.iter().enumerate() {
                println!("       {}. {opt}", workflow::option_label(j));
            }
        }
    }
}

/// CLI 输出。
fn print_result(unlocked: &Unlocked) {
    println!("{}", common::watermark());
    println!();
    println!("✔ 解锁成功");
    println!("  学号: {}", unlocked.student_id);
    println!("  模式: {}", unlocked.key_source.describe());
    println!("  场次: {}", unlocked.session_id);
    println!("  时间窗: {} ~ {}", unlocked.start, unlocked.end);
    if let Some(t) = &unlocked.net {
        println!(
            "  网络时间: {}（{} 个源，分歧 {} 秒）",
            timegate::format_unix_local_zoned(t.unix),
            t.sources,
            t.spread
        );
        if t.local_skew_secs.abs() > 300 {
            println!(
                "  ⚠ 本机时钟与网络时间相差 {} 秒，判定以网络时间为准",
                t.local_skew_secs
            );
        }
    } else {
        println!("  ⚠⚠ 已跳过时间门禁（仅 debug 构建可用）⚠⚠");
    }
    println!("  试卷指纹: {}", unlocked.paper.fingerprint());
    println!();
    for sec in &unlocked.paper.sections {
        println!(
            "【{}】共 {} 题，{} 分",
            sec.title,
            sec.items.len(),
            sec.total_score()
        );
        for (n, item) in sec.items.iter().enumerate() {
            print_paper_item(n + 1, item);
        }
        println!();
    }
}

// ---------------------------------------------------------------- 重置提交账本

/// 重置目标（学生 + 场次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResetTarget {
    student: u64,
    session: u32,
}

/// `--answers-dir` 扫描出的一张答题卡（打印/授权用）。
#[derive(Debug)]
struct ScannedSheet {
    path: PathBuf,
    target: ResetTarget,
    /// 明文头部里的试卷指纹（用于「按当前答题卡指纹授权删除」）。
    fingerprint: String,
}

/// 扫描目录里的 `.eea` 答题卡，用**明文头部**推导学生/场次/试卷指纹（不需要解密）。
fn scan_answer_dir(dir: &Path) -> Result<Vec<ScannedSheet>> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("读取答题卡目录 {}", dir.display()))?;
    let mut out: Vec<ScannedSheet> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("eea"))
        {
            continue;
        }
        // 只读文件头（88 字节足够）：答题卡正文是加密的，但头部本来就有学号/场次/指纹。
        let mut head = Vec::new();
        match std::fs::File::open(&path).and_then(|file| file.take(128).read_to_end(&mut head)) {
            Ok(_) => {}
            Err(e) => {
                eprintln!("⚠ 跳过无法读取的文件 {}：{e}", path.display());
                continue;
            }
        }
        match common::answer_sheet::read_header(&head) {
            Ok(header) => out.push(ScannedSheet {
                path,
                target: ResetTarget {
                    student: header.student_id,
                    session: header.session_id,
                },
                fingerprint: header.paper_fingerprint,
            }),
            Err(e) => eprintln!(
                "⚠ 跳过无法识别的文件 {}：{e}（只支持本系统生成的 .eea）",
                path.display()
            ),
        }
    }
    Ok(out)
}

/// 决定要重置哪些学生/场次。
///
/// **删除必须显式身份**：`--answers-dir` 只负责发现答题卡（以及给「文件名匹配
/// 当前卡指纹」的授权提供指纹）。缺 `--student`/`--session` 时即使扫描到了卡，
/// 也只打印发现结果并报错退出——绝不能用扫描结果代替教师的显式指令去删账本。
fn collect_reset_targets(
    student: Option<u64>,
    session: Option<u32>,
    answers_dir: Option<&Path>,
) -> Result<(Vec<ResetTarget>, Vec<ScannedSheet>)> {
    match (student, session) {
        (Some(student), Some(session)) => {
            let scanned = match answers_dir {
                Some(dir) => scan_answer_dir(dir)?,
                None => Vec::new(),
            };
            Ok((vec![ResetTarget { student, session }], scanned))
        }
        (Some(_), None) => anyhow::bail!(
            "缺少 --session：用 --student 指定重置学生时必须同时给出 --session，拒绝执行"
        ),
        (None, Some(_)) => anyhow::bail!(
            "缺少 --student：用 --session 指定重置场次时必须同时给出 --student，拒绝执行"
        ),
        (None, None) => {
            let Some(dir) = answers_dir else {
                anyhow::bail!(
                    "缺少重置身份：请用 --student 与 --session 指明要重置的学生/场次，\
                     或用 --answers-dir 扫描答题卡（扫描只用于发现，仍必须显式给身份才能删除）"
                );
            };
            let scanned = scan_answer_dir(dir)?;
            if scanned.is_empty() {
                anyhow::bail!(
                    "在 {} 里没有找到可识别的 .eea 答题卡；\
                     请确认目录，或直接用 --student/--session 指定",
                    dir.display()
                );
            }
            for sheet in &scanned {
                println!(
                    "发现答题卡：{} → 学生 {} · 场次 #{} · 试卷指纹 {}",
                    sheet.path.display(),
                    sheet.target.student,
                    sheet.target.session,
                    sheet.fingerprint
                );
            }
            anyhow::bail!(
                "已发现 {} 张答题卡（见上），但删除提交账本必须显式指定 --student 与 --session；\
                 --answers-dir 只用于发现和「按当前答题卡指纹授权」，不能单独触发删除",
                scanned.len()
            )
        }
    }
}

/// 重置时实际扫描的答题卡目录集合。
///
/// 为什么要有「显式 / 推断」两态：答题卡同目录的隐藏账本是客户端启动时查询的
/// 位置之一（见 `gui.rs` 的 `ledger_sheet_dir`）。只扫学生端 exe 目录与
/// `%LOCALAPPDATA%\ExamSystem\answers` 时，若教师把 stub 拷到别处执行，
/// 「答题卡在考试包目录」的那份隐藏账本就永远清不掉——学生重启仍被拦。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResetScanPlan {
    /// 要检查的答题卡目录（去重、保持顺序）。
    sheet_dirs: Vec<PathBuf>,
    /// `sheet_dirs` 是否来自显式 `--answers-dir`
    /// （否则界面上必须警告「只检查了推断目录、可能漏清」）。
    answers_dir_explicit: bool,
}

/// 纯函数：决定重置时扫哪些答题卡目录。
///
/// 规则（不递归、不扫任意目录：只扫这些**确定的候选目录**，避免扩大误删面）：
/// 1. 显式 `--answers-dir` → 只用它，且不再警告；
/// 2. 否则依次加入：学生端 exe 所在目录（答题卡可写时优先落在这里，即「学生包目录」）、
///    `--kmanifest-file` 所在目录（教师通常把 kmanifest.txt 与考试包放一起，这是把
///    stub 拷到别处执行时唯一能推断出考试包目录的线索）、
///    `%LOCALAPPDATA%\ExamSystem\answers`（学生端换目录后的兜底落点）。
fn reset_scan_plan(
    answers_dir: Option<&Path>,
    kmanifest_path: Option<&Path>,
    exe_dir: Option<&Path>,
    user_answers_dir: Option<&Path>,
) -> ResetScanPlan {
    if let Some(dir) = answers_dir {
        return ResetScanPlan {
            sheet_dirs: vec![dir.to_path_buf()],
            answers_dir_explicit: true,
        };
    }
    let mut sheet_dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !sheet_dirs.contains(&dir) {
            sheet_dirs.push(dir);
        }
    };
    if let Some(dir) = exe_dir {
        push(dir.to_path_buf());
    }
    if let Some(dir) = kmanifest_path.and_then(Path::parent)
        && !dir.as_os_str().is_empty()
    {
        push(dir.to_path_buf());
    }
    if let Some(dir) = user_answers_dir {
        push(dir.to_path_buf());
    }
    ResetScanPlan {
        sheet_dirs,
        answers_dir_explicit: false,
    }
}

/// 校验并归一化 `--fingerprint`：只接受前 8 位（手册示例）或完整 64 位。
///
/// - 统一转小写：试卷指纹是小写 hex，教师从别处复制来的大写不应静默匹配失败；
/// - **长度只允许 8 或 64**：旧实现接受 8–64 位任意长度，9–63 位的"半截输入"
///   会被静默当成 8 位处理（实际匹配走 `fingerprint_short` 的前 8 位），
///   与"按完整指纹精确重置"的语义不符（P3）。
fn normalize_fingerprint_arg(raw: &str) -> Result<String> {
    let text = raw.trim().to_ascii_lowercase();
    anyhow::ensure!(
        !text.is_empty(),
        "--fingerprint 不能为空：请给试卷指纹前 8 位或完整 64 位"
    );
    anyhow::ensure!(
        text.bytes().all(|b| b.is_ascii_hexdigit()),
        "--fingerprint 必须是十六进制字符（0-9/a-f），实际 {text:?}"
    );
    anyhow::ensure!(
        text.len() == 8 || text.len() == 64,
        "--fingerprint 只接受前 8 位（例如 91d70557）或完整 64 位；实际 {} 位。\
         完整的 64 位指纹会按完整值精确匹配，前 8 位按短指纹匹配。",
        text.len()
    );
    Ok(text)
}

/// 逐字段合并重置结果。
///
/// **7 个字段一个都不能少**：旧实现只合并 `deleted/corrupted/errors`，导致
/// 「复查」永远为空、强制清理计数为 0、异指纹提示永不显示——CLI 会给出与磁盘
/// 相反的事实陈述（v1.13.3 P1）。
fn merge_clear_report(
    dst: &mut submission_ledger::ClearReport,
    src: submission_ledger::ClearReport,
) {
    dst.deleted.extend(src.deleted);
    dst.corrupted.extend(src.corrupted);
    dst.forced_corrupted.extend(src.forced_corrupted);
    dst.skipped_other_fingerprint
        .extend(src.skipped_other_fingerprint);
    dst.errors.extend(src.errors);
    dst.remaining.extend(src.remaining);
    dst.checked.extend(src.checked);
}

/// 去重且保持首次出现顺序（CLI「已检查范围」用）。
///
/// `clear()` 会按位置分多次调用（用户数据目录 / 注册表 / 每个答题卡目录各一次），
/// 同一次重置里同一位置只会出现一次；但去重后打印可以防止将来合并逻辑变化
/// 导致同一行重复出现，教师读范围时不会误以为检查了多处。
fn dedup_labels(labels: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for label in labels {
        if !out.contains(label) {
            out.push(label.clone());
        }
    }
    out
}

/// 教师重置本机提交账本（一机一次提交）。
///
/// 约束：
/// 1. **只删账本，不删答题卡**（`.eea` 一个都不碰）；
/// 2. 删除授权：每条账本要么解密成功，要么文件名匹配「当前答题卡指纹」
///    （显式 `--fingerprint` 或 `--answers-dir` 扫到的实际卡指纹）；
/// 3. 解不开且未获授权的记录只标记、不删；`--force-clear-corrupted` 才清理；
/// 4. 每删一处都打印位置，删完再复查一遍并打印仍存在的位置；
/// 5. 学生界面上**没有**这个按钮，只有教师能在本机用命令行执行。
fn run_reset_submission(cli: &Cli) -> Result<()> {
    let mut text = String::new();
    run_reset_submission_to(cli, &mut text)?;
    print!("{text}");
    Ok(())
}

/// 同 [`run_reset_submission`]，但输出写进 `String`。
///
/// 抽出来是为了能对 CLI 的**用户可见输出**做回归断言（v1.13.3 的「复查无账本」
/// 假结论、force 删除后仍打印「共删除 0 处」都因为没有 stdout 测试而漏网）。
fn run_reset_submission_to(cli: &Cli, out: &mut String) -> Result<()> {
    use std::fmt::Write as _;

    // 重置模式静默忽略无关参数会让老师以为「传了就生效」。明确拒绝。
    anyhow::ensure!(
        cli.master_file.is_none(),
        "--reset-submission 不支持 --master-file：提交账本用 K_manifest 派生密钥加密，\
         请改用 --kmanifest-file（K_manifest 可由 master 用 exam-builder --emit-keyfile 导出）"
    );
    anyhow::ensure!(
        cli.package.is_none(),
        "--reset-submission 不支持 --package：重置只处理本机的提交账本与答题卡目录"
    );
    anyhow::ensure!(
        cli.pin.is_none() && cli.pin_file.is_none(),
        "--reset-submission 不支持 --pin/--pin-file：重置不需要每生 PIN"
    );

    let kmanifest_path = cli.kmanifest_file.as_deref().context(
        "--reset-submission 需要 --kmanifest-file：提交账本用 K_manifest 派生密钥加密，\
         没有它无法核对/解密账本",
    )?;
    let raw = std::fs::read_to_string(kmanifest_path)
        .with_context(|| format!("读取 K_manifest 文件 {kmanifest_path}"))?;
    let k_manifest = workflow::parse_kmanifest_hex(&raw).map_err(|e| {
        anyhow::anyhow!(
            "K_manifest 文件不可用：{kmanifest_path}\n{e}\n\
             注意：--reset-submission 只接受 K_manifest（由 exam-builder --emit-keyfile 导出），\
             不接受 master，也不支持 --master-file。"
        )
    })?;

    // 指纹口径：前 8 位与完整 64 位都接受（匹配在 submission_ledger 里统一按短指纹）。
    let fingerprint = cli
        .fingerprint
        .as_deref()
        .map(normalize_fingerprint_arg)
        .transpose()?;

    let answers_dir = cli.answers_dir.clone();
    let (targets, scanned) =
        collect_reset_targets(cli.student, cli.session, answers_dir.as_deref())?;
    let exe_dir = crate::paths::executable_path()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let user_answers_dir = crate::paths::user_data_dir().map(|dir| dir.join("answers"));
    let plan = reset_scan_plan(
        answers_dir.as_deref(),
        Some(Path::new(kmanifest_path)),
        exe_dir.as_deref(),
        user_answers_dir.as_deref(),
    );

    let _ = writeln!(out, "{}", common::watermark());
    let _ = writeln!(
        out,
        "提交账本重置（教师操作）：只删除账本，不会删除答题卡。"
    );
    let _ = writeln!(out, "扫描计划（按参数/推断）：");
    match crate::paths::user_data_dir() {
        Some(dir) => {
            let _ = writeln!(out, "  ① 用户数据目录：{}", dir.join("submitted").display());
        }
        None => {
            let _ = writeln!(
                out,
                "  ① 用户数据目录：不可用（未设置 LOCALAPPDATA/XDG_DATA_HOME）"
            );
        }
    }
    if cfg!(windows) {
        let _ = writeln!(
            out,
            "  ② 注册表：HKCU\\Software\\EncryptedExamSystem\\Submitted"
        );
    } else {
        let _ = writeln!(out, "  ② 注册表：当前平台没有注册表");
    }
    if plan.answers_dir_explicit {
        let _ = writeln!(
            out,
            "  ③ 答题卡目录：{}（--answers-dir）",
            plan.sheet_dirs
                .first()
                .map(|dir| dir.display().to_string())
                .unwrap_or_default()
        );
    } else {
        for dir in &plan.sheet_dirs {
            // 说明每个目录是从哪推断来的，教师才能判断是否覆盖了学生包目录。
            let source = if Some(dir.as_path()) == exe_dir.as_deref() {
                "stub/学生包所在目录"
            } else if Some(dir.as_path()) == user_answers_dir.as_deref() {
                "用户数据目录兜底"
            } else {
                "由 --kmanifest-file 所在目录推断"
            };
            let _ = writeln!(out, "  ③ 推断的答题卡目录：{}（{source}）", dir.display());
        }
        // P3：旧文案写「⚠ 未检查答题卡目录」——紧跟在「推断的答题卡目录：…」后面，
        // 自相矛盾（这些目录其实都扫了），教师会误判成"目录没查"。
        // 真正要提醒的是：**没有显式指定**，只覆盖了推断目录，可能漏掉同目录隐藏账本。
        let _ = writeln!(
            out,
            "⚠ 未显式指定 --answers-dir：只检查了以上推断目录，\
             答题卡同目录的隐藏账本可能漏清。"
        );
        let _ = writeln!(
            out,
            "  若答题卡在考试包目录（例如 D:\\考试包），\
             请加 --answers-dir \"<考试包目录>\" 再执行一次。"
        );
    }

    let mut total_deleted = 0usize;
    let mut total_forced = 0usize;
    for target in &targets {
        // 当前答题卡指纹：只取与本目标学生/场次一致的卡，用于「按文件名授权删除」。
        let card_fingerprints: Vec<String> = scanned
            .iter()
            .filter(|sheet| sheet.target == *target)
            .map(|sheet| sheet.fingerprint.clone())
            .collect();
        let scope = submission_ledger::ResetScope {
            fingerprint: fingerprint.as_deref(),
            current_card_fingerprints: &card_fingerprints,
            force_clear_corrupted: cli.force_clear_corrupted,
            ..submission_ledger::ResetScope::new(target.student, target.session)
        };
        let mut merged = submission_ledger::ClearReport::default();
        // ① 用户数据目录 + 注册表（与答题卡目录无关）。
        let machine_only = submission_ledger::LedgerPaths {
            data_submitted_dir: crate::paths::user_data_dir().map(|dir| dir.join("submitted")),
            sheet_dir: None,
            registry: cfg!(windows),
        };
        merge_clear_report(
            &mut merged,
            submission_ledger::clear(&k_manifest, &scope, &machine_only),
        );
        // ② 每个可能的答题卡目录下的隐藏账本。
        for dir in &plan.sheet_dirs {
            let sheet_only = submission_ledger::LedgerPaths {
                data_submitted_dir: None,
                sheet_dir: Some(dir.clone()),
                registry: false,
            };
            merge_clear_report(
                &mut merged,
                submission_ledger::clear(&k_manifest, &scope, &sheet_only),
            );
        }

        let _ = writeln!(out);
        // P2：**实际**检查过的位置来自 `ClearReport.checked`（每次 clear 都会记录），
        // 去重后打印。旧实现只在这里把配置手的目录再列一遍，`checked` 字段成了
        // 死数据；更糟的是「复查」说法与真实扫描范围可能对不上。
        let checked = dedup_labels(&merged.checked);
        let _ = writeln!(out, "已检查范围（实际，共 {} 处）：", checked.len());
        for label in &checked {
            let _ = writeln!(out, "  · {label}");
        }
        let _ = writeln!(
            out,
            "重置范围：学生 {} · 场次 #{}",
            target.student, target.session
        );
        if let Some(fp) = &fingerprint {
            let _ = writeln!(
                out,
                "  试卷指纹过滤：{fp}（8 位=按短指纹匹配；64 位=按完整指纹精确匹配）"
            );
        }
        for sheet in scanned.iter().filter(|sheet| sheet.target == *target) {
            let _ = writeln!(
                out,
                "  当前答题卡：{}（试卷指纹 {}）",
                sheet.path.display(),
                sheet.fingerprint
            );
        }
        for label in &merged.deleted {
            let _ = writeln!(out, "  已删除：{label}");
        }
        for label in &merged.forced_corrupted {
            let _ = writeln!(
                out,
                "  ⚠ 已按 --force-clear-corrupted 删除不可校验记录：{label}"
            );
        }
        for label in &merged.skipped_other_fingerprint {
            let _ = writeln!(
                out,
                "  ⚠ 记录可解密但试卷指纹与 --fingerprint 不一致，已保留：{label}"
            );
        }
        for label in &merged.corrupted {
            let _ = writeln!(
                out,
                "  ⚠ 记录无法解密、也无法按当前答题卡指纹证明归属，已保留\
                 （如确认无关，加 --force-clear-corrupted 再执行）：{label}"
            );
        }
        if merged.deleted.is_empty()
            && merged.forced_corrupted.is_empty()
            && merged.corrupted.is_empty()
            && merged.skipped_other_fingerprint.is_empty()
            && merged.errors.is_empty()
        {
            let _ = writeln!(
                out,
                "  没有找到与该学生/场次匹配的提交账本\
                 （已检查的位置见上；本机可能从未提交，或已被重置）。"
            );
        }
        for err in &merged.errors {
            let _ = writeln!(out, "  ⚠ 删除失败：{err}");
        }
        total_deleted += merged.deleted.len() + merged.forced_corrupted.len();
        total_forced += merged.forced_corrupted.len();

        // 删后复查：把仍存在的位置如实打印出来（被保留的损坏记录/别的指纹会出现在这里）。
        if merged.remaining.is_empty() {
            if plan.answers_dir_explicit {
                let _ = writeln!(out, "  复查：已检查的位置内已无该学生/场次的提交账本。");
            } else {
                let _ = writeln!(
                    out,
                    "  复查：已检查的位置内已无该学生/场次的提交账本\
                     （⚠ 未显式指定 --answers-dir，见上方警告）。"
                );
            }
        } else {
            for label in &merged.remaining {
                let _ = writeln!(out, "  ⚠ 复查仍有提交账本：{label}");
            }
            if !cli.force_clear_corrupted {
                let _ = writeln!(
                    out,
                    "  如需清理无法校验的残留，可确认后加 --force-clear-corrupted 再执行。"
                );
            }
            if !plan.answers_dir_explicit {
                let _ = writeln!(
                    out,
                    "  注：以上仅覆盖已检查的位置；未显式指定答题卡目录（见上方警告）。"
                );
            }
        }
    }
    let _ = writeln!(out);
    if total_forced > 0 {
        let _ = writeln!(
            out,
            "完成：共删除 {total_deleted} 处提交账本（其中 --force-clear-corrupted 清理 {total_forced} 处）；\
             答题卡未做任何改动。"
        );
    } else {
        let _ = writeln!(
            out,
            "完成：共删除 {total_deleted} 处提交账本；答题卡未做任何改动。"
        );
    }
    Ok(())
}

#[cfg(test)]
mod cli_mode_tests {
    use super::wants_cli;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_args_means_gui() {
        assert!(!wants_cli(&[]));
    }

    /// 拖拽文件/快捷方式带路径：必须当 GUI，否则学生会看到"没反应"。
    #[test]
    fn bare_path_means_gui() {
        assert!(!wants_cli(&v(&["C:/exam/S.exe"])));
        assert!(!wants_cli(&v(&["C:/a b/c.txt", "another"])));
    }

    #[test]
    fn flags_mean_cli() {
        assert!(wants_cli(&v(&["--student", "123"])));
        assert!(wants_cli(&v(&["--help"])));
        assert!(wants_cli(&v(&["--version"])));
        assert!(wants_cli(&v(&["C:/x", "--student", "1"])));
    }
}

#[cfg(test)]
mod reset_submission_tests {
    use super::*;

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("exam-client").chain(args.iter().copied()))
            .expect("参数应可解析")
    }

    /// 重置模式不需要 --student；普通模式仍然必填（防止 GUI 学生误入 CLI）。
    #[test]
    fn reset_mode_does_not_require_student() {
        let parsed = cli(&["--reset-submission", "--kmanifest-file", "kmanifest.txt"]);
        assert!(parsed.reset_submission);
        assert_eq!(parsed.student, None);

        assert!(
            Cli::try_parse_from(["exam-client"]).is_err(),
            "普通启动缺 --student 必须报错"
        );
        let normal = cli(&["--student", "2021001"]);
        assert_eq!(normal.student, Some(2021001));
    }

    /// 重置必须带 K_manifest（否则账本既不能解密核对，也无法校验来源）。
    #[test]
    fn reset_requires_kmanifest_file() {
        let parsed = cli(&["--reset-submission", "--student", "1", "--session", "2"]);
        let err = run_reset_submission(&parsed).unwrap_err().to_string();
        assert!(err.contains("kmanifest"), "报错要点明缺什么：{err}");
    }

    /// 缺 --student / --session 必须**明确报错**，不能猜、更不能静默。
    #[test]
    fn reset_target_requires_student_and_session_together() {
        let e = collect_reset_targets(Some(1), None, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("缺少 --session"), "{e}");
        let e = collect_reset_targets(None, Some(1), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("缺少 --student"), "{e}");
        let e = collect_reset_targets(None, None, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("缺少重置身份"), "{e}");
        let (targets, scanned) = collect_reset_targets(Some(1), Some(2), None).unwrap();
        assert_eq!(
            targets,
            vec![ResetTarget {
                student: 1,
                session: 2
            }]
        );
        assert!(scanned.is_empty(), "没给目录时不该有扫描结果");
    }

    /// 构造一张只有明文头部的假答题卡（扫描只需要头部）。
    fn fake_card(student: u64, session: u32, fingerprint: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(common::answer_sheet::MAGIC);
        bytes.extend_from_slice(&common::answer_sheet::VERSION.to_le_bytes());
        bytes.extend_from_slice(&student.to_le_bytes());
        bytes.extend_from_slice(&session.to_le_bytes());
        bytes.extend_from_slice(fingerprint.as_bytes());
        bytes
    }

    fn tmp(tag: &str) -> PathBuf {
        let dir = PathBuf::from("target")
            .join("reset-submission-tests")
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `--answers-dir` 扫描：从明文头部推导学生/场次/指纹，坏文件跳过；
    /// 但**只发现不删除**——没有显式身份时只打印发现结果并报错。
    #[test]
    fn answers_dir_only_discovers_without_identity() {
        let dir = tmp("scan");
        let fp = "ab12cd34".repeat(8);
        std::fs::write(dir.join("a.eea"), fake_card(2021001, 1, &fp)).unwrap();
        std::fs::write(dir.join("b.eea"), fake_card(2021002, 1, &fp)).unwrap();
        std::fs::write(dir.join("bad.eea"), b"not-an-answer-sheet").unwrap();
        std::fs::write(dir.join("ignore.txt"), b"x").unwrap();

        let err = collect_reset_targets(None, None, Some(&dir))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("必须显式指定 --student 与 --session"),
            "扫描不能代替显式身份：{err}"
        );

        // 给了显式身份：扫描结果随目标一起返回（供「按文件名授权删除」用）。
        let (targets, scanned) = collect_reset_targets(Some(2021001), Some(1), Some(&dir))
            .expect("显式身份 + 目录应成功");
        assert_eq!(
            targets,
            vec![ResetTarget {
                student: 2021001,
                session: 1
            }]
        );
        assert_eq!(scanned.len(), 2, "两张可识别卡都要返回：{}", scanned.len());
        assert!(
            scanned.iter().all(|s| s.fingerprint == fp),
            "扫描必须带出明文头部里的试卷指纹"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空目录/不存在的目录要给出可操作的报错，不能静默成功。
    #[test]
    fn answers_dir_without_cards_is_an_error() {
        let dir = tmp("empty");
        let err = collect_reset_targets(None, None, Some(&dir))
            .unwrap_err()
            .to_string();
        assert!(err.contains("没有找到"), "{err}");
        let missing = dir.join("missing");
        assert!(scan_answer_dir(&missing).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--answers-dir` 只发现不删除：没有显式身份时，即使目录里有卡和账本，
    /// 也**一个账本都不能删**（item 9）。
    #[test]
    fn answers_dir_alone_never_deletes_ledgers() {
        let root = tmp("discover-only");
        let answers = root.join("answers");
        std::fs::create_dir_all(&answers).unwrap();
        let student = 9_999_999_101u64;
        let session = 3u32;
        let fp = "ab12cd34".repeat(8);
        let card = answers.join("answers-9999999101-3-ab12cd34.eea");
        std::fs::write(&card, fake_card(student, session, &fp)).unwrap();
        let km_path = root.join("kmanifest.txt");
        std::fs::write(&km_path, "11".repeat(32)).unwrap();
        let k_manifest = [0x11u8; 32];

        // 用隐藏文件落点（不需要真实用户目录权限也能写）。
        let ledger_paths = submission_ledger::LedgerPaths {
            data_submitted_dir: None,
            sheet_dir: Some(answers.clone()),
            registry: false,
        };
        let rec = submission_ledger::SubmissionRecord::new(student, session, &fp, 1234);
        let report = submission_ledger::write_record(&k_manifest, &rec, &ledger_paths);
        assert!(report.any_written(), "{report:?}");
        let hidden = answers.join(".submitted-9999999101-3-ab12cd34");
        assert!(hidden.is_file());

        let parsed = cli(&[
            "--reset-submission",
            "--kmanifest-file",
            km_path.to_str().unwrap(),
            "--answers-dir",
            answers.to_str().unwrap(),
        ]);
        let err = run_reset_submission(&parsed).unwrap_err().to_string();
        assert!(err.contains("--student"), "必须要求显式身份：{err}");
        assert!(hidden.is_file(), "没有显式身份时绝不能删除账本");
        assert!(card.is_file(), "更不能删除答题卡");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真实 CLI 路径：`--reset-submission` 只删账本、不删答题卡，删完恢复可作答。
    ///
    /// 用真实用户数据目录（CLI 就是这么定位的）但学号用测试专用值，结尾清理，
    /// 不碰真实学生的账本。
    #[test]
    fn reset_cli_deletes_only_ledger_and_keeps_answer_sheet() {
        let root = tmp("e2e");
        let answers = root.join("answers");
        std::fs::create_dir_all(&answers).unwrap();
        let student = 9_999_999_001u64;
        let session = 1u32;
        let fp = "ab12cd34".repeat(8);
        let card = answers.join("answers-9999999001-1-ab12cd34.eea");
        std::fs::write(&card, fake_card(student, session, &fp)).unwrap();
        let km_path = root.join("kmanifest.txt");
        std::fs::write(&km_path, "11".repeat(32)).unwrap();
        let k_manifest = [0x11u8; 32];

        let data_dir = crate::paths::user_data_dir()
            .expect("测试机应有用户数据目录")
            .join("submitted");
        let ledger_paths = submission_ledger::LedgerPaths {
            data_submitted_dir: Some(data_dir.clone()),
            sheet_dir: Some(answers.clone()),
            registry: false,
        };
        let rec = submission_ledger::SubmissionRecord::new(student, session, &fp, 1234);
        let report = submission_ledger::write_record(&k_manifest, &rec, &ledger_paths);
        assert!(report.any_written(), "测试账本应至少写一处：{report:?}");

        let parsed = cli(&[
            "--reset-submission",
            "--kmanifest-file",
            km_path.to_str().unwrap(),
            "--student",
            &student.to_string(),
            "--session",
            &session.to_string(),
            "--answers-dir",
            answers.to_str().unwrap(),
        ]);
        run_reset_submission(&parsed).expect("重置应成功");

        assert!(card.is_file(), "重置绝不能删除答题卡");
        assert!(
            !data_dir
                .join("submitted-9999999001-1-ab12cd34.ledger")
                .exists(),
            "用户数据目录里的账本应被删除"
        );
        assert!(
            !answers.join(".submitted-9999999001-1-ab12cd34").exists(),
            "答题卡同目录隐藏账本应被删除"
        );
        assert_eq!(
            submission_ledger::lookup(&k_manifest, student, session, &fp, &ledger_paths),
            submission_ledger::LedgerState::None,
            "重置后本机应恢复可作答"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 损坏账本：默认**不删**（零授权）；加 `--force-clear-corrupted` 才清理。
    ///
    /// 只写答题卡同目录的隐藏账本：测试机/沙箱可能不允许子进程写
    /// `%LOCALAPPDATA%`，用真实用户目录会让用例依赖运行环境。
    #[test]
    fn reset_cli_keeps_corrupted_ledger_without_force() {
        let root = tmp("corrupt");
        let answers = root.join("answers");
        std::fs::create_dir_all(&answers).unwrap();
        let student = 9_999_999_002u64;
        let session = 2u32;
        let km_path = root.join("kmanifest.txt");
        std::fs::write(&km_path, "11".repeat(32)).unwrap();
        // 一张与账本文件名无关的答题卡（指纹对不上）。
        let card = answers.join("answers-9999999002-2-ffffffff.eea");
        std::fs::write(&card, fake_card(student, session, &"ff".repeat(32))).unwrap();

        let bad = format!("{}deadbeef", submission_ledger::MAGIC_PREFIX);
        let hidden_ledger = answers.join(".submitted-9999999002-2-ab12cd34");
        std::fs::write(&hidden_ledger, &bad).unwrap();

        let base_args = [
            "--reset-submission",
            "--kmanifest-file",
            km_path.to_str().unwrap(),
            "--student",
            "9999999002",
            "--session",
            "2",
            "--answers-dir",
            answers.to_str().unwrap(),
        ];
        let parsed = cli(&base_args);
        run_reset_submission(&parsed).expect("重置命令本身应成功");
        assert!(hidden_ledger.is_file(), "解不开的账本默认不能删");
        assert!(card.is_file(), "答题卡永远不能删");

        let forced = cli(&base_args
            .iter()
            .copied()
            .chain(["--force-clear-corrupted"])
            .collect::<Vec<_>>());
        run_reset_submission(&forced).expect("强制清理应成功");
        assert!(
            !hidden_ledger.exists(),
            "加 --force-clear-corrupted 后应删除"
        );
        assert!(card.is_file(), "强制清理也只删账本");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 损坏账本的文件名匹配「当前答题卡指纹」时，**无需 --force** 也允许删除
    /// （零授权条款 2：能证明这份残骸属于眼前这张卡）。
    #[test]
    fn reset_cli_name_match_to_current_card_authorizes_corrupt_removal() {
        let root = tmp("name-auth");
        let answers = root.join("answers");
        std::fs::create_dir_all(&answers).unwrap();
        let student = 9_999_999_003u64;
        let session = 3u32;
        let fingerprint = "ab12cd34".repeat(8);
        let card = answers.join("answers-9999999003-3-ab12cd34.eea");
        std::fs::write(&card, fake_card(student, session, &fingerprint)).unwrap();
        let km_path = root.join("kmanifest.txt");
        std::fs::write(&km_path, "11".repeat(32)).unwrap();

        // 账本文件名用的是答题卡指纹前 8 位（ab12cd34），但内容解不开。
        let bad = format!("{}deadbeef", submission_ledger::MAGIC_PREFIX);
        let hidden_ledger = answers.join(".submitted-9999999003-3-ab12cd34");
        std::fs::write(&hidden_ledger, &bad).unwrap();

        let parsed = cli(&[
            "--reset-submission",
            "--kmanifest-file",
            km_path.to_str().unwrap(),
            "--student",
            "9999999003",
            "--session",
            "3",
            "--answers-dir",
            answers.to_str().unwrap(),
        ]);
        run_reset_submission(&parsed).expect("重置命令应成功");
        assert!(
            !hidden_ledger.exists(),
            "文件名匹配当前答题卡指纹时，损坏账本应被授权删除"
        );
        assert!(card.is_file(), "答题卡永远不能删");

        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------ CLI stdout 回归（P1-5 / C-P2-2/6）

    /// P3：`--fingerprint` 只接受 8 或 64 位十六进制，并统一小写。
    ///
    /// 旧实现接受 8–64 位任意长度：9–63 位的半截输入会被静默当成 8 位匹配，
    /// 与"按完整指纹精确重置"的语义不符。
    #[test]
    fn fingerprint_arg_accepts_only_8_or_64_lower_hex() {
        assert_eq!(normalize_fingerprint_arg(" 91D70557 ").unwrap(), "91d70557");
        assert_eq!(
            normalize_fingerprint_arg(&"AB12CD34".repeat(8)).unwrap(),
            "ab12cd34".repeat(8),
            "完整 64 位必须接受并转小写"
        );

        for bad in [
            "91d7055".to_string(),                    // 7 位太短
            "91d705571".to_string(),                  // 9 位半截
            "91d70557".to_string() + &"a".repeat(55), // 63 位半截
            "g1d70557".to_string(),                   // 非 hex
            "  ".to_string(),                         // 空
        ] {
            let err = normalize_fingerprint_arg(&bad)
                .expect_err("非法长度/字符必须报错")
                .to_string();
            assert!(err.contains("--fingerprint"), "报错要指出是哪个参数：{err}");
        }
        // 恰好 64 位但含非 hex：也必须拒绝。
        assert!(normalize_fingerprint_arg(&("z".repeat(64))).is_err());
    }

    /// P2：CLI 的「已检查范围」必须来自 `ClearReport.checked`（实际检查的位置），
    /// 而不是把配置手的目录再列一遍。
    #[test]
    fn reset_stdout_lists_actual_checked_scope() {
        let root = tmp("stdout-checked-scope");
        let answers = root.join("answers");
        std::fs::create_dir_all(&answers).unwrap();
        let km = write_kmanifest(&root);
        let out = run_stdout(&[
            "--reset-submission",
            "--kmanifest-file",
            km.to_str().unwrap(),
            "--student",
            "9999999206",
            "--session",
            "9",
            "--answers-dir",
            answers.to_str().unwrap(),
        ]);
        assert!(out.contains("已检查范围（实际"), "{out}");
        assert!(
            out.contains(&format!("· 答题卡目录：{}", answers.display())),
            "实际范围必须含答题卡目录：\n{out}"
        );
        if let Some(data) = crate::paths::user_data_dir() {
            assert!(
                out.contains(&format!(
                    "· 用户数据目录：{}",
                    data.join("submitted").display()
                )),
                "实际范围必须含用户数据目录：\n{out}"
            );
        }
        if cfg!(windows) {
            assert!(
                out.contains("· 注册表") && out.contains("HKCU\\Software\\EncryptedExamSystem"),
                "Windows 上实际范围必须含注册表：\n{out}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 去重保持顺序：同一位置重复出现时只打印一次。
    #[test]
    fn dedup_labels_keeps_first_order() {
        let labels = vec![
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
            "c".to_string(),
            "b".to_string(),
        ];
        assert_eq!(dedup_labels(&labels), vec!["a", "b", "c"]);
    }

    /// 跑一次重置并收集**用户可见 stdout**（断言输出与磁盘一致）。
    fn run_stdout(args: &[&str]) -> String {
        let parsed = cli(args);
        let mut out = String::new();
        run_reset_submission_to(&parsed, &mut out).expect("重置命令本身应成功");
        out
    }

    fn write_kmanifest(root: &Path) -> PathBuf {
        let path = root.join("kmanifest.txt");
        std::fs::write(&path, "11".repeat(32)).unwrap();
        path
    }

    /// 纯函数：显式 `--answers-dir` 优先，且不再拼接推断目录。
    #[test]
    fn reset_scan_plan_prefers_explicit_answers_dir() {
        let dir = PathBuf::from("D:/考试包");
        let plan = reset_scan_plan(
            Some(&dir),
            Some(Path::new("D:/other/kmanifest.txt")),
            Some(Path::new("C:/ees-reset")),
            Some(Path::new("C:/Users/x/answers")),
        );
        assert_eq!(plan.sheet_dirs, vec![dir]);
        assert!(plan.answers_dir_explicit, "显式目录必须被标记");
    }

    /// 纯函数：无 `--answers-dir` 时，从 exe 目录 + kmanifest 目录推断答题卡目录。
    #[test]
    fn reset_scan_plan_infers_package_dir_without_answers_dir() {
        let plan = reset_scan_plan(
            None,
            Some(Path::new("D:/考试包/kmanifest.txt")),
            Some(Path::new("C:/ees-reset")),
            Some(Path::new("C:/Users/x/answers")),
        );
        assert!(!plan.answers_dir_explicit);
        assert_eq!(
            plan.sheet_dirs,
            vec![
                PathBuf::from("C:/ees-reset"),
                PathBuf::from("D:/考试包"),
                PathBuf::from("C:/Users/x/answers"),
            ],
            "必须覆盖 stub 目录、kmanifest 推断出的考试包目录与用户目录"
        );

        // kmanifest 就在 exe 目录：不能重复扫描同一个目录。
        let plan = reset_scan_plan(
            None,
            Some(Path::new("C:/ees-reset/kmanifest.txt")),
            Some(Path::new("C:/ees-reset")),
            None,
        );
        assert_eq!(plan.sheet_dirs, vec![PathBuf::from("C:/ees-reset")]);
    }

    /// 没有 `--answers-dir`：必须显式警告「只检查了推断目录、可能漏清」，
    /// 复查不得说「本机已无账本」。
    ///
    /// P3：旧文案「⚠ 未检查答题卡目录」紧跟「推断的答题卡目录：…」自相矛盾
    /// （那些目录其实扫了），这里断言的是修正后的事实陈述。
    #[test]
    fn reset_stdout_warns_when_answers_dir_missing() {
        let root = tmp("stdout-no-answers-dir");
        let km = write_kmanifest(&root);
        let out = run_stdout(&[
            "--reset-submission",
            "--kmanifest-file",
            km.to_str().unwrap(),
            "--student",
            "9999999201",
            "--session",
            "7",
        ]);
        assert!(
            out.contains("未显式指定 --answers-dir"),
            "必须显式警告只覆盖了推断目录：\n{out}"
        );
        assert!(
            out.contains("可能漏清"),
            "警告要说明漏清风险（不能只写「未检查」）：\n{out}"
        );
        assert!(
            !out.contains("未检查答题卡目录"),
            "不能再说「未检查答题卡目录」——推断目录确实被检查了：\n{out}"
        );
        assert!(
            out.contains("已检查范围（实际"),
            "必须列出真正检查的位置（来自 ClearReport.checked）：\n{out}"
        );
        assert!(
            !out.contains("本机已无提交账本"),
            "只检查了部分位置时不能写「本机已无」：\n{out}"
        );
        assert!(
            out.contains("复查：已检查的位置内已无该学生/场次的提交账本"),
            "复查文案必须限定扫描范围：\n{out}"
        );
        assert!(out.contains("共删除 0 处"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 显式 `--answers-dir`：不再出现漏清警告，并列出答题卡目录。
    #[test]
    fn reset_stdout_explicit_answers_dir_lists_scope_without_warning() {
        let root = tmp("stdout-explicit");
        let answers = root.join("answers");
        std::fs::create_dir_all(&answers).unwrap();
        let km = write_kmanifest(&root);
        let out = run_stdout(&[
            "--reset-submission",
            "--kmanifest-file",
            km.to_str().unwrap(),
            "--student",
            "9999999202",
            "--session",
            "1",
            "--answers-dir",
            answers.to_str().unwrap(),
        ]);
        assert!(
            !out.contains("未显式指定 --answers-dir"),
            "显式给了目录就不该再警告：\n{out}"
        );
        assert!(
            out.contains(&format!(
                "答题卡目录：{}（--answers-dir）",
                answers.display()
            )),
            "扫描计划必须列出显式答题卡目录：\n{out}"
        );
        // P2：实际检查范围来自 ClearReport.checked，必须包含答题卡目录。
        assert!(
            out.contains("已检查范围（实际"),
            "必须打印实际检查范围：\n{out}"
        );
        assert!(
            out.contains(&format!("· 答题卡目录：{}", answers.display())),
            "实际检查范围必须来自报告（含答题卡目录）：\n{out}"
        );
    }

    /// 无 `--answers-dir` 时，从 `--kmanifest-file` 目录推断出的答题卡目录要真的被扫描：
    /// 隐藏账本必须被删掉，否则学生重启仍会被拦（P1-5 主恢复路径）。
    #[test]
    fn reset_stdout_infers_answer_sheet_dir_from_kmanifest() {
        let root = tmp("stdout-infer");
        let km = write_kmanifest(&root);
        let student = 9_999_999_202u64;
        let session = 2u32;
        let fp = "ab12cd34".repeat(8);
        let k_manifest = [0x11u8; 32];
        let paths = submission_ledger::LedgerPaths {
            data_submitted_dir: None,
            sheet_dir: Some(root.clone()),
            registry: false,
        };
        let rec = submission_ledger::SubmissionRecord::new(student, session, &fp, 1234);
        assert!(
            submission_ledger::write_record(&k_manifest, &rec, &paths).any_written(),
            "测试隐藏账本应写入"
        );
        let hidden = root.join(format!(".submitted-{student}-{session}-ab12cd34"));
        assert!(hidden.is_file());

        let out = run_stdout(&[
            "--reset-submission",
            "--kmanifest-file",
            km.to_str().unwrap(),
            "--student",
            &student.to_string(),
            "--session",
            &session.to_string(),
        ]);
        assert!(
            !hidden.exists(),
            "kmanifest 同目录（推断出的答题卡目录）里的隐藏账本必须被清除：\n{out}"
        );
        assert!(
            out.contains("由 --kmanifest-file 所在目录推断"),
            "必须说明推断来源：\n{out}"
        );
        assert!(out.contains("已删除"), "{out}");
        assert!(out.contains("共删除 1 处"), "{out}");
        assert!(
            out.contains("未显式指定 --answers-dir"),
            "仍要提醒老师显式确认答题卡目录：\n{out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `--fingerprint` 前 8 位（手册示例）与完整 64 位都必须能删可解密账本。
    #[test]
    fn reset_stdout_fp8_and_fp64_both_delete_decryptable_ledger() {
        for (tag, len, student) in [
            ("fp8", 8usize, 9_999_999_203u64),
            ("fp64", 64, 9_999_999_204),
        ] {
            let root = tmp(&format!("stdout-fingerprint-{tag}"));
            let answers = root.join("answers");
            std::fs::create_dir_all(&answers).unwrap();
            let km = write_kmanifest(&root);
            let session = 3u32;
            let fp = "ab12cd34".repeat(8);
            let k_manifest = [0x11u8; 32];
            let rec = submission_ledger::SubmissionRecord::new(student, session, &fp, 1234);
            let paths = submission_ledger::LedgerPaths {
                data_submitted_dir: None,
                sheet_dir: Some(answers.clone()),
                registry: false,
            };
            assert!(
                submission_ledger::write_record(&k_manifest, &rec, &paths).any_written(),
                "{tag} 测试账本应写入"
            );
            let hidden = answers.join(format!(".submitted-{student}-{session}-ab12cd34"));
            let input = fp[..len].to_string();
            let out = run_stdout(&[
                "--reset-submission",
                "--kmanifest-file",
                km.to_str().unwrap(),
                "--student",
                &student.to_string(),
                "--session",
                &session.to_string(),
                "--answers-dir",
                answers.to_str().unwrap(),
                "--fingerprint",
                &input,
            ]);
            assert!(
                !hidden.exists(),
                "{tag}：--fingerprint 必须能删除可解密账本：\n{out}"
            );
            assert!(out.contains("已删除"), "{tag}：\n{out}");
            assert!(
                !out.contains("没有找到"),
                "{tag}：实际删除了就不能打印「没有找到」：\n{out}"
            );
            assert!(out.contains("共删除 1 处"), "{tag}：\n{out}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// `--force-clear-corrupted` 分支：删除成功要打印、计数要算进去、复查不能自相矛盾。
    #[test]
    fn reset_stdout_force_reports_deletion_and_count() {
        let root = tmp("stdout-force");
        let answers = root.join("answers");
        std::fs::create_dir_all(&answers).unwrap();
        let km = write_kmanifest(&root);
        let student = 9_999_999_205u64;
        let session = 5u32;
        let bad = format!("{}deadbeef", submission_ledger::MAGIC_PREFIX);
        let hidden = answers.join(format!(".submitted-{student}-{session}-ab12cd34"));
        std::fs::write(&hidden, &bad).unwrap();
        let base = [
            "--reset-submission",
            "--kmanifest-file",
            km.to_str().unwrap(),
            "--student",
            "9999999205",
            "--session",
            "5",
            "--answers-dir",
            answers.to_str().unwrap(),
        ];

        // 不加 force：保留 + 如实报告残留，不能打印「没有找到」。
        let out = run_stdout(&base);
        assert!(hidden.is_file(), "零授权时不能删除损坏账本");
        assert!(out.contains("已保留"), "{out}");
        assert!(out.contains("复查仍有提交账本"), "{out}");
        assert!(
            !out.contains("复查：已检查的位置内已无"),
            "刚打印已保留，复查不能说无残留：\n{out}"
        );
        assert!(out.contains("共删除 0 处"), "{out}");

        // 加 force：真删了就要打印并计数（旧实现在这里打印「没有找到…共删除 0 处」）。
        let forced: Vec<&str> = base
            .iter()
            .copied()
            .chain(["--force-clear-corrupted"])
            .collect();
        let out = run_stdout(&forced);
        assert!(!hidden.exists(), "force 应删除损坏账本");
        assert!(
            out.contains("已按 --force-clear-corrupted 删除不可校验记录"),
            "必须打印强制删除的位置：\n{out}"
        );
        assert!(out.contains("共删除 1 处"), "{out}");
        assert!(
            out.contains("--force-clear-corrupted 清理 1 处"),
            "完成行必须给出强制清理计数：\n{out}"
        );
        assert!(
            !out.contains("没有找到"),
            "实际删除了就不能说「没有找到」：\n{out}"
        );
        assert!(!out.contains("复查仍有提交账本"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 重置模式不能静默忽略无关参数（C-P3-9）。
    #[test]
    fn reset_mode_rejects_unrelated_parameters() {
        let root = tmp("reject-params");
        let km = write_kmanifest(&root);
        let km_s = km.to_str().unwrap();
        let cases: [(&[&str], &str); 3] = [
            (&["--master-file", "master.txt"], "--master-file"),
            (&["--package", "pkg.exe"], "--package"),
            (&["--pin", "123456"], "--pin"),
        ];
        for (extra, name) in cases {
            let mut args = vec![
                "--reset-submission",
                "--kmanifest-file",
                km_s,
                "--student",
                "1",
                "--session",
                "1",
            ];
            args.extend_from_slice(extra);
            let parsed = cli(&args);
            let err = run_reset_submission(&parsed).unwrap_err().to_string();
            assert!(
                err.contains(name) && err.contains("不支持"),
                "{name} 必须被明确拒绝：{err}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 重置模式下 K_manifest 解析失败不能让学生/教师被误导去用重置不支持的
    /// `--master-file`（C-P3-9）。
    #[test]
    fn reset_kmanifest_error_does_not_send_teacher_to_master_file() {
        let root = tmp("km-error");
        let km = root.join("kmanifest.txt");
        std::fs::write(&km, "zz".repeat(32)).unwrap();
        let parsed = cli(&[
            "--reset-submission",
            "--kmanifest-file",
            km.to_str().unwrap(),
            "--student",
            "1",
            "--session",
            "1",
        ]);
        let err = run_reset_submission(&parsed).unwrap_err().to_string();
        assert!(err.contains("K_manifest"), "{err}");
        assert!(
            err.contains("不支持 --master-file"),
            "必须明确重置不支持 --master-file：{err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod diag_env_policy_tests {
    /// AGENTS §5：所有 `EES_*` 环境变量 MUST 经 `diag_env` / `diag_path`
    /// （`#[cfg(debug_assertions)]`），不能在模块里直接 `std::env::var("EES_...")`。
    ///
    /// 生产侧真正的闸门是 `diag_env`/`diag_path` 的 release 空实现；这里用源码扫描
    /// 守住"又有人图省事直接读环境变量"的回归（这次审阅发现 GUI/欢迎窗/截屏防护
    /// 三处各写了一份）。
    #[test]
    fn ees_env_vars_only_go_through_diag_helpers() {
        // 只扫这三个业务模块：本次审阅发现 GUI/欢迎窗/截屏防护各写了一份直接读取。
        // main.rs 是 diag_env/diag_path 的定义处，本身不读任何 EES_*。
        for (name, src) in [
            ("gui.rs", include_str!("gui.rs")),
            ("welcome.rs", include_str!("welcome.rs")),
            ("capture_guard.rs", include_str!("capture_guard.rs")),
        ] {
            for needle in [
                "std::env::var(\"EES_",
                "std::env::var_os(\"EES_",
                "std::env::var (\"EES_",
            ] {
                assert!(
                    !src.contains(needle),
                    "{name} 里直接读取 EES_* 环境变量（{needle}）：必须改走 diag_env/diag_path"
                );
            }
        }
    }

    /// `diag_env` 在未设置时必须返回 `None`（不会把空值当成配置）。
    #[test]
    fn missing_diag_env_is_none() {
        assert!(
            crate::diag_env::<u64>("EES_THIS_VAR_MUST_NEVER_BE_SET_IN_TESTS").is_none(),
            "未设置的环境变量必须返回 None"
        );
        assert!(
            crate::diag_path("EES_THIS_PATH_MUST_NEVER_BE_SET_IN_TESTS").is_none(),
            "未设置的诊断路径必须返回 None"
        );
    }
}
