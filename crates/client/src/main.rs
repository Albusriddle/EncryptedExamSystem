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
mod submission_ledger;
mod welcome;
mod workflow;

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

/// 未显式给 `--answers-dir` 时，答题卡可能落在这两个目录：
/// 学生端 exe 同目录（可写时优先）或 `%LOCALAPPDATA%\ExamSystem\answers`。
fn default_reset_sheet_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = crate::paths::executable_path()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.to_path_buf());
    }
    if let Some(dir) = crate::paths::user_data_dir() {
        dirs.push(dir.join("answers"));
    }
    dirs
}

fn merge_clear_report(
    dst: &mut submission_ledger::ClearReport,
    src: submission_ledger::ClearReport,
) {
    dst.deleted.extend(src.deleted);
    dst.corrupted.extend(src.corrupted);
    dst.errors.extend(src.errors);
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
    let kmanifest_path = cli.kmanifest_file.as_deref().context(
        "--reset-submission 需要 --kmanifest-file：提交账本用 K_manifest 派生密钥加密，\
         没有它无法核对/解密账本",
    )?;
    let raw = std::fs::read_to_string(kmanifest_path)
        .with_context(|| format!("读取 K_manifest 文件 {kmanifest_path}"))?;
    let k_manifest = workflow::parse_kmanifest_hex(&raw)
        .with_context(|| format!("K_manifest 文件不可用：{kmanifest_path}"))?;

    let answers_dir = cli.answers_dir.clone();
    let (targets, scanned) =
        collect_reset_targets(cli.student, cli.session, answers_dir.as_deref())?;
    // 答题卡目录：显式给了就用它；否则回退到学生端两个默认落盘目录。
    let sheet_dirs: Vec<PathBuf> = match &answers_dir {
        Some(dir) => vec![dir.clone()],
        None => default_reset_sheet_dirs(),
    };

    println!("{}", common::watermark());
    println!("提交账本重置（教师操作）：只删除账本，不会删除答题卡。");
    let mut total_deleted = 0usize;
    for target in &targets {
        // 当前答题卡指纹：只取与本目标学生/场次一致的卡，用于「按文件名授权删除」。
        let card_fingerprints: Vec<String> = scanned
            .iter()
            .filter(|sheet| sheet.target == *target)
            .map(|sheet| sheet.fingerprint.clone())
            .collect();
        let scope = submission_ledger::ResetScope {
            fingerprint: cli.fingerprint.as_deref(),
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
        for dir in &sheet_dirs {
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

        println!();
        println!(
            "重置范围：学生 {} · 场次 #{}",
            target.student, target.session
        );
        if let Some(fp) = &cli.fingerprint {
            println!("  试卷指纹过滤：{fp}（按文件名前 8 位 + 解密后记录核对）");
        }
        for sheet in scanned.iter().filter(|sheet| sheet.target == *target) {
            println!(
                "  当前答题卡：{}（试卷指纹 {}）",
                sheet.path.display(),
                sheet.fingerprint
            );
        }
        for label in &merged.deleted {
            println!("  已删除：{label}");
        }
        for label in &merged.forced_corrupted {
            println!("  ⚠ 已按 --force-clear-corrupted 删除不可校验记录：{label}");
        }
        for label in &merged.skipped_other_fingerprint {
            println!("  ⚠ 记录可解密但试卷指纹与 --fingerprint 不一致，已保留：{label}");
        }
        for label in &merged.corrupted {
            println!(
                "  ⚠ 记录无法解密、也无法按当前答题卡指纹证明归属，已保留（如确认无关，\
                 加 --force-clear-corrupted 再执行）：{label}"
            );
        }
        if merged.deleted.is_empty()
            && merged.forced_corrupted.is_empty()
            && merged.corrupted.is_empty()
        {
            println!("  没有找到与该学生/场次匹配的提交账本（本机可能从未提交，或已被重置）。");
        }
        for err in &merged.errors {
            println!("  ⚠ 删除失败：{err}");
        }
        total_deleted += merged.deleted.len() + merged.forced_corrupted.len();

        // 删后复查：把仍存在的位置如实打印出来（被保留的损坏记录/别的指纹会出现在这里）。
        if merged.remaining.is_empty() {
            println!("  复查：该学生/场次在本机已无提交账本。");
        } else {
            for label in &merged.remaining {
                println!("  ⚠ 复查仍有提交账本：{label}");
            }
            if !cli.force_clear_corrupted {
                println!("  如需清理无法校验的残留，可确认后加 --force-clear-corrupted 再执行。");
            }
        }
    }
    println!();
    println!("完成：共删除 {total_deleted} 处提交账本；答题卡未做任何改动。");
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
}
