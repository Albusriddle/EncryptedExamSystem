//! 学生端图形界面（egui/eframe）。
//!
//! 设计原则：**GUI 只是壳**。所有业务逻辑在 [`crate::workflow::unlock_with_pin`]，
//! 这里只负责收集学号、把耗时操作丢到后台线程、把结果画出来。
//!
//! ## 为什么用 mpsc 而不是 Arc<Mutex<...>>
//!
//! `Receiver::try_recv()` 天然对应"还没好 / 好了 / 线程挂了"三种状态，
//! 不需要额外的状态位；而 egui 每帧都要 `update`，锁会成为性能隐患。
//!
//! ## 为什么必须 request_repaint_after
//!
//! egui 默认只在有输入事件时重绘。后台线程完成时没有输入事件，
//! 不主动请求重绘的话界面会一直停在"正在获取时间…"，看起来像卡死。

use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;

// 诊断开关统一在 crate 根定义（`main.rs` 的 `diag_env` / `diag_path`）：AGENTS §5 要求
// 所有 `EES_*` 都经它们访问，模块内再各写一份 `std::env::var` 容易漏掉 cfg 闸门（P3）。
use crate::{diag_env, diag_path};

use crate::nav::NavState;
use crate::welcome::Welcome;
use crate::workflow::{self, KeySource, UnlockOpts, Unlocked};

/// 界面阶段。
enum Stage {
    /// 等待输入学号
    Idle {
        input: String,
        pin: String,
        error: Option<String>,
    },
    /// 后台工作中
    Busy {
        rx: Receiver<Result<Unlocked, String>>,
        started: Instant,
    },
    /// 已解锁，展示试卷
    Paper(Box<Unlocked>),
    /// 本机已交过这一场：拒绝再次进入答题（#4「一机一次提交」）。
    ///
    /// 拦截发生在**创建新空卡之前**：命中提交账本时学生端不能生成一张可作答的卡。
    Blocked {
        student_id: u64,
        session_id: u32,
        /// 账本记录的提交时间；`None` = 账本损坏无法读出。
        at: Option<u64>,
        /// 账本存在但解不开（fail-closed）。
        corrupted: bool,
        /// 本次启动找过/打算写入的答题卡路径（学生和监考据此去找卡）。
        expected_paths: Vec<std::path::PathBuf>,
    },
}

/// 用单调时钟推进的"网络时间"。
///
/// 门禁只在解锁那一刻取一次网络时间；之后如果一直显示那个值，学生看到的
/// 时间就是**冻住的**——既看不出还剩多久，也会让人怀疑程序坏了。
///
/// 但**不能**直接用本机时钟（学生改系统时间就能骗过显示，甚至影响"到点收卷"）。
/// 正确做法：记下"同步时刻的网络时间"与"当时的单调时钟"，之后
/// `网络时间 = 基准 + 单调时钟已流逝的时长`。
///
/// `Instant` 是单调的，不受系统时间调整影响；机器休眠期间它照常计时
/// （这正是我们要的：睡过去的时间也算进考试时长）。
pub struct SyncedClock {
    /// 同步那一刻的网络时间（Unix 秒）
    base_unix: u64,
    /// 同步那一刻的单调时钟
    synced_at: std::time::Instant,
}

impl SyncedClock {
    pub fn new(base_unix: u64) -> Self {
        Self {
            base_unix,
            synced_at: std::time::Instant::now(),
        }
    }

    /// 当前网络时间（Unix 秒）。
    pub fn now_unix(&self) -> u64 {
        self.now_unix_at(self.synced_at.elapsed())
    }

    /// 从"同步时刻"起经过 `elapsed` 后的网络时间。
    ///
    /// 单独抽出来是为了能脱离真实时间测试推进逻辑——否则只能 sleep。
    pub fn now_unix_at(&self, elapsed: std::time::Duration) -> u64 {
        self.base_unix + elapsed.as_secs()
    }
}

/// 当前学生端包的指纹前 8 位；读不到时返回 unknown。
fn package_fingerprint(opts: &UnlockOpts) -> String {
    let path = opts
        .package
        .as_ref()
        .map(std::path::PathBuf::from)
        .or_else(|| crate::paths::executable_path().ok());
    let Some(path) = path else {
        return "unknown".into();
    };
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return "unknown".into(),
    };
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match std::io::Read::read(&mut file, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
            }
            Err(_) => return "unknown".into(),
        }
    }
    hasher.finalize().to_hex()[..8].to_string()
}

pub struct ExamApp {
    stage: Stage,
    opts: UnlockOpts,
    /// 启动时预判的密钥来源，决定是否显示"开发模式"横幅。
    key_hint: KeySource,
    /// 顶部水印文本，构造时算一次即可。
    watermark: String,
    /// 启动欢迎弹窗（含"不再提示"）
    welcome: Welcome,
    /// 当前学生端包指纹前 8 位，登录页显示，便于核对 PIN 表/exe 是否同次打包。
    package_id: String,
    /// 右侧题号导航卡
    nav: NavState,
    /// 诊断用：启动即自动解锁指定学号（`EES_AUTOLOGIN=<学号>`）。
    /// 仅供自动化验证/远程排障，正常启动不设置该变量。
    autologin: Option<u64>,
    /// 诊断用：首帧模拟点击题号 `EES_NAV_JUMP=<N>`
    jump_once: Option<usize>,
    /// 中文字体是否加载成功（false 时界面中文会变成方块，需要提示）
    cjk_ok: bool,
    /// 上一次写诊断文件的 (时间, 是否收卷)，用于避免每帧写盘
    last_state_dump: Option<(Option<u64>, bool)>,
    /// 上一次写"收卷页布局"诊断的 (窗口矩形, 卡片矩形)。
    ///
    /// 只有 debug 构建才读它（release 下整段诊断代码不编译），
    /// 所以字段本身也要跟着 cfg——否则 release 里"赋值后从未读取"会告警。
    #[cfg(debug_assertions)]
    last_locked_dump: Option<(egui::Rect, egui::Rect)>,
    /// 答题卡（解锁成功后才有）
    sheet: Option<common::answer_sheet::AnswerSheet>,
    /// 答题卡落盘路径
    sheet_path: Option<std::path::PathBuf>,
    /// 是否有未落盘的修改
    sheet_dirty: bool,
    /// 最近一次修改时间（用于 400ms 防抖）
    last_edit: std::time::Instant,
    /// 保存失败的原因（显示给学生/监考）
    save_error: Option<String>,
    /// 交卷二次确认的**时间戳**（第一次点击时写入）。
    ///
    /// 为什么不是 bool：旧实现置 true 后只有「再点一次/点取消/换卷」才复位，
    /// 误点一次「交卷」后继续答题 40 分钟，之后任何一次点击都会**直接交卷**。
    /// 现在只在 [`CONFIRM_SUBMIT_WINDOW`] 内有效，且任何编辑/滚动/跳转都会清空。
    confirm_submit_at: Option<Instant>,
    /// 上一帧试卷滚动位置（用于「滚动即取消交卷确认」）。
    last_scroll_y: f32,
    /// 「打开答题卡所在文件夹」失败时的提示（只显示在已交卷/已结束页里，不 panic）。
    folder_error: Option<String>,
    /// 交卷页是否已经自动弹出过答题卡文件夹。
    ///
    /// 只在**首次**进入「已交卷 / 到点收卷」页时弹一次：每帧都弹会一路新开
    /// 资源管理器窗口，把学生吓一跳，也拖慢考场机器。
    post_submit_revealed: bool,
    /// 在途的「打开答题卡文件夹」后台请求。
    ///
    /// Shell API 必须在独立线程里调用（显式 COM 初始化），不能让资源管理器
    /// 卡住时把渲染线程也卡住；用 mpsc 而不是锁，和登录/解锁是同一套模式。
    reveal_rx: Option<Receiver<Result<(), String>>>,
    /// 在途请求的启动时刻（用于超时提示，不再用锁）。
    reveal_started: Option<Instant>,
    /// 在途「打开文件夹」后台线程的句柄：线程结束后 join 回收（P2）。
    ///
    /// 旧实现只丢 `reveal_rx`，线程线程/句柄只增不减；Shell 卡死时每次点击
    /// 都会再起一个永不返回的线程。现在最多只有一个在途线程，且完成即回收。
    reveal_handle: Option<std::thread::JoinHandle<()>>,
    /// 「打开文件夹」已进入**终态**（超时或后台线程异常退出，P2）。
    ///
    /// 终态后不再自动重试（每张卡仍只尝试一次）、不再每 100ms 请求重绘；
    /// 学生改用「复制路径」手动打开（按钮仍可用，只给可行动提示）。
    reveal_abandoned: bool,
    /// 交卷/到点收卷已冻结、但还没成功写提交账本（#4）。
    ///
    /// 只在**交卷成功落盘后**写账本：账本用来拦住"删卡重考"，若卡都没写成功就
    /// 先写账本，会把一个没真正交成的学生永久拦在门外。
    ledger_pending: bool,
    /// 提交账本的**独立**常驻告警（`None` = 正常）。
    ///
    /// 为什么不复用 `save_error`：答题卡保存成功会清空 `save_error`，而「账本只写进
    /// 了删卡就一起消失的隐藏文件」是另一件事——被顺手抹掉，老师会以为拦截生效了。
    ledger_error: Option<String>,
    /// 启动诊断告警（旧卡无法读取/已备份、找不到可写目录）。
    ///
    /// **独立于 `save_error`**：旧实现把「原有答题卡无法读取，已备份到 …」写进
    /// `save_error`，而紧接着首帧自动保存成功就把它清空——告警只画了 1 帧
    /// （v1.13.3 C-P2-1）。学生根本来不及看到旧答案被备份到了哪里。
    /// 只在学生点「知道了」或换卷（重新解锁）时清空。
    startup_notice: Option<String>,
    /// 找不到可写答题卡目录：**常驻**红色横幅（不可点掉，P2）。
    ///
    /// v1.13.4 把该提示放进可关闭的 `startup_notice`：学生点「知道了」后整场
    /// 再没有任何「答案不会落盘」的标识，只有交卷/到点页才再次提示（可能已经来不及）。
    /// 独立布尔字段 + 常驻横幅：直到重新解锁时真的找到可写路径才清除。
    sheet_dir_missing: bool,
    /// 「复制路径」成功后的确认反馈（P3-10）。
    ///
    /// 旧实现点了没有任何反馈，学生无法确认剪贴板里是路径而不是旧内容。
    copy_notice: Option<String>,
    /// 自动定位曾因「文件缺失」告警过（C-P3-5）。
    ///
    /// 一次性闸门置位后，学生点「重试保存」把文件补出来也不会再自动定位；
    /// 这个标志用来在补写成功后重新触发一次。
    auto_reveal_missing: bool,
    /// 考试进行中关窗的二次确认状态机（U-P2-4）。
    ///
    /// 不能用一个裸 `bool`：确认后必须记住"已放行"，否则我们自己发出的
    /// `ViewportCommand::Close` 会在下一帧变回 `close_requested()` 并被再次取消，
    /// 造成「退出考试按钮点了没反应」（v1.13.4 真实缺陷，见 `CloseGuard` 注释）。
    close_guard: CloseGuard,
    /// 上一次尝试登录的学号：登录失败返回 Idle 时保留（P3-7）。
    ///
    /// 旧实现 `Stage::Idle { input: String::new(), … }` 把学号与 PIN 一起清空，
    /// PIN 错一次就要重输 10 位学号。
    last_student_input: Option<String>,
    /// 最近一次写答题卡是否**durable 落盘成功**（交卷页要据此判断卡是否真的在盘上）。
    ///
    /// 只由 [`ExamApp::save_sheet_now`] 维护：自动保存也置位（卡确实写成功了），
    /// 写失败（含没有可写路径）置 false。交卷页拿它决定是否显示红字 + 重试。
    last_save_durable: bool,
    /// 网络时间时钟（解锁成功后才有；debug 跳过门禁时为 None）
    clock: Option<SyncedClock>,
    /// 是否已到结束时刻（到点后锁定试卷）
    expired: bool,
    /// 包策略为 free、已交卷且未到结束时的只读回看模式。
    review_mode: bool,

    /// 防截屏/录屏：是否已尝试过（只尝试一次；窗口句柄首帧之后才稳定）。
    capture_guard_done: bool,
    /// 防截屏的实际结果（失败要在界面告警，不能假装成功）。
    capture_guard_outcome: Option<crate::capture_guard::AffinityOutcome>,
    /// 切屏审计（本地 JSONL；离线环境没有服务器可上报）。
    focus_audit: crate::focus_audit::FocusAudit,
    /// 切屏审计落盘路径是否已按当前答题卡设置过。
    focus_audit_ready: bool,
    /// 切屏审计写盘失败的**独立**常驻告警（`None` = 正常）。
    ///
    /// 为什么不复用 `save_error`：答题卡保存成功会清空 `save_error`，而「切屏记录
    /// 写不进去」是另一件事——被顺手一起抹掉，老师收卡时就会以为学生没切屏。
    /// 独立字段在整个试卷阶段常驻，直到进程退出。
    focus_audit_error: Option<String>,
    /// 是否需要在下一帧把焦点交给学号输入框。
    ///
    /// 只在**首次启动**与**从错误返回 Idle** 时置 `true`。
    /// 早期实现是每帧都 `request_focus()`，结果学生按 Tab 或点击别处后
    /// 焦点立刻被抢回，根本无法离开输入框。
    focus_pending: bool,
}

impl ExamApp {
    pub fn new(cc: &eframe::CreationContext<'_>, opts: UnlockOpts) -> Self {
        // 中文字体：egui 默认字体不含 CJK，必须手动加载系统字体，
        // 否则界面上所有中文都是"□"。
        let cjk_ok = install_cjk_font(&cc.egui_ctx);
        let key_hint = workflow::peek_key_source(&opts);
        let package_id = package_fingerprint(&opts);
        Self {
            stage: Stage::Idle {
                input: String::new(),
                pin: String::new(),
                error: None,
            },
            opts,
            key_hint,
            watermark: common::watermark(),
            welcome: Welcome::new(),
            package_id,
            nav: NavState::default(),
            jump_once: diag_env::<usize>("EES_NAV_JUMP").filter(|v| *v > 0),
            autologin: diag_env::<u64>("EES_AUTOLOGIN").filter(|v| *v > 0),
            cjk_ok,
            sheet: None,
            sheet_path: None,
            sheet_dirty: false,
            last_edit: std::time::Instant::now(),
            save_error: None,
            confirm_submit_at: None,
            last_scroll_y: 0.0,
            folder_error: None,
            post_submit_revealed: false,
            reveal_rx: None,
            reveal_started: None,
            reveal_handle: None,
            reveal_abandoned: false,
            ledger_pending: false,
            ledger_error: None,
            startup_notice: None,
            sheet_dir_missing: false,
            copy_notice: None,
            auto_reveal_missing: false,
            close_guard: CloseGuard::default(),
            last_student_input: None,
            last_save_durable: false,
            review_mode: false,
            last_state_dump: None,
            #[cfg(debug_assertions)]
            last_locked_dump: None,
            clock: None,
            expired: false,
            capture_guard_done: false,
            capture_guard_outcome: None,
            focus_audit: crate::focus_audit::FocusAudit::new(),
            focus_audit_ready: false,
            focus_audit_error: None,
            focus_pending: true,
        }
    }

    /// 启动后台解锁。
    fn start_unlock(&mut self, student_id: u64, pin: String) {
        // P3-7：失败返回 Idle 时要保留学号，所以先记下来。
        self.last_student_input = Some(student_id.to_string());
        let (tx, rx) = mpsc::channel();
        let opts = self.opts.clone();
        std::thread::spawn(move || {
            // 结果转成 String 错误：anyhow::Error 不是 Send 的友好类型，
            // 跨线程传递用展示文本足够。
            let pin_arg = if pin.is_empty() {
                None
            } else {
                Some(pin.as_str())
            };
            let result =
                workflow::unlock_with_pin(student_id, pin_arg, &opts).map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
        });
        self.stage = Stage::Busy {
            rx,
            started: Instant::now(),
        };
    }

    /// 轮询后台结果。返回 `true` 表示状态有变化。
    fn poll(&mut self) -> bool {
        let Stage::Busy { rx, .. } = &self.stage else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(unlocked)) => {
                // 换卷：清掉上一份试卷残留的矩形与跳转请求
                self.nav.reset_for_new_paper();
                // 换卷/重新解锁：上一份卷的启动诊断告警不再适用。
                self.startup_notice = None;
                self.copy_notice = None;
                // 以解锁时取到的网络时间为基准建时钟；之后由单调时钟推进
                self.clock = unlocked.net.as_ref().map(|n| SyncedClock::new(n.unix));
                self.expired = false;
                let now = self.clock.as_ref().map(|c| c.now_unix()).unwrap_or(0);
                let sheet_path = answer_sheet_path(
                    unlocked.student_id,
                    unlocked.session_id,
                    &unlocked.paper.fingerprint(),
                );
                // 已有答题卡且是同一份卷：恢复；否则新建
                let expected_qids: Vec<String> = unlocked
                    .paper
                    .sections
                    .iter()
                    .flat_map(|sec| sec.items.iter().map(|it| it.id.clone()))
                    .collect();
                let paper_fp = unlocked.paper.fingerprint();
                let sheet_file_name =
                    answer_sheet_file_name(unlocked.student_id, unlocked.session_id, &paper_fp);
                let mut restored = None;
                // 若损坏卡备份失败，后续保存绝不能覆盖原文件（见下面 recovered 分支）。
                let mut save_path: Option<std::path::PathBuf> = None;
                match &sheet_path {
                    Some(path) => {
                        // v0.3.3 及更早的文件名没有指纹段：先迁移，再按新名字读
                        let legacy = path.with_file_name(format!(
                            "answers-{}-{}.eea",
                            unlocked.student_id, unlocked.session_id
                        ));
                        migrate_legacy_sheet(path, &legacy);

                        // 读文件本身可能瞬时失败（杀软扫描/网络共享抖动）：重试 1–2 次
                        // 再判"损坏"（C-P3-1）。恢复来源与写回路径的一致性由
                        // `restore_sheet_with` 统一保证（P0：曾经把恢复结果写进内层
                        // 同名变量，答案被静默丢弃，首帧空卡覆盖 `.recovered`）。
                        let outcome = restore_sheet_with(
                            path,
                            &unlocked.k_manifest,
                            unlocked.student_id,
                            unlocked.session_id,
                            &paper_fp,
                            &expected_qids,
                            read_file_with_retry,
                            |from: &Path, to: &Path| std::fs::rename(from, to),
                        );
                        restored = outcome.sheet;
                        save_path = outcome.save_path;
                        self.startup_notice = outcome.notice;
                        // 这次真的拿到了可写路径：常驻「不会落盘」横幅必须消失
                        // （只有重新解锁且找到可写路径才可能走到这里）。
                        self.sheet_dir_missing = false;
                    }
                    None => {
                        // 没有可写目录：**不要**偷偷写到当前目录（开始菜单启动时那是
                        // System32，写不进去），更不要静默——学生必须知道答案不会落盘。
                        //
                        // P2：用独立字段 + 常驻横幅，**不能**放进可点掉的
                        // `startup_notice`（学生点「知道了」后整场就再也看不到）。
                        self.sheet_dir_missing = true;
                        self.startup_notice = None;
                    }
                };
                // #8 换目录恢复：学生把 exe 挪到别处（重新下载到桌面/换机器目录）后，
                // 期望路径上没有卡，但旧卡还在 exe 原目录或 %LOCALAPPDATA%\ExamSystem\answers。
                // 新建空卡之前先按 (学生, 场次, 试卷指纹) 精确找回，绝不让学生的作答凭空消失。
                if restored.is_none()
                    && let Some((found_path, sheet)) = find_restorable_sheet(
                        &candidate_sheet_dirs(sheet_path.as_deref()),
                        &sheet_file_name,
                        &unlocked.k_manifest,
                        unlocked.student_id,
                        unlocked.session_id,
                        &paper_fp,
                        &expected_qids,
                    )
                {
                    // 优先搬回期望路径：老师仍按原目录收卡。搬不动就内存恢复，
                    // 下次保存会写到期望路径（原文件保留，不丢数据）。
                    if let Some(expected) = &sheet_path {
                        let _ = std::fs::rename(&found_path, expected);
                        save_path = Some(expected.clone());
                    } else {
                        save_path = Some(found_path);
                    }
                    restored = Some(sheet);
                }
                // 有任何可写落点（期望路径，或从其它目录找回的卡路径）就不该再喊
                // 「不会落盘」：学生之后每次保存都会写进这个路径。
                if save_path.is_some() {
                    self.sheet_dir_missing = false;
                }
                // #4「一机一次提交」：必须在创建新空卡之前查账本。
                // **恢复出的卡也会被查**（submitted=false 时）：学生删掉已交卷的卡后，
                // 旧副本 / 换目录恢复出来一张"未交卷"的卡，若只管"没有卡"的情况，
                // 他就能接着作答并再次交卷——账本命中时必须拦下（或就地冻结）。
                // 已交卷卡不查：那是学生自己的卡，走正常的已交卷/回看页。
                let restored_submitted = restored.as_ref().is_some_and(|s| s.submitted);
                // 本次是**新建空卡**（不是恢复）：上一轮同名卡留下的自动定位标记
                // 与学生这一轮作答无关，必须清掉——否则这张卡下次交卷时不会自动定位。
                let created_new_sheet = restored.is_none();
                let ledger_sheet_dir = save_path
                    .as_deref()
                    .or(sheet_path.as_deref())
                    .and_then(std::path::Path::parent);
                let ledger_paths =
                    crate::submission_ledger::LedgerPaths::for_machine(ledger_sheet_dir);
                let ledger_state = if restored_submitted {
                    crate::submission_ledger::LedgerState::None
                } else {
                    crate::submission_ledger::lookup(
                        &unlocked.k_manifest,
                        unlocked.student_id,
                        unlocked.session_id,
                        &paper_fp,
                        &ledger_paths,
                    )
                };
                if should_block_startup(restored_submitted, &ledger_state) {
                    let (at, corrupted) = match &ledger_state {
                        crate::submission_ledger::LedgerState::Found(rec) => (Some(rec.at), false),
                        _ => (None, true),
                    };
                    self.sheet = None;
                    self.sheet_path = None;
                    self.clock = None;
                    self.expired = false;
                    self.ledger_pending = false;
                    self.stage = Stage::Blocked {
                        student_id: unlocked.student_id,
                        session_id: unlocked.session_id,
                        at,
                        corrupted,
                        expected_paths: blocked_expected_paths(
                            sheet_path.as_deref(),
                            &sheet_file_name,
                        ),
                    };
                    return true;
                }
                self.sheet = Some(match restored {
                    Some(s) => s,
                    None => common::answer_sheet::AnswerSheet::from_paper(
                        &unlocked.paper,
                        unlocked.student_id,
                        unlocked.session_id,
                        now,
                    ),
                });
                // 诊断用：EES_ANSWER="0=B,1=AC" 预填答案，仅供自动化验证（release 不含）。
                // 统一经 crate::diag_env（debug 构建才生效），见 main.rs 的注释。
                #[cfg(debug_assertions)]
                if let Some(spec) = crate::diag_env::<String>("EES_ANSWER")
                    && let Some(sh) = self.sheet.as_mut()
                {
                    {
                        for part in spec.split(',') {
                            if let Some((idx, val)) = part.split_once('=')
                                && let Ok(i) = idx.parse::<usize>()
                            {
                                sh.set_answer(i, Some(val.to_string()), 1);
                            }
                        }
                    }
                }
                // 新建/恢复后立即落盘：万一学生答了两题就断电，磁盘上也有一份
                // 诊断用：EES_SUBMIT=1 直接冻结，验证"交卷后页面"（release 不含）。
                // 经 crate::diag_env 访问：只要变量存在就算设置（与旧行为一致）。
                #[cfg(debug_assertions)]
                if crate::diag_env::<String>("EES_SUBMIT").is_some()
                    && let Some(sh) = self.sheet.as_mut()
                {
                    sh.freeze(now_or_wall_clock(Some(now)));
                }
                self.sheet_dirty = true;
                self.last_edit = std::time::Instant::now()
                    .checked_sub(Duration::from_secs(5))
                    .unwrap_or_else(std::time::Instant::now);
                self.sheet_path = save_path;
                if created_new_sheet && let Some(path) = self.sheet_path.as_deref() {
                    // 新空卡：清掉上一轮同名卡的「已自动定位」标记（见上方注释）。
                    let _ = std::fs::remove_file(reveal_marker_path(path));
                }
                // 从磁盘恢复出的**已交卷**卡：它就在盘上（且刚才能解密），
                // 交卷页不需要再报「未落盘」。未交卷卡要等交卷后的 durable 写盘。
                self.last_save_durable = restored_submitted;
                // 不要无条件清空：备份失败/损坏提示必须保留到学生看到。
                self.confirm_submit_at = None;
                self.review_mode = false;
                self.folder_error = None;
                // 换卷/重登：上一份卡的「自动定位」已无意义，复位闸门并丢掉在途请求，
                // 否则下一次进入已交卷页不会自动复制/打开（或上了张卡的错误提示）。
                //
                // C-P3-6：同一张卡只自动定位一次——标记文件放在答题卡同目录，
                // 学生误关/重启客户端后不再重复弹资源管理器、重复覆盖剪贴板。
                // 换一份卷（文件名含试卷指纹）就是另一张卡，标记自然不命中。
                self.post_submit_revealed =
                    self.sheet_path.as_deref().is_some_and(reveal_marker_exists);
                self.auto_reveal_missing = false;
                self.reveal_rx = None;
                self.reveal_started = None;
                // 换卷/重登：上一张卡的「已放弃」终态不再适用于新卡（P2）。
                // 旧线程的句柄留着由 reap_reveal_thread 在完成时回收，不阻塞这里。
                self.reveal_abandoned = false;
                // C-P3-2：恢复出**已交卷**卡时补写一次账本（幂等）：上次运行可能只写进了
                // 隐藏文件（用户目录/注册表失败），不补写的话学生删卡后重启仍能重考。
                // 放在 ledger_pending 上由 save_sheet_now 成功后 flush，失败会常驻告警。
                self.ledger_pending = restored_submitted;
                self.stage = Stage::Paper(Box::new(unlocked));
                true
            }
            Ok(Err(msg)) => {
                // P3-7：只清 PIN，保留学号与错误原因（PIN 错一次不用重输 10 位学号）。
                self.stage = Stage::Idle {
                    input: self.last_student_input.take().unwrap_or_default(),
                    pin: String::new(),
                    error: Some(msg),
                };
                // 回到输入态时重新聚焦，方便学生改学号。
                self.focus_pending = true;
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.stage = Stage::Idle {
                    input: self.last_student_input.take().unwrap_or_default(),
                    pin: String::new(),
                    error: Some("后台线程异常退出（可能是内存不足）".into()),
                };
                self.focus_pending = true;
                true
            }
        }
    }
}

impl eframe::App for ExamApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // 关窗前立即落盘，避免丢掉最后 400ms 的输入
        self.save_sheet_now();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 切屏审计：只在试卷阶段计数（登录页/欢迎页的焦点变化不是"切屏"）。
        // 第一帧只记状态、不写事件（见 FocusAudit::update）。
        // **交卷/到点收卷后不再计数**：冻结进答题卡的 `focus_lost` 必须等于
        // 交卷那一刻的累计值，否则「卡里的次数」与「界面上的次数」对不上。
        if should_count_focus(
            matches!(self.stage, Stage::Paper(_)),
            self.expired,
            self.sheet.as_ref().is_some_and(|s| s.submitted),
        ) {
            let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
            self.focus_audit
                .update(focused, crate::focus_audit::now_unix());
        }
        // 切屏审计写盘失败要在界面上**常驻**可见：老师收卡时看到这条告警，才知道
        // 「没有 focus-*.jsonl」不一定是学生没切屏，而是盘不可写。用独立字段，
        // 答题卡保存成功清空 save_error 时不会把它一起抹掉。
        if let Some(err) = self.focus_audit.take_error() {
            self.focus_audit_error = Some(crate::focus_audit::ui_error_text(&err));
        }

        // 后台「打开答题卡文件夹」的结果：必须每帧轮询，且要在渲染前更新，
        // 否则自动定位的失败原因要等下一次输入事件才显示得出来。
        self.poll_reveal(ctx);

        // 题干图片超过解析缓存预算时只给**一次**明确降级说明（P2）：
        // 不缓存只会变卡，但学生看到"卡"会以为程序坏了。放进可关闭的 startup_notice：
        // 它是一条信息，不是需要整场盯着的状态。
        if let Some(msg) = crate::markdown::take_cache_degraded_notice() {
            self.startup_notice = Some(msg.to_string());
        }

        // 欢迎弹窗置顶绘制；关闭时把焦点还给学号输入框。
        //
        // P3：必须在 show 之前记下"本帧开始时是否开着"——show 会消费本帧 Enter/Esc
        // 并在同一帧把弹窗关掉；用 show 之后的 `is_open()` 做守卫恒为 false，
        // 防穿透守卫等于没有（学生按 Enter 关弹窗时会顺手发起登录）。
        let welcome_was_open = self.welcome.is_open();
        if self.welcome.show(ctx) {
            self.focus_pending = true;
        }

        // 诊断：启动即自动解锁（跳过人工输入学号）
        if let Some(sid) = self.autologin.take() {
            self.start_unlock(sid, String::new());
        }

        // 后台工作期间主动请求重绘，否则界面不刷新。
        if matches!(self.stage, Stage::Busy { .. }) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.poll();

        // U-P2-4：考试进行中关窗必须二次确认。
        // 网页端有 beforeunload，桌面端旧实现直接退出（只落盘），学生误触 Alt+F4
        // 就会中断本次考试界面且剩余时间不暂停。已交卷/到点收卷后不再拦。
        //
        // 判定走 `CloseGuard`：确认后置位 `allowed`，**不再取消**我们自己发出的
        // `ViewportCommand::Close`（它会在下一帧变回 close_requested）。
        let need_close_confirm = should_confirm_close(
            matches!(self.stage, Stage::Paper(_)),
            self.expired,
            self.sheet.as_ref().is_some_and(|s| s.submitted),
        );
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        match self
            .close_guard
            .on_frame(close_requested, need_close_confirm)
        {
            CloseFrame::AskToConfirm => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            // AllowClose：不发 CancelClose，eframe 会在本帧结束时关窗。
            CloseFrame::AllowClose | CloseFrame::None => {}
        }
        // Esc = 继续考试：对话框必须有键盘退路（退出是危险动作，不绑回车）。
        self.close_guard.cancel_on_escape(ctx);
        if self.close_guard.asking {
            let choice = render_close_confirm(ctx, self.close_guard.exit_failure.as_deref());
            match choice {
                Some(CloseConfirmChoice::Continue) => self.close_guard.cancel(),
                // P1：先保存；只有真的保存成功才关窗。失败时**不关窗**，确认框
                // 转入失败态显示原因，并给出「重试保存 / 仍然退出（可能丢失）」。
                Some(CloseConfirmChoice::Exit | CloseConfirmChoice::RetrySave) => {
                    if self.try_save_before_exit() {
                        self.close_guard.confirm_exit();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                // 学生看过失败原因后明确选择承担丢失风险：不再保存，直接关窗。
                Some(CloseConfirmChoice::ExitAnyway) => {
                    self.close_guard.confirm_exit();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                None => {}
            }
        }

        if let Some(err) = &self.save_error {
            egui::TopBottomPanel::top("save_error").show(ctx, |ui| {
                ui.colored_label(egui::Color32::from_rgb(200, 60, 60), err);
            });
        }
        // 启动诊断告警（旧卡已备份 / 无可写目录）：独立于 save_error，学生点「知道了」
        // 或换卷才清空。旧实现写进 save_error，下一帧保存成功就抹掉（C-P2-1）。
        if let Some(text) = self.startup_notice.take() {
            let mut keep = true;
            egui::TopBottomPanel::top("startup_notice").show(ctx, |ui| {
                if render_startup_notice(ui, &text) {
                    keep = false;
                }
            });
            if keep {
                self.startup_notice = Some(text);
            }
        }
        // 找不到可写答题卡目录：**常驻**红色横幅（P2、不可点掉）。
        // 放在 startup_notice 之后：即使旧卡备份告警也在，这条也永远在。
        if self.sheet_dir_missing {
            egui::TopBottomPanel::top("sheet_dir_missing").show(ctx, |ui| {
                render_sheet_dir_missing_banner(ui);
            });
        }
        // 切屏审计告警是独立面板：与答题卡保存成功/失败互不影响（见字段注释）。
        if let Some(err) = &self.focus_audit_error {
            egui::TopBottomPanel::top("focus_audit_error").show(ctx, |ui| {
                ui.colored_label(egui::Color32::from_rgb(190, 120, 0), err);
            });
        }
        // 提交账本只写进「删卡就一起消失」的隐藏文件时，也必须常驻告警：
        // 老师看到这条才知道「重启后本机可能还能再考」，而不是以为拦截生效了。
        if let Some(err) = &self.ledger_error {
            egui::TopBottomPanel::top("ledger_error").show(ctx, |ui| {
                ui.colored_label(egui::Color32::from_rgb(190, 120, 0), err);
            });
        }

        // 水印条带：声明在最前，所以位于窗口最顶部。
        egui::TopBottomPanel::top("watermark").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(&self.watermark)
                            .size(11.0)
                            .color(egui::Color32::from_gray(130)),
                    );
                });
            });
            ui.add_space(2.0);
        });

        // 顶部状态：试卷阶段显示「学号/场次/离开窗口次数」与截屏防护结果。
        // 放在固定 header 面板里（随试卷滚动的那一行不适合放"切屏次数"）。
        let paper_status: Option<(u64, u32, u32, Option<crate::capture_guard::AffinityOutcome>)> =
            match &self.stage {
                Stage::Paper(unlocked) => Some((
                    unlocked.student_id,
                    unlocked.session_id,
                    self.focus_audit.blur_count(),
                    self.capture_guard_outcome,
                )),
                _ => None,
            };
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(common::branding().display_name());
                if let Some((student_id, session_id, blur_count, guard)) = paper_status {
                    ui.separator();
                    ui.label(format!("学号 {student_id}"));
                    ui.separator();
                    ui.label(format!("场次 #{session_id}"));
                    if blur_count > 0 {
                        ui.separator();
                        let label = ui.colored_label(
                            egui::Color32::from_rgb(190, 120, 0),
                            format!("离开窗口 {blur_count} 次"),
                        );
                        // 学生告知（v1.11.1）：悬停说明语义与网页登录页、监考页小字一致
                        // ——只记录窗口失焦、可被抑制、不自动判罚。
                        label.on_hover_text(crate::focus_audit::switch_hint(blur_count));
                    }
                    if let Some(outcome) = guard
                        && outcome != crate::capture_guard::AffinityOutcome::ExcludedFromCapture
                    {
                        ui.separator();
                        let color = if outcome == crate::capture_guard::AffinityOutcome::Failed {
                            egui::Color32::from_rgb(200, 60, 60)
                        } else {
                            egui::Color32::from_rgb(190, 120, 0)
                        };
                        ui.colored_label(color, outcome.describe());
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // 只有在"需要学生自己出密钥"时才提示开发模式；
                    // 包内嵌/编译期内嵌都是正式分发形态，不该吓学生。
                    if matches!(self.key_hint, KeySource::Master) {
                        ui.colored_label(
                            egui::Color32::from_rgb(200, 120, 0),
                            "开发模式（需要密钥文件）",
                        );
                    } else if matches!(self.key_hint, KeySource::KeyFile) {
                        // 教师现场下发 K_manifest 的模式：不是开发模式，但在考场里
                        // 值得让监考一眼看到"密钥来自下发文件"，避免误判成包坏了。
                        ui.colored_label(
                            egui::Color32::from_rgb(120, 160, 90),
                            "密钥：监考下发的 kmanifest.txt",
                        );
                    }
                });
            });
            ui.add_space(6.0);
        });

        // 闭包内只读 `self.stage` 并记录"要做什么"，
        // 真正的状态切换放到闭包外面——否则 `self.start_unlock(...)`
        // 会和 `&mut self.stage` 的借用冲突。
        let mut submit: Option<(String, String)> = None;
        // 焦点标志要在闭包内外传递，先取到局部变量：
        // 闭包里已经 `&mut self.stage`，不能再借 `self.focus_pending`。
        let mut want_focus = self.focus_pending;

        egui::CentralPanel::default().show(ctx, |ui| match &mut self.stage {
            Stage::Idle { input, pin, error } => {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    // 字体缺失时中文全是方块，此时中文提示也没用——用英文说明。
                    if !self.cjk_ok {
                        ui.colored_label(
                            egui::Color32::from_rgb(200, 60, 60),
                            "CJK font not found: Chinese text may appear as boxes. \
                             Install Microsoft YaHei / SimHei and restart.",
                        );
                        ui.add_space(10.0);
                    }
                    ui.label(egui::RichText::new("请输入学号").size(18.0));
                    ui.label(
                        egui::RichText::new(format!("考试包 {}", self.package_id))
                            .size(10.0)
                            .color(egui::Color32::GRAY),
                    );
                    ui.add_space(12.0);

                    let resp = ui.add(
                        egui::TextEdit::singleline(input)
                            .hint_text("学号")
                            .desired_width(240.0)
                            .font(egui::TextStyle::Heading),
                    );
                    // 只在需要时聚焦一次（不是每帧），否则无法用 Tab 切走。
                    if want_focus {
                        resp.request_focus();
                        want_focus = false;
                    }

                    ui.add_space(10.0);
                    ui.label(egui::RichText::new("登录 PIN（没有则留空）").size(14.0));
                    let pin_resp = ui.add(
                        egui::TextEdit::singleline(pin)
                            .hint_text("6 位 PIN")
                            .password(true)
                            .desired_width(240.0),
                    );

                    ui.add_space(16.0);

                    let clicked = ui
                        .add_sized([240.0, 40.0], egui::Button::new("开始考试"))
                        .clicked();
                    // Enter 在学号框与 PIN 框都要能登录：启用 PIN 的场次里学生最后填的是
                    // PIN，按回车没反应会以为程序卡了（P3-8）。
                    let pressed_enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let enter_student = resp.lost_focus() && pressed_enter;
                    let enter_pin = pin_resp.lost_focus() && pressed_enter;

                    if should_submit_login(clicked, enter_student || enter_pin, welcome_was_open) {
                        // 欢迎弹窗打开时，Enter/Esc 由弹窗消费；不能让登录框同时收到
                        // 回车提交（否则学生"关弹窗"会顺手发起登录，见 UX P3）。
                        // 守卫用的是**本帧开始前**的弹窗状态（welcome_was_open），
                        // 不能用 show 之后的 is_open()：那一帧弹窗已经被 Enter 关掉了。
                        submit = Some((input.clone(), pin.clone()));
                    }

                    if let Some(e) = error {
                        ui.add_space(14.0);
                        ui.colored_label(egui::Color32::from_rgb(200, 60, 60), e.as_str());
                    }

                    ui.add_space(28.0);
                    ui.label(
                        egui::RichText::new("提示：本场考试按网络时间自动判定，无需选择场次。")
                            .size(12.0)
                            .color(egui::Color32::GRAY),
                    );
                });
            }

            Stage::Busy { started, .. } => {
                ui.add_space(80.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(16.0);
                    let elapsed = started.elapsed().as_secs_f32();
                    // 后台到底做到哪一步只有工作线程知道，界面**不能按秒数猜阶段**：
                    // 旧实现 1s 后一律显示「正在校验考试时间与名单…」，网慢时学生看到
                    // 的"阶段"是编的（P3-9）。这里只描述正在做的事，慢就如实说慢。
                    ui.label(
                        egui::RichText::new("正在连接服务器校验考试时间（需要联网，请稍候）…")
                            .size(16.0),
                    );
                    if elapsed >= 3.0 {
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new("网络较慢，仍在尝试获取可信时间；请勿关闭窗口。")
                                .size(13.0)
                                .color(egui::Color32::from_rgb(190, 120, 0)),
                        );
                    }
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(format!("已用时 {elapsed:.1} 秒"))
                            .size(12.0)
                            .color(egui::Color32::GRAY),
                    );
                });
            }

            // #4「一机一次提交」：本机已交过这一场，拒绝再次作答。
            // 这是**学生可见**的拦截页：不能给"重新开始"之类的按钮，只能联系监考。
            Stage::Blocked {
                student_id,
                session_id,
                at,
                corrupted,
                expected_paths,
            } => {
                ui.add_space(60.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("本机已交卷，不能再次作答")
                            .size(30.0)
                            .strong()
                            .color(egui::Color32::from_rgb(200, 60, 60)),
                    );
                    ui.add_space(16.0);
                    ui.label(
                        egui::RichText::new(format!("学号 {student_id} · 场次 #{session_id}"))
                            .size(16.0),
                    );
                    if let Some(at) = at {
                        ui.label(format!(
                            "本机提交时间：{}",
                            common::timegate::format_unix_local_zoned(*at)
                        ));
                    }
                    if *corrupted {
                        ui.add_space(10.0);
                        ui.colored_label(
                            egui::Color32::from_rgb(200, 120, 40),
                            "检测到本机的提交记录，但记录无法校验（可能被改动）。\
                             为避免重复作答，已按已交卷处理。\n\
                             可以先完全关闭本程序再重新打开一次；仍被拦截时请联系监考。",
                        );
                    }
                    // #8：拦截页显示「期望的答题卡路径」，学生/监考才能对上号找卡。
                    if !expected_paths.is_empty() {
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new("本次启动查找/准备写入的答题卡路径：").size(13.0),
                        );
                        for path in expected_paths {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(path.display().to_string())
                                        .monospace()
                                        .size(13.0),
                                )
                                .wrap(),
                            );
                        }
                    }
                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new(
                            "本机已经提交过本场答题卡，为防止重复作答，本场不能再次进入。",
                        )
                        .size(16.0),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(
                            "如确需重考，请举手联系监考执行重置：重置必须在这台学生机上、\
                             用该学生的 Windows 账户执行（教师手册 §8.7）。",
                        )
                        .size(16.0)
                        .strong(),
                    );
                    ui.add_space(20.0);
                    ui.label(
                        egui::RichText::new("如需帮助，请举手联系监考老师。")
                            .color(egui::Color32::GRAY),
                    );
                });
            }

            Stage::Paper(_) => {}
        });

        self.focus_pending = want_focus;

        // 试卷阶段：题号卡与试卷需要在同一个 pass 里按顺序渲染，
        // 因此不放进 CentralPanel 的闭包，而是单独处理。
        if let Stage::Paper(unlocked) = &self.stage {
            // 每秒重绘：网络时间要"走"，到点要自动收卷。
            // 没有这一行，界面只会在鼠标动的时候刷新，时间看起来是冻住的。
            ctx.request_repaint_after(std::time::Duration::from_secs(1));

            // 切屏审计文件与答题卡同目录。**路径真的设置成功后**才置位：首帧
            // `sheet_path` 可能还是 None（v1.11 的旧实现无条件置位 → 整场不写日志）。
            let paper_fp = unlocked.paper.fingerprint();
            self.focus_audit_ready = crate::focus_audit::sync_path(
                &mut self.focus_audit,
                self.focus_audit_ready,
                self.sheet_path.as_deref(),
                unlocked.student_id,
                unlocked.session_id,
                &paper_fp,
            );

            // 防截屏/录屏：窗口句柄首帧之后才稳定，只尝试一次。
            if !self.capture_guard_done {
                self.capture_guard_done = true;
                if crate::capture_guard::guard_enabled(unlocked.capture_guard) {
                    let outcome = crate::capture_guard::apply_own_window();
                    eprintln!("{}", outcome.describe());
                    self.capture_guard_outcome = Some(outcome);
                }
            }

            let now = self.clock.as_ref().map(|c| c.now_unix());
            // 考生水印：学号 + 场次 + 实时时间，画在前景层（不拦截输入）。
            // 手机拍照挡不住，但照片会带上可追溯的学号。
            crate::capture_guard::paint_watermark(
                ctx,
                &crate::capture_guard::watermark_text(
                    unlocked.student_id,
                    unlocked.session_id,
                    &crate::capture_guard::now_hhmmss(),
                ),
            );
            if !self.expired && now.is_some_and(|n| workflow::is_expired(n, unlocked.end_unix)) {
                self.expired = true;
                // 到点收卷与手动交卷共用同一个冻结入口：切屏次数在冻结那一刻写进卡。
                // 取 max(内存, JSONL)：重启后内存计数可能少算了之前已经落盘的切屏。
                let focus_count = self.focus_audit.count_for_freeze();
                if let Some(sheet) = self.sheet.as_mut()
                    && !sheet.submitted
                {
                    let (should_freeze, note) = expiry_action(sheet);
                    if should_freeze {
                        freeze_sheet(sheet, now_or_wall_clock(now), focus_count);
                        self.sheet_dirty = true;
                        // 卡落盘成功后再写提交账本（见 `flush_submission_ledger`）。
                        self.ledger_pending = true;
                    } else {
                        // 超限：不冻结，把「需监考处理」常驻在顶部错误条里。
                        self.save_error = note;
                    }
                }
                // 标题栏也换成"已结束"：学生切到别的窗口后，一眼能看出状态；
                // 同时让 release 包的行为可以被外部自动化验证（读窗口标题）。
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                    "{} · 考试已结束",
                    common::branding().product
                )));
            }

            // 诊断放在收卷判断**之前**：这样收卷后 dump 仍在更新，
            // 能验证"时间在走 + 到点变 expired=true"，不依赖截图。
            // 只在"秒数或收卷状态变化"时写盘：这一帧会因为鼠标移动而
            // 每秒重绘几十次，每帧都写就是几十次磁盘 IO。
            let snapshot = (now, self.expired);
            if self.last_state_dump != Some(snapshot) {
                self.last_state_dump = Some(snapshot);
                if let Some(path) = diag_path("EES_DEBUG_NAV") {
                    // 单独一个 .state 文件：完整 dump 只在渲染试卷时写，
                    // 收卷后就不写了，无法用来观察"到点"这件事。
                    let state_path = path.with_extension("state");
                    self.nav.dump_state(&state_path, now, self.expired);
                }
            }

            if self.expired {
                // 到点收卷：直接关掉试卷与题号卡，避免"时间到了还能看题"。
                let mut card_rect = egui::Rect::NOTHING;
                let mut panel_rect = egui::Rect::NOTHING;
                // 到点收卷页不提供回看（review_available=false）：这个出参只是
                // `render_locked` 的统一签名占位，**不读取**。叫 `_` 开头避免
                // 读者误以为到点页支持回看（P3：旧变量名 `no_review` 是死变量）。
                let mut review_request_ignored = false;
                // 答题卡路径与冻结后的切屏次数都要在收卷页醒目展示（#2/#3）。
                // 路径用 clone：闭包里还要 `&mut self.folder_error`，避免和 `self` 的
                // 其它字段借用打架。
                let sheet_path = self.sheet_path.clone();
                let focus_lost = self.sheet.as_ref().map_or(0, |s| s.focus_lost);
                let frozen = self.sheet.as_ref().is_some_and(|s| s.submitted);
                // 锁定页只需要场次与结束时间：先快照出来，下面才能调用 `&mut self` 的
                // 保存/自动定位（否则会与 `&Unlocked` 的借用冲突）。
                let session_id = unlocked.session_id;
                let end = unlocked.end.clone();
                // 冻结后的答题卡必须**先 durable 落盘**再读保存态：旧顺序是帧尾才写盘，
                // 锁定页第一帧会先闪一下「答题卡未落盘」红字（学生看到会以为交卷没成功）。
                self.maybe_save_sheet();
                // 交卷页的保存态：只有真正 durable 写盘成功才显示「已保存到」。
                let durable = self.last_save_durable;
                let mut retry_requested = false;
                let mut reveal_requested: Option<std::path::PathBuf> = None;
                egui::CentralPanel::default().show(ctx, |ui| {
                    panel_rect = ui.max_rect();
                    card_rect = render_locked(
                        ui,
                        session_id,
                        &end,
                        now,
                        LockedMode::Expired,
                        false,
                        &mut review_request_ignored,
                        sheet_path.as_deref(),
                        focus_lost,
                        frozen,
                        durable,
                        &mut self.folder_error,
                        &mut reveal_requested,
                        &mut retry_requested,
                        &mut self.copy_notice,
                    );
                });
                // 到点收卷的超限分支（frozen=false）也可能显示路径：没有可冻结的卡，
                // 自动定位只在真的冻结且落盘后才有意义，这里不做额外动作。
                // 「打开所在文件夹」按钮改为后台线程执行：渲染里只记请求，这里才真正启动。
                if let Some(path) = reveal_requested.take() {
                    self.start_reveal(path);
                }
                if retry_requested {
                    // 复用现有写盘函数：重试成功后下一帧红字自动消失。
                    self.save_sheet_now();
                }
                // 到点收卷同样要交卡：进入锁定页时自动复制路径并打开答题卡文件夹
                // （只一次；失败显示原因）。放在重试保存之后：若学生刚点过
                // 「重试保存」且成功，这一帧就能触发。
                self.maybe_auto_reveal(ctx, frozen, self.last_save_durable);
                // 布局自检：卡片必须水平居中、且落在下半屏、且不被裁掉。
                #[cfg(debug_assertions)]
                if self.last_locked_dump != Some((panel_rect, card_rect))
                    && let Some(path) = diag_path("EES_DEBUG_NAV")
                {
                    self.last_locked_dump = Some((panel_rect, card_rect));
                    let out = path.with_extension("locked");
                    let _ = std::fs::write(
                        &out,
                        format!(
                            "window={panel_rect:?}\ncard={card_rect:?}\n\
                             center_dx={:.1}\ncard_top_ratio={:.3}\ncard_bottom_ratio={:.3}\n",
                            card_rect.center().x - panel_rect.center().x,
                            (card_rect.min.y - panel_rect.min.y) / panel_rect.height(),
                            (card_rect.max.y - panel_rect.min.y) / panel_rect.height(),
                        ),
                    );
                }
                let _ = (card_rect, panel_rect);
                self.maybe_save_sheet();
                return;
            }

            let review_available = self.sheet.as_ref().is_some_and(|s| {
                unlocked
                    .student_review
                    .allows_review(s.submitted, self.expired)
            });
            if self.review_mode && !review_available {
                self.review_mode = false;
            }

            // 回看页固定工具栏：只读回看时可随时返回已交卷页。
            // 放在 CentralPanel 之前，避免按钮随试卷滚动消失。
            if self.review_mode {
                let mut leave_review = false;
                egui::TopBottomPanel::top("review_toolbar").show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("← 返回已交卷页").clicked() {
                            leave_review = true;
                        }
                        ui.separator();
                        ui.label(
                            egui::RichText::new("📖 只读回看 · 不能修改答案")
                                .size(13.0)
                                .color(egui::Color32::from_rgb(120, 150, 180)),
                        );
                    });
                });
                if leave_review || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                    self.review_mode = false;
                    self.confirm_submit_at = None;
                    // 保留阅读位置，只清待跳转/矩形缓存。
                    self.nav.reset_for_new_paper();
                }
            }

            // 提前交卷：直接进"已交卷"页，不要让学生继续盯着试卷
            #[allow(clippy::collapsible_if)]
            if let Some(at) = self
                .sheet
                .as_ref()
                .filter(|s| s.submitted)
                .and_then(|s| s.submitted_unix)
            {
                if !self.review_mode {
                    let mut review_requested = false;
                    let mut retry_requested = false;
                    let sheet_path = self.sheet_path.clone();
                    let focus_lost = self.sheet.as_ref().map_or(0, |s| s.focus_lost);
                    let durable = self.last_save_durable;
                    // 锁定页只需要场次与结束时间：先快照出来，下面才能调用 `&mut self`
                    // 的自动定位（否则会与 `&Unlocked` 的借用冲突）。
                    let session_id = unlocked.session_id;
                    let end = unlocked.end.clone();
                    // 提前交卷同样要交卡：进入锁定页时自动复制路径并打开答题卡文件夹
                    // （只一次；失败显示原因；未落盘/未冻结时等待，见 `maybe_auto_reveal`）。
                    self.maybe_auto_reveal(ctx, true, durable);
                    let mut reveal_requested: Option<std::path::PathBuf> = None;
                    egui::CentralPanel::default().show(ctx, |ui| {
                        render_locked(
                            ui,
                            session_id,
                            &end,
                            now,
                            LockedMode::Submitted { at },
                            review_available,
                            &mut review_requested,
                            sheet_path.as_deref(),
                            focus_lost,
                            true,
                            durable,
                            &mut self.folder_error,
                            &mut reveal_requested,
                            &mut retry_requested,
                            &mut self.copy_notice,
                        );
                    });
                    // 「打开所在文件夹」按钮改为后台线程执行：渲染里只记请求。
                    if let Some(path) = reveal_requested.take() {
                        self.start_reveal(path);
                    }
                    if retry_requested {
                        // 复用现有写盘函数：写成功后下一帧红字与重试按钮消失。
                        self.save_sheet_now();
                    }
                    if review_requested {
                        self.review_mode = true;
                    }
                    self.maybe_save_sheet();
                    return;
                }
            }

            let sections: Vec<(String, Vec<(String, usize)>)> = unlocked
                .paper
                .sections
                .iter()
                .map(|s| {
                    // 学生端只按大题分块：部分仅用于抽题，不在 UI 展示
                    let parts = vec![(String::new(), s.items.len())];
                    (s.title.clone(), parts)
                })
                .collect();

            // 诊断：模拟点击某个题号（验证跳转链路）
            if let Some(idx) = self.jump_once.take() {
                self.nav.debug_jump(idx);
            }

            // ① 题号卡（点击只写 pending，不立即滚动）
            //    已答/未答按答题卡算；索引 0 号位空着，题号从 1 开始。
            let now_instant = Instant::now();
            let mut flags = vec![false];
            if let Some(sheet) = &self.sheet {
                flags.extend(sheet.answers.iter().map(|a| a.is_some()));
            }
            self.nav.set_answered(flags);
            let nav_submitted = self.sheet.as_ref().is_some_and(|s| s.submitted);
            let nav_can_submit = self.sheet.as_ref().is_some_and(|s| !s.submitted) && !self.expired;
            let mut cancel_confirm = false;
            self.nav.show(
                ctx,
                &sections,
                nav_can_submit,
                nav_submitted,
                confirm_is_active(self.confirm_submit_at, now_instant),
                &mut cancel_confirm,
            );
            if cancel_confirm {
                // 题号卡「取消交卷」：立即退出确认态，不能等到 5 秒超时（P3-1）。
                self.confirm_submit_at = None;
            }
            #[allow(clippy::collapsible_if)]
            if self.nav.take_submit_requested() {
                // 交卷那一刻把切屏次数一起冻结进卡（#3）；先取计数再借 `self.sheet`。
                // max(内存, JSONL)：重启后不能少算之前落盘的切屏记录。
                let focus_count = self.focus_audit.count_for_freeze();
                if let Some(sheet) = self.sheet.as_mut() {
                    if !sheet.submitted && !self.expired {
                        if confirm_is_active(self.confirm_submit_at, now_instant) {
                            // 与页内按钮同一套判定：超限时绝不冻结（冻结后改不回来）。
                            match try_submit(sheet, now_or_wall_clock(now), focus_count) {
                                Ok(()) => {
                                    self.confirm_submit_at = None;
                                    self.sheet_dirty = true;
                                    self.last_edit = Instant::now();
                                    self.ledger_pending = true;
                                }
                                Err(reason) => self.save_error = Some(reason),
                            }
                        } else {
                            self.confirm_submit_at = Some(now_instant);
                        }
                    }
                }
            }

            // ② 试卷：逐题记录矩形；渲染完成后在同一个 Ui 里消费 pending。
            //    必须同一个 CentralPanel：一个 pass 只能有一个 CentralPanel。
            let mut scroll_offset = egui::Vec2::ZERO;
            let mut sheet_changed = false;
            let mut paper_notice: Option<String> = None;
            // 页内「交卷」按钮会冻结答题卡（#3）：冻结要把切屏次数写进卡，
            // 冻结后要写提交账本（#4）。两个都用"本次是否发生了冻结跳变"判断。
            let focus_count = self.focus_audit.count_for_freeze();
            let mut frozen_now = false;
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(sheet) = self.sheet.as_mut() {
                    // 已交卷的卡即便还没到结束时间也不能改——界面要看起来也不可改，
                    // 否则监考会以为"点了没反应"是程序坏了。
                    let editable = !self.expired && !sheet.submitted;
                    let was_submitted = sheet.submitted;
                    let (off, ch, notice) = render_paper(
                        ui,
                        unlocked,
                        &mut self.nav,
                        now,
                        sheet,
                        editable,
                        &mut self.confirm_submit_at,
                        now_instant,
                        now_or_wall_clock(now),
                        focus_count,
                    );
                    scroll_offset = off;
                    if !was_submitted && sheet.submitted {
                        frozen_now = true;
                    }
                    if ch {
                        sheet_changed = true;
                    }
                    if notice.is_some() {
                        paper_notice = notice;
                    }
                }
            });
            if frozen_now {
                self.ledger_pending = true;
            }

            if sheet_changed {
                // 改动只标记脏；真正写盘由 update() 里的 400ms 防抖统一处理
                self.sheet_dirty = true;
                self.last_edit = Instant::now();
                // 任何编辑都取消交卷确认：误点一次后继续答题，不该「一碰就交卷」。
                self.confirm_submit_at = None;
            }
            if let Some(msg) = paper_notice {
                self.save_error = Some(msg);
            }
            // 滚动/跳转同样取消确认：学生已经在看别的题了。
            if (scroll_offset.y - self.last_scroll_y).abs() > 0.5 {
                self.last_scroll_y = scroll_offset.y;
                self.confirm_submit_at = None;
            }

            // 诊断：EES_DEBUG_NAV=<文件> 时输出题号卡与题目矩形，
            // 便于验证"跳转目标是否被正确记录"（截屏在 DPI 下不可靠）。
            if let Some(path) = diag_path("EES_DEBUG_NAV") {
                self.nav.dump_debug(&sections, scroll_offset, &path);
            }
        }

        self.maybe_save_sheet();
        if self.sheet_dirty {
            // 防抖期间也要有重绘，否则学生停手后没人触发保存
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        // 闭包结束后再切状态。
        if let Some((raw, pin)) = submit {
            match parse_student_input(&raw) {
                Ok(sid) => self.start_unlock(sid, pin),
                Err(message) => {
                    self.stage = Stage::Idle {
                        input: raw,
                        pin,
                        error: Some(message),
                    };
                    self.focus_pending = true;
                }
            }
        }
    }
}

/// 登录提交守卫（P3，纯函数便于单测）。
///
/// 欢迎弹窗打开时，Enter/Esc 由弹窗消费（关弹窗），**同一帧不能同时发起登录**。
/// 判据必须是"本帧开始前弹窗是否开着"，不是 `welcome.show()` 之后的 `is_open()`：
/// show 会在同一帧把弹窗关掉，旧守卫因此恒为真（防穿透实际无效）。
fn should_submit_login(clicked: bool, enter: bool, welcome_was_open: bool) -> bool {
    (clicked || enter) && !welcome_was_open
}

/// 登录学号输入 → 学号（或**可行动**的错误文案）。
///
/// 旧实现把空输入、超长数字、非数字全报成「学号必须是纯数字」，学生不知道
/// 到底哪一步错了（P3）。空输入提示「请输入」，全角数字提示切输入法，
/// 位数超 u64 提示位数——每种情况都要能照着改。
fn parse_student_input(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入学号".to_string());
    }
    if trimmed.chars().any(|c| ('０'..='９').contains(&c)) {
        return Err("学号必须是半角数字（当前含全角数字，请切换输入法后重输）".to_string());
    }
    if !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err("学号必须是纯数字（不要包含空格、字母或符号）".to_string());
    }
    if trimmed.len() > 19 {
        return Err(format!(
            "学号位数不对（最多 19 位数字，当前 {} 位）",
            trimmed.len()
        ));
    }
    match trimmed.parse::<u64>() {
        Ok(0) => Err("学号必须是正整数".to_string()),
        Ok(id) => Ok(id),
        // 19 位以内仍溢出只可能是超出 u64 上限（10^19 附近），提示可行动信息。
        Err(_) => Err("学号超出可表示范围，请核对学号".to_string()),
    }
}

/// 渲染试卷。
/// 试卷底部留白下限（pt）；实际使用当前窗口高度，避免高窗口末题不能贴顶。
const BOTTOM_PAD_MIN: f32 = 320.0;

/// 把秒数格式化成"X 小时 Y 分 Z 秒"。
fn format_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h} 小时 {m} 分 {s} 秒")
    } else if m > 0 {
        format!("{m} 分 {s} 秒")
    } else {
        format!("{s} 秒")
    }
}

/// 到点后的锁定页：不再渲染任何题目。
///
/// 页面下半部放一块圆角小卡片，内容与启动欢迎弹窗一致（版本/作者/许可证等）。
/// 用 `Frame` 而不是浮层：它在流式布局里，天然不会盖住上面的"已结束"信息。
///
/// 返回卡片矩形（供 debug 自检）。
#[derive(Clone, Copy)]
enum LockedMode {
    /// 到点收卷
    Expired,
    /// 学生主动交卷（提前）
    Submitted { at: u64 },
}

/// 交卷页路径区块的展示状态（纯函数，便于单测失败分支）。
///
/// `durable` = 「最后一次 durable 写盘成功」标志（见 `ExamApp::last_save_durable`）。
/// 为 false 时**不能**显示「答题卡已保存到」——那会让学生以为交上了。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SubmittedPathState {
    /// 标题（正常 = 答题卡已保存到：；失败 = 红字「答题卡未落盘，立即举手」）
    title: String,
    /// 完整路径（失败且没有路径时是 None：没有可复制/打开的东西）。
    path: Option<std::path::PathBuf>,
    /// 处置要求。
    action: String,
    /// 是否允许「复制路径 / 打开所在文件夹」。
    show_actions: bool,
    /// 是否显示「重试保存」按钮（失败时才有意义）。
    show_retry: bool,
    /// 是否用红色告警样式。
    danger: bool,
}

/// 未落盘时的红色大字告警（测试与界面共用同一份文案）。
const CARD_NOT_DURABLE_WARNING: &str = "答题卡未落盘，立即举手";
/// 已 durable 落盘、但盘上文件已不在的红色大字告警（被删/被移走/安全软件拦截）。
const CARD_FILE_MISSING_WARNING: &str = "答题卡文件不在预期位置，立即举手";
/// 重试按钮文案。
const RETRY_SAVE_LABEL: &str = "重试保存";

/// 根据「路径是否存在 + 最后一次 durable 写盘是否成功 + 盘上文件是否还在」生成路径区块状态。
///
/// `file_exists` 必须由调用方实时查盘：durable 只说明“曾经写成功过”，
/// 学生删卡/安全软件隔离/换 U 盘后文件可能已经不在，这时绝不能继续显示
/// “答题卡已保存到”并允许复制/打开（会把旧路径/旧文件当成交卷卡）。
fn submitted_path_state(
    sheet_path: Option<&Path>,
    durable: bool,
    file_exists: bool,
) -> SubmittedPathState {
    if durable {
        return match sheet_path {
            Some(path) if !file_exists => SubmittedPathState {
                title: CARD_FILE_MISSING_WARNING.to_string(),
                path: Some(path.to_path_buf()),
                action: "答题卡曾写入过，但当前找不到文件（可能被删除/移动，或被安全软件拦截）；\
                         不要上传旧文件，请立即举手，由监考处理。可点「重试保存」重新写入当前答题卡。"
                    .to_string(),
                show_actions: false,
                show_retry: true,
                danger: true,
            },
            Some(path) => SubmittedPathState {
                title: "答题卡已保存到：".to_string(),
                path: Some(path.to_path_buf()),
                // 交卡指引的**单一来源**是 branding.json（Python 管理端读同一份文件）：
                // 文案写死在 Rust 里会在下次改发布流程时漂移。
                action: common::branding().answer_submit_hint.clone(),
                show_actions: true,
                show_retry: false,
                danger: false,
            },
            // durable 为 true 但拿不到路径：说明路径信息丢了，仍然不能让学生放心。
            None => SubmittedPathState {
                title: CARD_NOT_DURABLE_WARNING.to_string(),
                path: None,
                action: "找不到答题卡落盘路径，本次作答没有落盘；请立即举手，由监考现场处理。"
                    .to_string(),
                show_actions: false,
                // 没有可写目录时 `save_sheet_now` 会直接返回：重试按钮是死的（C-P3-3），
                // 不给按钮，改为文字说明「重试保存不可用」。
                show_retry: false,
                danger: true,
            },
        };
    }
    SubmittedPathState {
        title: CARD_NOT_DURABLE_WARNING.to_string(),
        path: sheet_path.map(Path::to_path_buf),
        action: "答题卡没有成功写入磁盘，交卷可能没有完成：请立即举手，并点「重试保存」。"
            .to_string(),
        // 未落盘时禁用复制/打开：路径只是「打算写到这里」，复制出去会误导监考。
        show_actions: false,
        // 没有路径 = 没有可写目录：重试保存不会生效（死按钮），改由渲染处给原因（C-P3-3）。
        show_retry: sheet_path.is_some(),
        danger: true,
    }
}

/// 冻结后的切屏次数提示（纯函数：0 次不显示，避免"本场切屏 0 次"多余占位）。
fn frozen_switch_notice(count: u32) -> Option<String> {
    (count > 0).then(|| format!("本场切屏 {count} 次（已冻结）"))
}

/// 「复制路径」成功后的反馈文案（P3-10：点了必须有反馈）。
const COPY_PATH_OK: &str = "✓ 已复制路径（可粘贴到提交页）";
/// 启动诊断告警的确认按钮（学生点掉后才清空，见 `startup_notice` 字段注释）。
const STARTUP_NOTICE_ACK: &str = "知道了";

/// 读答题卡文件的重试总次数（首次 + 2 次重试，P1）。
///
/// 杀软扫描/共享目录抖动的瞬时占用通常在 100ms 内消失；只试一次就判"损坏"会
/// 触发改名备份 + 新建空卡，把好卡变成空卷。抽成常量便于单测守住"至少 3 次"。
const READ_ATTEMPTS: usize = 3;

/// 读答题卡文件；瞬时失败重试 1–2 次（C-P3-1）。
///
/// 杀软扫描、网络共享目录抖动、U 盘短暂占用都会让一次 `std::fs::read` 失败。
/// 旧实现直接把它当「损坏」→ 改名备份 + 新建空卡，学生当场看到的是空卷
/// （数据虽在 `.bak`，但考场里没人会去找）。
fn read_file_with_retry(path: &Path) -> std::io::Result<Vec<u8>> {
    read_with_retry(READ_ATTEMPTS, || std::fs::read(path))
}

/// 重试框架：读取动作由调用方注入，便于单测「第 2 次成功」「3 次全失败」。
///
/// 单独抽出来是因为真实文件系统没法稳定制造"第一次失败、第二次成功"，
/// 而这条保护最容易写成"永远只试一次"却测不出来。
fn read_with_retry<F>(attempts: usize, mut read: F) -> std::io::Result<Vec<u8>>
where
    F: FnMut() -> std::io::Result<Vec<u8>>,
{
    let attempts = attempts.max(1);
    let mut last: Option<std::io::Error> = None;
    for attempt in 0..attempts {
        match read() {
            Ok(bytes) => return Ok(bytes),
            Err(e) => {
                last = Some(e);
                if attempt + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("未知读取错误")))
}

/// 自动定位的一次性标记文件：与答题卡同目录，`.<答题卡文件名>.revealed`（C-P3-6）。
fn reveal_marker_path(sheet_path: &Path) -> std::path::PathBuf {
    let name = sheet_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "answers.eea".to_string());
    let marker = format!(".{name}.revealed");
    match sheet_path.parent() {
        Some(dir) => dir.join(marker),
        None => std::path::PathBuf::from(marker),
    }
}

/// 这张卡是否已经自动定位过（重启后不再重复弹窗/覆盖剪贴板）。
fn reveal_marker_exists(sheet_path: &Path) -> bool {
    reveal_marker_path(sheet_path).is_file()
}

/// 记录「这张卡已自动定位过」。写失败不影响作答，只是下次启动会再定位一次。
fn remember_reveal_marker(sheet_path: &Path) {
    let path = reveal_marker_path(sheet_path);
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, b"revealed-v1");
}

/// 启动诊断告警面板（独立于 `save_error`，学生点「知道了」才清）。
///
/// 返回 `true` = 本帧点了「知道了」，调用方应清空字段。
fn render_startup_notice(ui: &mut egui::Ui, notice: &str) -> bool {
    let mut ack = false;
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(255, 248, 225))
        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    egui::Color32::from_rgb(160, 100, 20),
                    egui::RichText::new(notice).size(13.0),
                );
                if ui.button(STARTUP_NOTICE_ACK).clicked() {
                    ack = true;
                }
            });
        });
    ack
}

/// 找不到可写答题卡目录时的**常驻**横幅文案（P2）。
const SHEET_DIR_MISSING_BANNER: &str = "⚠ 本次作答不会落盘：找不到可写的答题卡目录。\
     请立即举手联系监考；在解决之前不要关闭窗口（关闭后答案会丢失）。";

/// 常驻「不会落盘」红色横幅（P2）。
///
/// 与 [`render_startup_notice`] 的区别：这里**没有「知道了」按钮**——"答案不落盘"
/// 是整场考试都必须可见的状态，不是一次性通知。旧实现放进可点掉的 `startup_notice`，
/// 学生点「知道了」后整场再没有任何标识（交卷/到点页才再次提示，往往已经来不及）。
fn render_sheet_dir_missing_banner(ui: &mut egui::Ui) {
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(255, 228, 228))
        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
        .show(ui, |ui| {
            ui.add(egui::Label::new(
                egui::RichText::new(SHEET_DIR_MISSING_BANNER)
                    .size(14.0)
                    .strong()
                    .color(egui::Color32::from_rgb(200, 40, 40)),
            ));
        });
}

/// 考试进行中关窗是否需要二次确认（U-P2-4，纯函数便于单测）。
///
/// 只有「试卷阶段 + 未到结束时间 + 未交卷」才拦：已交卷/到点收卷后关窗不影响考试，
/// 拦下来只会让学生无法离开。
fn should_confirm_close(stage_is_paper: bool, expired: bool, submitted: bool) -> bool {
    stage_is_paper && !expired && !submitted
}

/// 一帧关窗请求该做什么（U-P2-4 的帧状态机，纯函数便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseFrame {
    /// 本帧没有关窗请求：什么都不做。
    None,
    /// 考试进行中：取消本次关闭并弹确认框。
    AskToConfirm,
    /// 放行：**不发** `CancelClose`，让 eframe 把窗口关掉。
    AllowClose,
}

/// 关窗确认的状态机。
///
/// ## 为什么需要 `allowed` 闩锁（v1.13.5 修复真实缺陷）
///
/// 学生点「退出考试」后我们发送 `ViewportCommand::Close`；egui/eframe 会把它变成
/// **下一帧**的 `ViewportEvent::Close`（`egui-winit/src/lib.rs` 的
/// `ViewportCommand::Close => info.events.push(ViewportEvent::Close)`，且 eframe 每帧把
/// `viewport.info` 原样塞进下一帧 `RawInput`）。于是下一帧 `close_requested()` 又为真。
///
/// 旧实现只看 `close_requested()`、没有"已经确认过"的状态，于是又发 `CancelClose`
/// 把这次关闭取消掉 → 确认框重新出现 → 学生**无论点多少次「退出考试」都退不出去**
/// （真实用户报障："弹窗里的确认退出按钮点击无效"）。
///
/// `allowed` 一旦置位就放行：自己发出的 Close 不会再被自己取消。
///
/// ## 为什么还要 `exit_failure`（P1）
///
/// 「退出考试」承诺"本次作答会保存到答题卡"，但磁盘满/目录只读/U 盘拔出时
/// 保存会失败。旧实现仍无条件关窗：学生以为交上了，实际丢掉最近一段作答。
/// 现在保存失败不关窗，确认框转入失败态（显示原因 + 「重试保存」/「仍然退出」），
/// 失败原因放在这里由渲染层显示——`save_error` 红条在面板层，会被确认框遮罩盖住。
///
/// ## 为什么 `allowed` 需要复位（P3）
///
/// 正常情况下放行后窗口立刻关闭；但平台/eframe 异常时可能没关成。旧实现
/// `allowed=true` 永不复位，之后学生再按 Alt+F4 就不再确认（直接退出、丢作答）。
/// 放行后连续若干帧都**没有**关闭请求，说明窗口没关，复位闩锁重新要求确认。
#[derive(Debug, Default)]
struct CloseGuard {
    /// 学生已确认退出：后续任何关闭请求都直接放行。
    allowed: bool,
    /// 确认框正在显示。
    asking: bool,
    /// 已确认退出但保存失败的原因；`Some` 时确认框渲染失败态（P1）。
    exit_failure: Option<String>,
    /// 放行后连续没有关闭请求的帧数（用于复位闩锁，P3）。
    allow_frames: u8,
}

/// 放行后多少帧都没有关闭请求，就认为"窗口没关成"，复位闩锁重新要求确认。
///
/// 取 3 帧：eframe 把 `ViewportCommand::Close` 变成下一帧的 `ViewportEvent::Close`
/// 只需 1 帧，留 2 帧余量避免把正常关闭误判成"没关成"。
const CLOSE_ALLOW_GRACE_FRAMES: u8 = 3;

impl CloseGuard {
    /// 处理一帧的关窗请求。`need_confirm` = 当前是否属于"考试进行中"。
    fn on_frame(&mut self, close_requested: bool, need_confirm: bool) -> CloseFrame {
        // 弹窗期间学生交卷/到点：确认框必须自动收起，不能留一个骗人的对话框。
        if self.asking && !need_confirm {
            self.asking = false;
            self.exit_failure = None;
        }
        if !close_requested {
            // 放行之后窗口却没关（平台/eframe 异常）：复位闩锁，否则之后
            // Alt+F4 会直接退出、不再要求确认（P3）。
            if self.allowed {
                self.allow_frames = self.allow_frames.saturating_add(1);
                if self.allow_frames >= CLOSE_ALLOW_GRACE_FRAMES {
                    self.allowed = false;
                    self.allow_frames = 0;
                }
            }
            return CloseFrame::None;
        }
        // 已确认退出（或本来就不需要确认）→ 放行，不再取消。
        if self.allowed || !need_confirm {
            self.allow_frames = 0;
            return CloseFrame::AllowClose;
        }
        self.asking = true;
        CloseFrame::AskToConfirm
    }

    /// 学生点了「退出考试」（或「仍然退出（可能丢失）」）。
    fn confirm_exit(&mut self) {
        self.allowed = true;
        self.asking = false;
        self.exit_failure = None;
        self.allow_frames = 0;
    }

    /// 学生点了「继续考试」/ 按了 Esc。
    fn cancel(&mut self) {
        self.asking = false;
        self.exit_failure = None;
    }

    /// 学生点了「退出考试」但保存失败：留在本页，确认框转入失败态（P1）。
    fn block_exit(&mut self, reason: String) {
        self.asking = true;
        self.exit_failure = Some(reason);
    }

    /// 确认框里按 Esc = 继续考试（退出是危险动作，不绑回车，但必须有键盘退路）。
    fn cancel_on_escape(&mut self, ctx: &egui::Context) -> bool {
        if self.asking && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.asking = false;
            self.exit_failure = None;
            return true;
        }
        false
    }
}

/// 点「退出考试」后的判定（P1，纯函数便于单测）：`Ok(())` = 可以关窗；
/// `Err(原因)` = 不关窗，确认框显示原因并给出「重试保存 / 仍然退出」。
///
/// 判据必须是**保存结果**，而不是"尝试过保存"：
/// - 没有答题卡路径（无可写目录）：答案只在内存里，关窗就是丢；
/// - `sheet_dirty` 仍为 true：防抖窗口内的作答还没落盘；
/// - `save_error` 非空：写盘明确失败（磁盘满/只读/U 盘拔出）。
fn exit_after_save_decision(
    sheet_path_present: bool,
    dirty: bool,
    save_error: Option<&str>,
) -> Result<(), String> {
    if sheet_path_present && !dirty && save_error.is_none() {
        return Ok(());
    }
    Err(save_error.map(str::to_string).unwrap_or_else(|| {
        if sheet_path_present {
            "最近一次作答还没有写入答题卡（写入被占用或中断）。".to_string()
        } else {
            "找不到可写的答题卡目录：本次作答没有落盘。".to_string()
        }
    }))
}

/// 关窗确认框的标题与正文（测试与界面共用同一份文案，避免只测纯函数、界面漏接）。
const CLOSE_CONFIRM_TITLE: &str = "确认退出考试？";
const CLOSE_CONFIRM_BODY: &str = "退出前会先保存本次作答到答题卡；保存成功才会关闭窗口。考试时间不会暂停，\
                                 重新打开需要再输入学号（剩余时间照常计算）。";

/// 保存失败后「仍然退出」按钮的文案：必须把后果写出来。
const EXIT_ANYWAY_LABEL: &str = "仍然退出（可能丢失）";

/// 关窗确认框返回的学生选择（P1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseConfirmChoice {
    /// 继续考试（留在本页）。
    Continue,
    /// 正常退出：先保存，成功才关窗。
    Exit,
    /// 上次保存失败后点「重试保存」：再保存一次，成功才关窗。
    RetrySave,
    /// 学生明确接受丢失：不再保存，直接关窗。
    ExitAnyway,
}

/// 关窗二次确认框。返回 `None` = 还在选。
///
/// 先铺一层全屏遮罩：确认期间必须把弹窗背后的点击吸掉，否则学生可能点到「交卷」
/// 之类的按钮（旧实现没有遮罩，弹窗只是"浮在上面"）。
///
/// `blocked` 非空 = 上一次「退出考试」保存失败，确认框切换为失败态：
/// 显示失败原因 + 「重试保存」/「仍然退出（可能丢失）」/「继续考试」。
/// 失败原因必须显示在这里——顶部 `save_error` 红条在面板层，会被本遮罩盖住。
fn render_close_confirm(ctx: &egui::Context, blocked: Option<&str>) -> Option<CloseConfirmChoice> {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new("close_confirm_scrim"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, _resp) =
                ui.allocate_exact_size(screen.size(), egui::Sense::click_and_drag());
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(140));
        });

    let mut result = None;
    egui::Window::new(CLOSE_CONFIRM_TITLE)
        .collapsible(false)
        .resizable(false)
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| match blocked {
            None => {
                ui.label(CLOSE_CONFIRM_BODY);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("继续考试").clicked() {
                        result = Some(CloseConfirmChoice::Continue);
                    }
                    if ui
                        .button(
                            egui::RichText::new("退出考试")
                                .color(egui::Color32::from_rgb(200, 60, 60)),
                        )
                        .clicked()
                    {
                        result = Some(CloseConfirmChoice::Exit);
                    }
                });
            }
            Some(reason) => {
                ui.colored_label(
                    egui::Color32::from_rgb(200, 60, 60),
                    egui::RichText::new("保存失败：现在退出会丢失最近一段作答。").strong(),
                );
                ui.add_space(4.0);
                ui.add(egui::Label::new(egui::RichText::new(reason).monospace().size(12.0)).wrap());
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("继续考试").clicked() {
                        result = Some(CloseConfirmChoice::Continue);
                    }
                    if ui.button(RETRY_SAVE_LABEL).clicked() {
                        result = Some(CloseConfirmChoice::RetrySave);
                    }
                    if ui
                        .button(
                            egui::RichText::new(EXIT_ANYWAY_LABEL)
                                .color(egui::Color32::from_rgb(200, 60, 60)),
                        )
                        .clicked()
                    {
                        result = Some(CloseConfirmChoice::ExitAnyway);
                    }
                });
            }
        });
    result
}

/// 进入「已交卷 / 到点收卷」页后，自动定位答题卡要做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoRevealDecision {
    /// 条件还没满足：什么都不做（不能每帧置位/弹窗）。
    Wait,
    /// 已冻结且 durable 落盘，但盘上没有这个文件：红字告警找监考。
    MissingFile,
    /// 已冻结、已落盘、文件在盘上：复制完整路径并在资源管理器里选中（只一次）。
    Reveal,
}

/// 纯函数：决定进入锁定页时是否自动复制路径 / 打开答题卡文件夹。
///
/// 门禁顺序很重要：
/// - **未冻结**（例如超限拒绝冻结的到点页）不能自动复制/弹窗：C-P3-3 起这类页面
///   会显示「答题卡位置（供监考处理）」路径，但那只是给人看的现场信息，不是交卷结果；
///   自动复制/弹资源管理器会让学生误以为"已经交上了"；
/// - **未 durable 落盘**不能动作：路径只是"打算写到这里"，复制出去会误导监考；
///   等学生点「重试保存」成功后的下一帧再自然触发；
/// - **平台不支持**（macOS 等）直接 Wait：自动定位只是加分项，把"不支持"当错误弹出来
///   只会让学生以为交卷失败；
/// - `revealed` 保证只做一次：每帧都新开资源管理器会拖慢考场机器、吓到学生。
fn auto_reveal_decision(
    revealed: bool,
    frozen: bool,
    durable: bool,
    has_path: bool,
    file_exists: bool,
    supported: bool,
) -> AutoRevealDecision {
    if revealed || !frozen || !durable || !has_path {
        return AutoRevealDecision::Wait;
    }
    if !supported {
        return AutoRevealDecision::Wait;
    }
    if !file_exists {
        return AutoRevealDecision::MissingFile;
    }
    AutoRevealDecision::Reveal
}

/// 把决策落到一次性闸门上：返回 `true` 表示本帧应当执行副作用。
///
/// 单独抽出来是为了能测“第一次 Reveal、第二次必须不动作”——原来的测试只调
/// `auto_reveal_decision`，把调用点或 `post_submit_revealed = true` 删掉仍然全绿。
fn mark_auto_reveal_decision(revealed: &mut bool, decision: AutoRevealDecision) -> bool {
    match decision {
        AutoRevealDecision::Wait => false,
        AutoRevealDecision::Reveal | AutoRevealDecision::MissingFile => {
            if *revealed {
                return false;
            }
            *revealed = true;
            true
        }
    }
}

/// 当前平台是否支持自动定位答题卡（与 `reveal_in_file_manager` 的实现范围一致）。
fn auto_reveal_supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "linux"))
}

/// 「打开所在文件夹」后台请求的超时：超过它允许重新发起（C-P3-5）。
const REVEAL_TIMEOUT: Duration = Duration::from_secs(5);

/// 当前是否可以发起「打开所在文件夹」请求（纯函数便于单测）。
///
/// 没有在途请求 → 可以；有在途请求但已超过 `REVEAL_TIMEOUT` → 可以（用于决定
/// 提示文案：此时 `poll_reveal` 下一帧会把它置为「已放弃」终态，不再重发）。
/// 否则不可以（给出「正在打开」反馈，不能静默吞点击）。
fn reveal_request_allowed(busy: bool, waited: Option<Duration>) -> bool {
    if !busy {
        return true;
    }
    waited.is_some_and(|d| d >= REVEAL_TIMEOUT)
}

/// 在途等待的下一步动作（P2，纯函数便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RevealWait {
    /// 继续每 100ms 轮询（等后台线程完成）。
    Poll,
    /// 超时：进入「已放弃」终态，停止高频重绘、不再自动重试。
    Abandon,
}

/// 在途超过 [`REVEAL_TIMEOUT`] 就放弃（Shell/资源管理器卡死时不能永远 10Hz 重绘）。
fn reveal_wait_action(waited: Option<Duration>) -> RevealWait {
    match waited {
        Some(d) if d >= REVEAL_TIMEOUT => RevealWait::Abandon,
        _ => RevealWait::Poll,
    }
}

/// 回收已结束的后台线程句柄（P2；纯函数便于单测）。
///
/// 只在 `is_finished()` 为真时 join：对仍在运行的线程 join 会把渲染线程卡死。
fn reap_finished_thread(handle: &mut Option<std::thread::JoinHandle<()>>) {
    if handle.as_ref().is_some_and(|h| h.is_finished())
        && let Some(handle) = handle.take()
    {
        let _ = handle.join();
    }
}

/// 锁定页的答题卡路径区块：大字标题 + 等宽可换行完整路径 + 操作按钮。
///
/// - durable 写盘成功：正常显示路径，「复制路径 / 打开所在文件夹」可用；
/// - 写盘失败 / 没有路径：红字「答题卡未落盘，立即举手」+「重试保存」，
///   **禁用**复制/打开（路径只是打算写的位置，复制出去会误导监考）。
///
/// 返回是否点了「重试保存」（调用方复用 `save_sheet_now` 重新写盘）。
///
/// `folder_error` 由调用方持有：打开文件夹失败只把文字提示留在页面上，不 panic，
/// 也不能让提示只活一帧（下一帧就没了的提示等于没提示）。
///
/// `reveal_requested` 是**出参**：只有「打开所在文件夹」按钮被点击时写入路径，
/// 由调用方在渲染结束后启动后台线程（Shell API 不能阻塞渲染线程）。
///
/// `copy_notice` 是「复制路径」成功后的反馈（P3-10）：点了必须有可见反馈，
/// 否则学生无法确认剪贴板里是路径而不是旧内容。
fn render_submitted_path_block(
    ui: &mut egui::Ui,
    sheet_path: Option<&Path>,
    durable: bool,
    folder_error: &mut Option<String>,
    reveal_requested: &mut Option<std::path::PathBuf>,
    copy_notice: &mut Option<String>,
) -> bool {
    // durable 只代表“曾经写成功过”；是否还在盘上必须实时查（学生删卡/被杀软隔离/U 盘拔掉）。
    let file_exists = sheet_path.is_some_and(|path| path.is_file());
    let state = submitted_path_state(sheet_path, durable, file_exists);
    let mut retry = false;
    let frame = egui::Frame::none()
        .rounding(egui::Rounding::same(10.0))
        .inner_margin(egui::Margin::same(16.0))
        .fill(ui.visuals().extreme_bg_color)
        .stroke(egui::Stroke::new(
            2.0_f32,
            if state.danger {
                egui::Color32::from_rgb(220, 40, 40)
            } else {
                egui::Color32::from_rgb(200, 150, 40)
            },
        ));
    frame.show(ui, |ui| {
        ui.set_max_width(760.0);
        // 大字标题 + 完整路径（等宽、自动换行，长路径不能撑出横向滚动条）。
        if state.danger {
            ui.colored_label(
                egui::Color32::from_rgb(220, 40, 40),
                egui::RichText::new(&state.title).size(24.0).strong(),
            );
        } else {
            ui.label(egui::RichText::new(&state.title).size(24.0).strong());
        }
        if let Some(path) = &state.path {
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(path.display().to_string())
                        .monospace()
                        .size(16.0),
                )
                .wrap(),
            );
        }
        ui.add_space(10.0);
        ui.label(
            egui::RichText::new(&state.action)
                .size(16.0)
                .strong()
                .color(if state.danger {
                    egui::Color32::from_rgb(220, 40, 40)
                } else {
                    egui::Color32::from_rgb(200, 90, 40)
                }),
        );
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            // 失败时按钮**置灰**而不是隐藏：学生/监考能看出「这里本来能复制/打开」。
            if ui
                .add_enabled(state.show_actions, egui::Button::new("复制路径"))
                .clicked()
                && let Some(path) = &state.path
                && state.show_actions
            {
                ui.ctx().copy_text(path.display().to_string());
                *folder_error = None;
                *copy_notice = Some(COPY_PATH_OK.to_string());
            }
            if ui
                .add_enabled(state.show_actions, egui::Button::new("打开所在文件夹"))
                .clicked()
                && let Some(path) = &state.path
                && state.show_actions
            {
                // 不在渲染里调 Shell：只记请求，调用方在帧末起后台线程。
                *reveal_requested = Some(path.clone());
                *copy_notice = None;
            }
            if state.show_retry && ui.button(RETRY_SAVE_LABEL).clicked() {
                retry = true;
            }
        });
        if state.path.is_none() {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "（没有可写目录：重试保存不可用；请立即举手，由监考现场处理。）",
                )
                .color(egui::Color32::from_rgb(200, 60, 60)),
            );
        }
        if let Some(notice) = copy_notice.as_deref() {
            ui.add_space(6.0);
            ui.colored_label(egui::Color32::from_rgb(60, 160, 90), notice);
        }
        if let Some(err) = folder_error.as_deref() {
            ui.add_space(6.0);
            ui.colored_label(egui::Color32::from_rgb(200, 60, 60), err);
        }
    });
    retry
}

/// 「打开所在文件夹」要执行的程序与参数（纯函数，便于单测）。
///
/// Windows 用 `explorer /select,<文件>`（打开文件夹并选中答题卡）；
/// Linux 没有通用的"选中文件"参数，退化为 `xdg-open <目录>`。
///
/// Windows 生产路径走 Shell API（见 `shell_reveal` / `reveal_blocking`），这里仅单测保留。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn reveal_invocation(path: &Path) -> (&'static str, String) {
    #[cfg(target_os = "windows")]
    {
        ("explorer.exe", format!("/select,{}", path.display()))
    }
    #[cfg(target_os = "linux")]
    {
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(path);
        ("xdg-open", dir.display().to_string())
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        ("", path.display().to_string())
    }
}

/// 把答题卡完整路径脱敏成“父目录 + 不含学号的文件名”，供排障日志使用。
///
/// 日志是同一 Windows 账户下所有学生共用的一份 append-only 文件；文件名里带学号，
/// 原样写进去会让后一个学生读到前一个学生的学号/路径。保留父目录与指纹段足够定位问题。
fn redact_answer_sheet_path(path: &Path) -> String {
    let parent = path
        .parent()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("<非 UTF-8 文件名>");
    let redacted = match name.strip_prefix("answers-") {
        Some(rest) => match rest.split_once('-') {
            Some((_student_id, tail)) => format!("answers-<学号已脱敏>-{tail}"),
            None => name.to_string(),
        },
        None => name.to_string(),
    };
    if parent.is_empty() {
        redacted
    } else {
        format!("{parent}{}{redacted}", std::path::MAIN_SEPARATOR)
    }
}

/// 拼接一行排障日志（纯函数，便于单测“学号脱敏真的被使用”）。
fn reveal_log_line(path: &Path, reason: &str) -> String {
    format!(
        "[{}] {}\t{reason}\n",
        common::timegate::format_unix_local_zoned(now_or_wall_clock(None)),
        redact_answer_sheet_path(path)
    )
}

/// 把「打开文件夹失败」的原因追加写进临时日志（考场排障用；写不进去就算了）。
///
/// - 时间戳用**本地可读时间**（`format_unix_local_zoned`）：考场排障时对不上时区的
///   时间戳没法用；
/// - 文件路径经 [`redact_answer_sheet_path`] 脱敏学号：同一账户下多个学生共用 TEMP；
/// - 超过 64 KiB 不再追加：这是 append-only 文件，长期累积只会白占学生机的磁盘。
fn write_reveal_log(path: &Path, reason: &str) {
    use std::io::Write as _;

    /// 日志大小上限：超过就不再写（没人会去读一个无限长的排障日志）。
    const MAX_LOG_BYTES: u64 = 64 * 1024;
    let line = reveal_log_line(path, reason);
    let dir = std::env::var_os("TEMP")
        .or_else(|| std::env::var_os("TMP"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let log_path = dir.join("exam-client-reveal.log");
    if std::fs::metadata(&log_path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// `EES_DEBUG_REVEAL=<文件>`：把自动定位的尝试/结果/耗时追加进诊断文件。
///
/// 只存在于 debug 构建（`#[cfg(debug_assertions)]`）：这是排障钩子，
/// 不能在发给学生的发布版里生效。
#[cfg(debug_assertions)]
fn diag_reveal(path: &Path, result: &Result<(), String>, elapsed: Duration) {
    let Some(out) = diag_path("EES_DEBUG_REVEAL") else {
        return;
    };
    use std::io::Write as _;
    // 失败的文案里已经带了 Shell 的 HRESULT（见 `shell_reveal`），这里原样记录。
    let status = match result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("failed: {e}"),
    };
    let line = format!(
        "[{}] reveal {}\t{} ms\t{status}\n",
        common::timegate::format_unix_local_zoned(now_or_wall_clock(None)),
        path.display(),
        elapsed.as_millis()
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// 用 Shell API 在资源管理器里选中文件——**不新建 explorer 进程**。
///
/// 现场教训：`explorer.exe /select,<file>` 在部分考场机器上会让新起的
/// explorer 进程以 `0xc0000142` 初始化失败，学生看到「explorer.exe - 应用程序错误」。
/// `SHOpenFolderAndSelectItems` 复用已在运行的资源管理器，不会触发该问题。
#[cfg(target_os = "windows")]
fn shell_reveal(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};

    // 只有原生路径里真的含 `/` 时才需要反斜杠候选：`SHParseDisplayName` 对正斜杠
    // 可能返回 E_INVALIDARG，但 Windows 原生分隔符本来就是 `\`——无脑再试一遍
    // 反斜杠版本只会让错误信息里出现两条一模一样的 HRESULT。
    let native = path.to_string_lossy();
    let mut candidates = vec![path.as_os_str().to_os_string()];
    if native.contains('/') {
        candidates.push(std::ffi::OsString::from(native.replace('/', "\\")));
    }
    // 保留**全部**候选的失败原因：第一次失败的 HRESULT 不能被第二次覆盖，
    // 否则排障时无法判断到底是解析失败还是打开失败。
    let mut failures: Vec<String> = Vec::new();
    for (idx, candidate) in candidates.iter().enumerate() {
        let mut wide: Vec<u16> = candidate.encode_wide().collect();
        wide.push(0);
        let mut pidl = std::ptr::null_mut();
        // SAFETY: `wide` 以 NUL 结尾且在本函数内一直存活；pidl 由系统分配。
        let hr = unsafe {
            SHParseDisplayName(
                wide.as_ptr(),
                std::ptr::null_mut(),
                &mut pidl,
                0,
                std::ptr::null_mut(),
            )
        };
        if hr < 0 || pidl.is_null() {
            failures.push(format!("候选{} 0x{:08X}", idx + 1, hr as u32));
            continue;
        }
        // SAFETY: pidl 非空且由 SHParseDisplayName 分配，用完用 CoTaskMemFree 释放。
        let opened = unsafe { SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0) };
        unsafe { CoTaskMemFree(pidl.cast()) };
        if opened >= 0 {
            return Ok(());
        }
        failures.push(format!("候选{} 0x{:08X}", idx + 1, opened as u32));
    }
    Err(format!("资源管理器定位失败（{}）", failures.join("；")))
}

/// 兜底：让资源管理器打开答题卡所在目录（同样不新建 explorer 进程）。
#[cfg(target_os = "windows")]
fn open_folder_via_shell(folder: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let mut dir: Vec<u16> = folder.as_os_str().encode_wide().collect();
    dir.push(0);
    // SAFETY: 两个字符串都以 NUL 结尾，且在本函数内一直存活。
    let ret = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            dir.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = ret as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!("资源管理器没有响应（{code}）"))
    }
}

/// 后台线程入口：显式初始化 COM 后调用同步定位实现。
///
/// 为什么必须独立线程 + `CoInitializeEx`：`SHParseDisplayName` /
/// `SHOpenFolderAndSelectItems` 走 shell 命名空间，在未初始化的线程上可能失败或卡住；
/// 直接放在 egui 渲染线程上调用，一旦资源管理器不响应就会把整个界面冻住。
fn reveal_blocking(path: std::path::PathBuf) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };
        // SAFETY: 本线程只初始化一次；`hr >= 0` 才配对 CoUninitialize。
        // 初始化失败（如 RPC_E_CHANGED_MODE）不立即返回：Shell API 多数情况下仍可用，
        // 只有定位也失败时才把 COM 的 HRESULT 一并告诉排障的人。
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        let result = reveal_in_file_manager(&path);
        if hr >= 0 {
            // SAFETY: 与上面的 CoInitializeEx 成功配对。
            unsafe { CoUninitialize() };
        }
        if hr < 0 {
            result.map_err(|e| format!("{e}；COM 初始化失败 0x{:08X}", hr as u32))
        } else {
            result
        }
    }
    #[cfg(target_os = "linux")]
    {
        reveal_in_file_manager(&path)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        // 未实现自动定位的平台：给可行动文案，由按钮兜底「复制路径」。
        let _ = path;
        Err("当前平台不支持自动打开文件夹，请手动复制路径".to_string())
    }
}

/// 在文件管理器里定位答题卡。失败只返回可展示的文案，不 panic（考场里不能崩）。
fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    // 文件都不在时，Shell/`xdg-open` 仍可能成功打开父目录并返回成功——那会
    // 让学生以为“已经帮我定位到答题卡了”。这里必须先查文件，失败就明确报错。
    if !path.is_file() {
        let text = format!(
            "答题卡文件不在预期位置：{}（可能未落盘或已被移除）；请点「复制路径」查看路径并告知监考",
            path.display()
        );
        write_reveal_log(path, "reveal: file missing");
        return Err(text);
    }
    #[cfg(target_os = "windows")]
    {
        let folder = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(path);
        // 选中文件失败**不是**完全成功，但按钮语义是「打开所在文件夹」：
        // 目录能打开就算降级成功，但必须留日志，监考才知道文件没被选中。
        let mut reasons: Vec<String> = Vec::new();
        match shell_reveal(path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let reason = format!("选择文件失败：{e}");
                write_reveal_log(path, &format!("{reason}；尝试退化为打开目录"));
                reasons.push(reason);
            }
        }
        match open_folder_via_shell(folder) {
            Ok(()) => {
                write_reveal_log(
                    path,
                    &format!("{}；已退化为打开目录（文件未被选中）", reasons.join("；")),
                );
                return Ok(());
            }
            Err(e) => reasons.push(format!("打开目录失败：{e}")),
        }
        // 两级原因都要保留：只报最后一条（打开目录失败）会把「Shell 拒绝选中」
        // 这个更关键的信息吞掉。
        let text = format!(
            "自动打开文件夹没成功（{}）；路径已复制，请手动打开所在文件夹后提交",
            reasons.join("；")
        );
        write_reveal_log(path, &text);
        Err(text)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let (program, arg) = reveal_invocation(path);
        if program.is_empty() {
            return Err("当前平台不支持自动打开文件夹，请手动复制路径".to_string());
        }
        std::process::Command::new(program)
            .arg(arg)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("打开文件夹失败：{e}；请手动复制路径"))
    }
}

/// 到点后的锁定页：不再渲染任何题目。
///
/// 页面下半部放一块圆角小卡片，内容与启动欢迎弹窗一致（版本/作者/许可证等）。
/// 用 `Frame` 而不是浮层：它在流式布局里，天然不会盖住上面的"已结束"信息。
///
/// #2：已交卷 / 已结束且已冻结时，必须醒目展示答题卡的**完整路径**并给出
/// "立即交给监考"的处置要求——旧页面只写"已交卷"，学生关掉程序后根本不知道
/// 盘上的卡在哪，老师也收不到卡。
///
/// 返回卡片矩形（供 debug 自检）。
#[allow(clippy::too_many_arguments)]
fn render_locked(
    ui: &mut egui::Ui,
    // 场次与结束时间由调用方快照传入：锁定页要能调 `&mut self` 保存/自动定位，
    // 不能再持有 `&Unlocked` 的借用。
    session_id: u32,
    end: &str,
    now: Option<u64>,
    mode: LockedMode,
    review_available: bool,
    review_requested: &mut bool,
    sheet_path: Option<&Path>,
    focus_lost: u32,
    frozen: bool,
    // 最后一次 durable 写盘是否成功（决定路径区块显示「已保存到」还是红字告警）。
    durable: bool,
    folder_error: &mut Option<String>,
    // 学生点了「打开所在文件夹」时置为要定位的路径，由调用方在帧末起后台线程。
    reveal_requested: &mut Option<std::path::PathBuf>,
    // 学生点了「重试保存」时置 true，由调用方复用现有写盘函数重试。
    retry_requested: &mut bool,
    // 「复制路径」成功后的反馈（P3-10）。
    copy_notice: &mut Option<String>,
) -> egui::Rect {
    /// 卡片内容宽度的上限（不含内边距）
    const CARD_MAX_W: f32 = 380.0;

    let mut card = egui::Rect::NOTHING;

    // 窗口被拉得很矮时（或卡片比剩余空间高），用滚动兜底：
    // 宁可滚动，也不能把卡片裁掉一半——裁掉等于信息丢失。
    egui::ScrollArea::vertical().show(ui, |ui| {
        ui.add_space(36.0);
        ui.vertical_centered(|ui| {
            let (title, tip) = match mode {
                LockedMode::Expired => ("本场考试已结束", "时间到，试卷已关闭。"),
                // 离线端没有"提交到服务器"这一步：写"已提交"容易让学生以为已经交卡成功
                // （P3-2）。这里只说事实——已保存到本机，交卡按下方指引。
                LockedMode::Submitted { .. } => (
                    "已交卷",
                    "答题卡已保存到本机；请按下方指引交卡，如顶部提示保存失败请立即联系监考。",
                ),
            };
            ui.heading(title);
            ui.add_space(6.0);
            ui.label(egui::RichText::new(tip).size(13.0));
            // #2/#3：交卷或「已结束且已冻结」时，路径与冻结的切屏次数放在
            // 最醒目的位置（标题正下方），而不是埋在品牌卡片里。
            if frozen {
                ui.add_space(14.0);
                if render_submitted_path_block(
                    ui,
                    sheet_path,
                    durable,
                    folder_error,
                    reveal_requested,
                    copy_notice,
                ) {
                    *retry_requested = true;
                }
                if let Some(text) = frozen_switch_notice(focus_lost) {
                    ui.add_space(8.0);
                    ui.colored_label(
                        egui::Color32::from_rgb(190, 120, 0),
                        egui::RichText::new(text).size(16.0).strong(),
                    );
                }
            } else if let Some(path) = sheet_path {
                // C-P3-3：到点但整卡超限 → 拒绝冻结，学生/监考必须仍能看到卡在哪
                // （旧实现整页不渲染路径，只有顶部一句「需监考处理」）。
                ui.add_space(14.0);
                ui.colored_label(
                    egui::Color32::from_rgb(200, 60, 60),
                    "答题卡超过大小上限，本次未能自动交卷；请立即举手，由监考现场处理。",
                );
                ui.add_space(6.0);
                ui.label(egui::RichText::new("答题卡位置（供监考处理）：").size(13.0));
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(path.display().to_string())
                            .monospace()
                            .size(14.0),
                    )
                    .wrap(),
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("不要删除或移动这个文件。")
                        .size(13.0)
                        .color(egui::Color32::from_rgb(200, 60, 60)),
                );
            }
            ui.add_space(14.0);
            ui.label(format!("场次 #{session_id}"));
            ui.label(format!("结束时间：{end}"));
            if let LockedMode::Submitted { at } = mode {
                ui.label(format!(
                    "交卷时间：{}",
                    common::timegate::format_unix_local_zoned(at)
                ));
                if review_available {
                    ui.add_space(8.0);
                    if ui.button("回看试卷").clicked() {
                        *review_requested = true;
                    }
                }
            }
            if let Some(n) = now {
                ui.label(format!(
                    "当前网络时间：{}",
                    common::timegate::format_unix_local_zoned(n)
                ));
            }
            ui.add_space(16.0);
            // 允许回看时不能再显示「试卷已关闭，无法继续查看」——同页既有「回看试卷」
            // 按钮又说看不了，学生会以为程序坏了（P3-3）。
            let closing = if review_available {
                "试卷已关闭，但可点上方「回看试卷」只读查看。如需帮助请联系监考老师。"
            } else {
                "试卷已关闭，无法继续查看。如需帮助请联系监考老师。"
            };
            ui.label(egui::RichText::new(closing).color(egui::Color32::GRAY));
        });

        // 居中偏下：把卡片推到剩余空间的下半部。
        // 注意：这里在 ScrollArea 内部，available_height() 是"视口剩余高度"。
        // 取 25% 作为留白，卡片整体的中心大约落在窗口的 60% 高度处（偏下）。
        let left = ui.available_height();
        ui.add_space((left * 0.25).max(16.0));

        // 窗口很窄时卡片跟着缩，避免撑出横向滚动条
        let card_w = (ui.available_width() - 40.0).clamp(240.0, CARD_MAX_W);
        ui.vertical_centered(|ui| {
            let frame = egui::Frame::none()
                .rounding(egui::Rounding::same(12.0))
                .inner_margin(egui::Margin::same(14.0))
                .fill(ui.visuals().extreme_bg_color)
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    ui.visuals().widgets.noninteractive.bg_stroke.color,
                ));
            let resp = frame.show(ui, |ui| {
                ui.set_width(card_w);
                crate::welcome::brand_body(ui);
            });
            card = resp.response.rect;
        });
    });
    card
}

/// 选项切换的纯函数：单选覆盖、多选切换并排序。
fn toggle_key(current: &str, key: &str, multiple: bool) -> Option<String> {
    if !multiple {
        return Some(key.to_string());
    }
    let mut chars: Vec<char> = current.chars().collect();
    if let Some(pos) = chars.iter().position(|c| c.to_string() == key) {
        chars.remove(pos);
    } else if let Some(c) = key.chars().next() {
        chars.push(c);
    }
    chars.sort();
    let joined: String = chars.into_iter().collect();
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// 渲染一道题的作答区。返回是否有改动。
///
/// 编码规则（与 `common::answer_sheet` 一致）：
/// - 单选/判断：`Some("B")`
/// - 多选：`Some("AC")`（升序拼接）
/// - 补全/改错：JSON 数组文本
fn render_answer_inputs(
    ui: &mut egui::Ui,
    item: &common::picker::PaperItem,
    sheet: &mut common::answer_sheet::AnswerSheet,
    idx: usize,
    editable: bool,
    now_unix: u64,
) -> bool {
    use common::answer_sheet::{decode_fixes, decode_parts, encode_fixes, encode_parts};
    use common::model::QuestionBody;

    if idx >= sheet.answers.len() {
        return false;
    }
    let mut changed = false;

    match &item.body {
        QuestionBody::Options { options } => {
            let multiple = item.qtype == "multiple";
            let mut current = sheet.answers[idx].clone().unwrap_or_default();
            for opt in options {
                let on = if multiple {
                    current.contains(&opt.key)
                } else {
                    current == opt.key
                };

                // 题支可能是多行、带 ``` 代码块：按块渲染，整块可点。
                let blocks = crate::markdown::parse_cached(&opt.text);
                let accent = if on {
                    Some(crate::nav::NavState::option_fill(ui.visuals()).1)
                } else {
                    None
                };
                let bg_idx = ui.painter().add(egui::Shape::Noop);
                let inner = ui
                    .scope(|ui| {
                        ui.horizontal_top(|ui| {
                            let key_text = egui::RichText::new(format!("{}.", opt.key)).strong();
                            let key_text = match accent {
                                Some(c) => key_text.color(c),
                                None => key_text,
                            };
                            ui.label(key_text);
                            ui.vertical(|ui| {
                                render_blocks(ui, blocks.as_ref(), true);
                            });
                        });
                    })
                    .response;

                let rect = inner.rect.expand2(egui::vec2(2.0, 2.0));
                let shape = if on {
                    let (fill, bar) = crate::nav::NavState::option_fill(ui.visuals());
                    let bar_rect =
                        egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height()));
                    egui::Shape::Vec(vec![
                        egui::Shape::rect_filled(rect, 4.0, fill),
                        egui::Shape::rect_filled(bar_rect, 2.0, bar),
                    ])
                } else if inner.hovered() {
                    egui::Shape::rect_filled(rect, 4.0, ui.visuals().widgets.hovered.bg_fill)
                } else {
                    egui::Shape::rect_filled(rect, 4.0, egui::Color32::TRANSPARENT)
                };
                ui.painter().set(bg_idx, shape);

                let sense = if editable {
                    egui::Sense::click()
                } else {
                    egui::Sense::hover()
                };
                let resp = ui.interact(
                    rect,
                    ui.make_persistent_id(("option", idx, opt.key.as_str())),
                    sense,
                );
                // 键盘可用性（P2-9 / UX P3）：`Sense::click()` 的控件在 egui 里可聚焦，
                // Tab 能到达；再画一个焦点环，键盘用户才看得出当前聚焦的是哪一个选项。
                //
                // 关于 `activated_by_key`：egui 0.29 在 `context.rs` 里已经会把
                // 「有焦点 + Space/Enter」转成 `fake_primary_click`，`Response::clicked()`
                // 本身就包含它（已对照 egui 0.29.1 源码核实）。这里保留显式分支是
                // **防御性冗余**：若 egui 升级后改变该行为，键盘作答仍然可用；
                // 不要因为"看起来重复"就删掉，除非同时补一条真实键盘事件的行为测试。
                let activated_by_key = resp.has_focus()
                    && ui.input(|i| {
                        i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                    });
                if resp.has_focus() {
                    ui.painter().rect_stroke(
                        rect,
                        egui::Rounding::same(4.0),
                        egui::Stroke::new(2.0_f32, ui.visuals().selection.stroke.color),
                    );
                }
                // 读屏语义：给选项一个可播报的 label 与选中状态（需要 eframe 启用
                // accesskit 才能真正播报；本构建未启用，属已声明边界）。
                let plain_opt: String = opt.text.chars().take(80).collect();
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        editable,
                        on,
                        format!("{} {}", opt.key, plain_opt),
                    )
                });
                if (resp.clicked() || activated_by_key) && editable {
                    let value = toggle_key(&current, &opt.key, multiple);
                    if sheet.set_answer(idx, value.clone(), now_unix) {
                        changed = true;
                        current = value.unwrap_or_default();
                    }
                }
            }
        }
        QuestionBody::Template { blank_count, .. } => {
            let n = *blank_count as usize;
            let mut parts = sheet.answers[idx]
                .as_deref()
                .map(decode_parts)
                .unwrap_or_default();
            parts.resize(n, String::new());
            let before = parts.clone();
            ui.horizontal_wrapped(|ui| {
                for (k, part) in parts.iter_mut().enumerate() {
                    ui.label(format!("{}、", blank_marker(k)));
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(part)
                            .desired_width(160.0)
                            .hint_text("作答"),
                    );
                }
            });
            if parts != before {
                // 与问答题同一个上限判据：先算编码后的长度再写，超限就保留原答案。
                // 填空/改错以前没有这道守卫，可以把卡撑过 16 MiB——到点冻结后就变成
                // 「已交卷但磁盘上没有卡」，且冻结后无法删减。
                match write_answer_checked(sheet, idx, Some(encode_parts(&parts)), now_unix) {
                    Ok(true) => changed = true,
                    Ok(false) => {}
                    Err(()) => overflow_label(ui),
                }
            }
        }
        QuestionBody::Code { blank_count, .. } => {
            let n = *blank_count as usize;
            let mut fixes = sheet.answers[idx]
                .as_deref()
                .map(decode_fixes)
                .unwrap_or_default();
            fixes.resize(n, (String::new(), String::new()));
            let before = fixes.clone();
            for (k, (line, text)) in fixes.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("第 {} 处：", k + 1));
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(line)
                            .desired_width(48.0)
                            .hint_text("行号"),
                    );
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(text)
                            .desired_width(320.0)
                            .hint_text("改为"),
                    );
                });
            }
            if fixes != before {
                match write_answer_checked(sheet, idx, Some(encode_fixes(&fixes)), now_unix) {
                    Ok(true) => changed = true,
                    Ok(false) => {}
                    Err(()) => overflow_label(ui),
                }
            }
        }
        QuestionBody::Text => {
            // 问答题/代码简答题：多行文本作答（纯展示题不给输入框）。
            if item.qtype == "essay" || item.qtype == "code" {
                let is_code = item.qtype == "code";
                let mut text = sheet.answers[idx].clone().unwrap_or_default();
                // 粘贴截断提示要拿"输入框处理本帧事件之前"的字数（P3）。
                let chars_before = text.chars().count();
                let mut chosen_language = None;
                let resp = if is_code {
                    // 学生已选语言（若有）要在渲染前取出，避免与后面的可变借用冲突。
                    let stored = sheet
                        .qids
                        .get(idx)
                        .and_then(|q| sheet.chosen_code_languages.get(q))
                        .cloned();
                    let outcome = crate::code_editor::render_code_editor(
                        ui,
                        &mut text,
                        editable,
                        idx,
                        &item.code_languages,
                        stored.as_deref(),
                        &item.stem,
                    );
                    chosen_language = outcome.chosen_language;
                    outcome.response
                } else {
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::multiline(&mut text)
                            .id(ui.make_persistent_id(("answer_editor", idx)))
                            .desired_rows(6)
                            .desired_width(ui.available_width())
                            // 输入框层面就限制在 5000 字符（与网页端/文档口径一致），
                            // 避免学生粘贴超长内容后"看起来都在、实际只存前 5000"（C-P2-5）。
                            .char_limit(ESSAY_MAX_CHARS)
                            .hint_text(format!(
                                "请在此作答（上限 {ESSAY_MAX_CHARS} 字符）；本题由老师人工评阅"
                            )),
                    )
                };
                if let Some(lang) = chosen_language
                    && let Some(qid) = sheet.qids.get(idx).cloned()
                    && sheet.set_chosen_language(&qid, &lang, now_unix)
                {
                    changed = true;
                }
                // P3：char_limit 对粘贴是**静默截断**——学生看不到后半段没进去。
                // 只在本输入框有焦点时提示（本帧的粘贴事件才会落到它身上）。
                if resp.has_focus() {
                    let events = ui.input(|i| i.events.clone());
                    if let Some(notice) =
                        paste_notice_for_frame(is_code, true, &events, chars_before)
                    {
                        ui.colored_label(egui::Color32::from_rgb(190, 120, 0), notice);
                    }
                }
                let value = if is_code {
                    code_value(&text)
                } else {
                    essay_value(&text)
                };
                match value {
                    Ok(value) => {
                        if resp.changed() {
                            // 先判「整卡会不会超 16 MiB」再写：超限就拒收这次输入，
                            // 保留题目原有答案（否则交卷时 `validate` 会失败 → 没有卡）。
                            match write_answer_checked(sheet, idx, value, now_unix) {
                                Ok(true) => changed = true,
                                Ok(false) => {}
                                Err(()) => overflow_label(ui),
                            }
                        }
                    }
                    Err(message) => {
                        // 单题超限（问答 5000 字符 / 代码按字节）**不静默截断**：
                        // 显示原因并保留原答案，让学生自己删减（C-P2-5）。
                        ui.colored_label(egui::Color32::from_rgb(200, 60, 60), message);
                    }
                }
                let chars = text.chars().count();
                let counter = if is_code {
                    format!(
                        "{chars} 字符 · 本题 {}/{} KiB（按字节） · 整卡 {}/{} MiB",
                        text.len() / 1024,
                        crate::code_editor::CODE_MAX_BYTES / 1024,
                        sheet.total_answer_bytes() / (1024 * 1024),
                        common::answer_sheet::MAX_TOTAL_ANSWER_BYTES / (1024 * 1024)
                    )
                } else {
                    essay_counter_text(chars)
                };
                let total_too_large =
                    sheet.total_answer_bytes() > common::answer_sheet::MAX_TOTAL_ANSWER_BYTES;
                ui.label(egui::RichText::new(counter).size(12.0).color(
                    if total_too_large || (!is_code && essay_at_limit(chars)) {
                        egui::Color32::from_rgb(200, 60, 60)
                    } else {
                        egui::Color32::GRAY
                    },
                ));
            }
        }
    }
    changed
}

/// 问答题答案上限：防止单题把答题卡撑爆；与网页端、README/教师手册口径一致。
const ESSAY_MAX_CHARS: usize = 5000;

/// 是否已达问答题字符上限（计数变红，C-P2-5）。
///
/// 注意边界语义：`== 5000` 是**刚好达到**上限、内容完整保存，不是"超出"。
/// 文案由 [`essay_counter_text`] 分 `==` 与 `>` 两种说法（P3）。
fn essay_at_limit(chars: usize) -> bool {
    chars >= ESSAY_MAX_CHARS
}

/// 问答题的计数文案：`N/5000 字符`；到上限时明确说明后续输入不会被保存。
///
/// 旧实现只显示 `N 字符`，学生粘贴 6000 字后界面看不出问题，保存时却被静默截断。
/// 旧文案在**恰好 5000** 时说「超出部分不会保存」——此时并没有超出，属措辞错误（P3）。
fn essay_counter_text(chars: usize) -> String {
    if chars > ESSAY_MAX_CHARS {
        format!("{chars}/{ESSAY_MAX_CHARS} 字符（已超过上限：超出部分不会保存，请先删减）")
    } else if chars == ESSAY_MAX_CHARS {
        format!("{chars}/{ESSAY_MAX_CHARS} 字符（已达上限：再输入的内容不会保存）")
    } else {
        format!("{chars}/{ESSAY_MAX_CHARS} 字符")
    }
}

/// 本帧粘贴事件里的总字符数。
fn pasted_char_count(events: &[egui::Event]) -> usize {
    events
        .iter()
        .filter_map(|e| match e {
            egui::Event::Paste(text) => Some(text.chars().count()),
            _ => None,
        })
        .sum()
}

/// 粘贴超限时的一次性提示（纯函数，便于单测）。
///
/// egui 的 `char_limit` 会**静默**截断粘贴内容：学生看到"粘进去了一部分"，
/// 却不知道后半段没进去。这里在粘贴当帧说明被截断了多少字（P3）。
fn paste_truncation_notice(
    before_chars: usize,
    pasted_chars: usize,
    limit: usize,
) -> Option<String> {
    if pasted_chars == 0 {
        return None;
    }
    let would_be = before_chars.saturating_add(pasted_chars);
    if would_be <= limit {
        return None;
    }
    Some(format!(
        "粘贴内容较长：输入框上限 {limit} 字符，已截断 {} 字符（只保留前 {limit} 字符）",
        would_be - limit
    ))
}

/// 本帧是否需要给「粘贴被截断」的一次性提示（纯函数，便于单测）。
///
/// 只对问答输入框生效：代码编辑器有自己的（更宽的）字节上限与提示；
/// 未聚焦的输入框不会收到本帧粘贴事件，不能误报。
fn paste_notice_for_frame(
    is_code: bool,
    focused: bool,
    events: &[egui::Event],
    before_chars: usize,
) -> Option<String> {
    if is_code || !focused {
        return None;
    }
    paste_truncation_notice(before_chars, pasted_char_count(events), ESSAY_MAX_CHARS)
}

/// 把多行文本规整成答题卡值：空白视为未作答；**超过 5000 字符拒绝保存**而不是截断。
///
/// 旧实现 `take(5000)` 后仍返回 `Some`，学生看到"已保存"其实后半段被悄悄丢掉。
/// 现在返回 `Err` 由界面显示原因并保留原答案；输入框本身也设了 `char_limit`
/// （正常输入到不了这里，只有恢复旧卡/外部写入的超长答案才会触发）。
fn essay_value(text: &str) -> Result<Option<String>, String> {
    let chars = text.chars().count();
    if chars > ESSAY_MAX_CHARS {
        return Err(format!(
            "答案 {chars} 字符，超过 {ESSAY_MAX_CHARS} 字符上限，未保存；请先删减再交卷"
        ));
    }
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(text.to_string()))
    }
}

/// 代码答案原样保存：不 trim、不替换缩进、不截断。
///
/// 上限按 **UTF-8 字节**（`text.len()`）算，与 `code_editor::CODE_MAX_BYTES` 同义。
/// 提示里必须写「字节」——中文一字 3 字节，学生按「1 MiB 字符」估会莫名其妙被拒。
fn code_value(text: &str) -> Result<Option<String>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    if text.len() > crate::code_editor::CODE_MAX_BYTES {
        return Err(format!(
            "代码超过 {} KiB（按 UTF-8 字节计，一个汉字约占 3 字节），未保存；请删减后再试",
            crate::code_editor::CODE_MAX_BYTES / 1024
        ));
    }
    Ok(Some(text.to_string()))
}

/// 交卷二次确认的有效期。
///
/// 5 秒足够「手滑点错再点一次」，又短到误点后继续答题时不会一碰就交卷。
const CONFIRM_SUBMIT_WINDOW: Duration = Duration::from_secs(5);

/// 交卷确认是否仍有效（题号卡与页内按钮共用，便于单测）。
fn confirm_is_active(confirm_at: Option<Instant>, now: Instant) -> bool {
    confirm_at.is_some_and(|at| now.saturating_duration_since(at) <= CONFIRM_SUBMIT_WINDOW)
}

/// 这次写入是否会把整卡撑过 16 MiB：`总量 − 旧值 + 新值`。
///
/// 判据与 `AnswerSheet::validate` 一致，但必须**在写入前**判：
/// 旧实现先把超限答案写进内存，交卷落盘时才被 `validate` 拒绝，
/// 结果学生「已交卷但磁盘上永远没有卡」，而且冻结后无法删减。
fn card_would_overflow(
    sheet: &common::answer_sheet::AnswerSheet,
    idx: usize,
    new: Option<&str>,
) -> bool {
    let new_len = new.map_or(0, str::len);
    let old_len = sheet
        .answers
        .get(idx)
        .and_then(|v| v.as_deref())
        .map_or(0, str::len);
    let total = sheet
        .total_answer_bytes()
        .saturating_sub(old_len)
        .saturating_add(new_len);
    total > common::answer_sheet::MAX_TOTAL_ANSWER_BYTES
}

/// 三条输入分支（问答 / 填空 / 改错）共用的写入入口。
///
/// 返回 `Err(())` = 整卡超限、**没有写入**（调用方显示提示并保留原答案）；
/// `Ok(changed)` = 已按正常路径写入（`changed=false` 表示值没变）。
/// 抽成函数是为了能单测「填空/改错也走同一道上限」——UI 分支本身跑不起来。
fn write_answer_checked(
    sheet: &mut common::answer_sheet::AnswerSheet,
    idx: usize,
    value: Option<String>,
    now_unix: u64,
) -> Result<bool, ()> {
    if card_would_overflow(sheet, idx, value.as_deref()) {
        return Err(());
    }
    Ok(sheet.set_answer(idx, value, now_unix))
}

/// 「整卡超限」的统一提示：填空 / 改错 / 问答三条输入分支共用一份文案。
fn overflow_label(ui: &mut egui::Ui) {
    ui.colored_label(
        egui::Color32::from_rgb(200, 60, 60),
        format!(
            "整卡答案超过 {} MiB，本题未保存；请先删减其他题目",
            common::answer_sheet::MAX_TOTAL_ANSWER_BYTES / (1024 * 1024)
        ),
    );
}

/// 到点时的收卷决策：返回（是否冻结，需要常驻显示的提示）。
///
/// 为什么不能无条件冻结：整卡超限时 `seal` 必然失败，冻结后学生既交不出去、也删减不了，
/// 磁盘上永远没有卡。此时**不冻结**、把原因留在顶部提示里，由监考现场处理（删题或补录）。
/// 抽成纯函数是因为 `update()` 的收卷分支没法在测试里跑。
fn expiry_action(sheet: &common::answer_sheet::AnswerSheet) -> (bool, Option<String>) {
    match submit_blocked_reason(sheet) {
        Some(reason) => (false, Some(format!("{reason}（已到结束时间，需监考处理）"))),
        None => (true, None),
    }
}

/// 交卷前的硬校验：超限时返回给学生的提示（`None` = 可以交卷）。
fn submit_blocked_reason(sheet: &common::answer_sheet::AnswerSheet) -> Option<String> {
    let total = sheet.total_answer_bytes();
    let limit = common::answer_sheet::MAX_TOTAL_ANSWER_BYTES;
    if total > limit {
        Some(format!(
            "答题卡共 {:.1} MiB，超过 {} MiB 上限，未交卷；请删减几道题再交卷",
            total as f64 / (1024.0 * 1024.0),
            limit / (1024 * 1024)
        ))
    } else {
        None
    }
}

/// 冻结答题卡：交卷/到点收卷共用入口。
///
/// **只写一次**：`freeze` 本身幂等，这里也先判 `submitted`——已经交卷的卡不能再
/// 覆盖 `focus_lost`（否则交卷后界面上的累计值会继续漂移，与卡里冻结的值对不上）。
fn freeze_sheet(sheet: &mut common::answer_sheet::AnswerSheet, now_unix: u64, focus_lost: u32) {
    if sheet.submitted {
        return;
    }
    // 先写切屏次数再冻结：冻结后 `set_answer` 等写入口全部关闭，字段只能在这里定稿。
    sheet.focus_lost = focus_lost;
    sheet.freeze(now_unix);
}

/// 交卷是否仍需要计数切屏（纯函数，便于单测）。
///
/// 已交卷 / 已到结束时间后**不再累计**：`focus_lost` 必须冻结在交卷那一刻，
/// 否则学生交卷后继续切屏会让卡里的取证值与监考看到的数字对不上。
fn should_count_focus(stage_is_paper: bool, expired: bool, submitted: bool) -> bool {
    stage_is_paper && !expired && !submitted
}

/// 启动时是否要拦截（纯函数，便于单测）。
///
/// 触发拦截的两种情况：
/// 1. 没有恢复出答题卡、但账本命中（原有行为：「本机已交卷」）；
/// 2. **恢复出的卡未交卷**、但账本命中（#2 旧副本回滚）：学生删掉已交卷的卡后，
///    旧副本/换目录恢复出来的是一张 `submitted=false` 的卡；不拦就会允许继续作答。
///
/// 已交卷的卡不拦：那是学生自己的卡，走正常的已交卷/回看页。
fn should_block_startup(
    restored_card_submitted: bool,
    state: &crate::submission_ledger::LedgerState,
) -> bool {
    !restored_card_submitted && !matches!(state, crate::submission_ledger::LedgerState::None)
}

/// 换目录恢复时扫描的目录：exe 同目录 + 用户数据目录 `answers/` + 期望路径所在目录。
///
/// 顺序有意义：先期望路径（最近的卡），再 exe 目录（学生可能把客户端挪走了），
/// 最后用户数据目录（换 exe 位置后旧版仍写在这里）。去重、忽略不存在的目录。
fn candidate_sheet_dirs(expected_path: Option<&Path>) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    let mut push = |dir: Option<std::path::PathBuf>| {
        if let Some(dir) = dir
            && dir.is_dir()
            && !dirs.contains(&dir)
        {
            dirs.push(dir);
        }
    };
    push(expected_path.and_then(Path::parent).map(Path::to_path_buf));
    push(
        crate::paths::executable_path()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf)),
    );
    push(crate::paths::user_data_dir().map(|dir| dir.join("answers")));
    dirs
}

/// 「从磁盘恢复一张答题卡」的结果（纯数据，不碰 GUI 状态）。
///
/// `save_path` 是**接下来应当写回**的路径：正常是期望路径；原卡损坏且备份失败时
/// 是 `.eea.recovered*`（保住幸存的作答）；从 `.recovered` 恢复出内容时也必须
/// 继续写它——否则首帧自动保存会把空卡写到原路径，而下一次启动再也不会读 recovered。
#[derive(Debug)]
struct RestoreOutcome {
    /// 解密且校验通过的答题卡；`None` = 没有可恢复的卡，需要新建空卡。
    sheet: Option<common::answer_sheet::AnswerSheet>,
    /// 本次应写回的路径（`None` 只在调用方也拿不到期望路径时出现）。
    save_path: Option<std::path::PathBuf>,
    /// 启动诊断告警（旧卡已备份 / 原卡无法读取 / 备份失败）。
    notice: Option<String>,
}

/// 从期望路径（及其 `.eea.recovered*` 备份）恢复答题卡。
///
/// ## 为什么读取/改名都要可注入
///
/// "瞬时读失败"与"备份改名失败"只在杀软扫描/共享目录占用时真实出现；
/// 纯文件系统测试无法稳定复现，而 P0 的数据丢失恰好就发生在"读失败 → 改名失败
/// → 空卡覆盖 recovered"这条组合路径上。注入 IO 才能写出确定性的回归用例。
///
/// ## 顺序不可调换
///
/// 1. 先读期望路径；读失败只记 `read_failed`，不能立刻当"损坏"；
/// 2. 期望路径没有可恢复的卡时，优先尝试 `.eea.recovered*`（序号最大的最新备份）；
/// 3. 只有前两步都没恢复出卡、且期望路径存在时，才把原卡改名备份；改名失败时
///    改写下一条 `recovered`，**绝不覆盖原文件与已有 recovered**；
/// 4. `save_path` 必须与恢复来源一致：从 `.recovered` 恢复就继续写 `.recovered`，
///    否则首帧自动保存会用空卡覆盖唯一幸存答案（P0 的根本原因）。
// 8 个参数都是恢复判定必需的输入（路径/密钥/身份/试卷指纹/题目列表/两个注入 IO），
// 拆成结构体只会让调用点更难对照——与 `code_editor::render_code_editor` 同一取舍。
#[allow(clippy::too_many_arguments)]
fn restore_sheet_with<P, R>(
    path: &Path,
    k_manifest: &[u8; 32],
    student_id: u64,
    session_id: u32,
    paper_fingerprint: &str,
    expected_qids: &[String],
    mut read: R,
    mut rename: P,
) -> RestoreOutcome
where
    R: FnMut(&Path) -> std::io::Result<Vec<u8>>,
    P: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let matches = |sheet: &common::answer_sheet::AnswerSheet| {
        sheet.paper_fingerprint == paper_fingerprint
            && sheet.student_id == student_id
            && sheet.session_id == session_id
            && sheet.qids == expected_qids
    };
    let mut chosen = path.to_path_buf();
    let mut read_failed = false;
    // 外层 `restored` 是**唯一**的结果出口：v1.13.4 曾在这里内层再 `let` 一次，
    // 恢复结果只写进内层变量、被静默丢弃（P0）。
    let mut restored = match read(path) {
        Ok(bytes) => common::answer_sheet::open(k_manifest, &bytes)
            .ok()
            .filter(|s| matches(s)),
        Err(_) => {
            read_failed = true;
            None
        }
    };
    if restored.is_none()
        && let Some(rec) = find_recovered_sheet(path)
    {
        let candidate = read(&rec)
            .ok()
            .and_then(|b| common::answer_sheet::open(k_manifest, &b).ok())
            .filter(|s| matches(s));
        if candidate.is_some() {
            // 继续写回 recovered 文件，避免覆盖仍损坏的原卡。
            chosen = rec;
            restored = candidate;
        }
    }
    let mut notice = None;
    if restored.is_none() && path.exists() {
        // 换卷/换包/损坏时旧卡不能默默丢掉：备份名唯一，绝不覆盖已有备份。
        let mut bak = path.with_extension("eea.bak");
        let mut n = 0u32;
        while bak.exists() {
            n += 1;
            bak = path.with_extension(format!("eea.bak.{n}"));
        }
        if let Err(e) = rename(path, &bak) {
            // 备份失败时不能再写回原路径，改用新文件保留原卡；
            // recovered 也必须递增，不能覆盖上次留下的文件。
            let mut recovered = path.with_extension("eea.recovered");
            let mut r = 0u32;
            while recovered.exists() {
                r += 1;
                recovered = path.with_extension(format!("eea.recovered.{r}"));
            }
            chosen = recovered;
            notice = Some(format!(
                "原有答题卡无法读取，且备份失败：{e}\n原文件保持不动：{}",
                path.display()
            ));
        } else {
            // 区分「读不了」与「解密/校验不过」：两种情况下一步不同
            // （前者可重开程序或稍后再试，后者要监考人工处理）。
            let reason = if read_failed {
                "原有答题卡读取失败（已重试多次，可能被安全软件或共享目录占用）"
            } else {
                "原有答题卡无法解密（可能来自别的试卷、或文件已损坏）"
            };
            notice = Some(format!("{reason}，已备份到：{}", bak.display()));
        }
    }
    RestoreOutcome {
        sheet: restored,
        save_path: Some(chosen),
        notice,
    }
}

/// 在候选目录里按 `(学生, 场次, 试卷指纹, 题目列表)` 精确找回可恢复的答题卡。
///
/// 只读、不改盘（是否搬回期望路径由调用方决定）。文件名先按当前命名
/// `answers-<学号>-<场次>-<指纹前 8>.eea` 匹配，再兼容无指纹段的旧命名。
/// 返回 `(找到的路径, 解密并校验过的答题卡)`。
fn find_restorable_sheet(
    dirs: &[std::path::PathBuf],
    file_name: &str,
    k_manifest: &[u8; 32],
    student_id: u64,
    session_id: u32,
    paper_fingerprint: &str,
    expected_qids: &[String],
) -> Option<(std::path::PathBuf, common::answer_sheet::AnswerSheet)> {
    let legacy_name = format!("answers-{student_id}-{session_id}.eea");
    for dir in dirs {
        for name in [file_name, legacy_name.as_str()] {
            let direct = dir.join(name);
            // 直接文件 + 该名字的最新 `.recovered` 备份：备份失败时那次作答只留在
            // `.recovered` 里，换目录恢复（#8）也必须能找到它，否则学生会拿到空卡（P0）。
            for path in std::iter::once(direct.clone()).chain(find_recovered_sheet(&direct)) {
                if !path.is_file() {
                    continue;
                }
                let Ok(bytes) = read_file_with_retry(&path) else {
                    // 杀软扫描/共享目录抖动会让一次读失败；先重试（与恢复路径同一口径），
                    // 仍失败才跳过这个候选，避免把"瞬时占用"当"没有这张卡"。
                    continue;
                };
                let Ok(sheet) = common::answer_sheet::open(k_manifest, &bytes) else {
                    continue;
                };
                if sheet.student_id == student_id
                    && sheet.session_id == session_id
                    && sheet.paper_fingerprint == paper_fingerprint
                    && sheet.qids == expected_qids
                {
                    return Some((path, sheet));
                }
            }
        }
    }
    None
}

/// 拦截页要显示的「期望答题卡路径」。
///
/// 有期望路径就只显示它；没有可写目录时把候选目录 + 文件名列出来，
/// 学生/监考才能按路径去找卡（#8）。
fn blocked_expected_paths(
    expected_path: Option<&Path>,
    file_name: &str,
) -> Vec<std::path::PathBuf> {
    if let Some(path) = expected_path {
        return vec![path.to_path_buf()];
    }
    candidate_sheet_dirs(None)
        .into_iter()
        .map(|dir| dir.join(file_name))
        .collect()
}

/// 尝试交卷：整卡超限时**不冻结**并返回原因。
///
/// 题号卡与页内按钮都走这里，保证两条路径的判定完全一致；抽成函数也便于单测
/// 「被拒绝时 `submitted` 仍为 false」——冻结是不可逆的，一旦置位学生就改不回来。
///
/// `focus_lost` 是交卷那一刻的切屏累计（#3），与冻结一起写进答题卡。
fn try_submit(
    sheet: &mut common::answer_sheet::AnswerSheet,
    now_unix: u64,
    focus_lost: u32,
) -> Result<(), String> {
    if let Some(reason) = submit_blocked_reason(sheet) {
        return Err(reason);
    }
    freeze_sheet(sheet, now_unix, focus_lost);
    Ok(())
}

/// 空位序号：0→①，1→② …（超过 10 个空时退化为 ①+数字）
fn blank_marker(k: usize) -> String {
    const MARKS: [&str; 10] = ["①", "②", "③", "④", "⑤", "⑥", "⑦", "⑧", "⑨", "⑩"];
    MARKS
        .get(k)
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("①+{k}"))
}

/// 渲染题干：把 ``` 围栏代码块单独画成等宽块，其余按文本排版。
/// 取一个**有限**的可用宽度。
///
/// egui 在 `ui.horizontal` 里 `available_width()` 可能返回 `f32::INFINITY`，
/// 直接拿去设 `LayoutJob.wrap.max_width` 或 `ScrollArea::max_width` 会让
/// 布局无界展开（实测内存一路涨到十几 GB 后卡死）。
fn avail_w(ui: &egui::Ui) -> f32 {
    let w = ui.available_width();
    if w.is_finite() {
        w.clamp(80.0, 4096.0)
    } else {
        800.0
    }
}

/// 题号旁显示的题库 ID：去掉空白/控制字符并限长，完整值放 tooltip。
fn display_question_id(id: &str) -> String {
    let total = id.chars().count();
    let mut out = String::new();
    for c in id.chars().take(40) {
        if c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
        {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    if total > 40 {
        out.push('…');
    }
    out
}

/// 渲染题库里的输入/输出示例：每个示例一组「输入 / 输出」等宽框。
///
/// 只影响显示，不参与判分；旧学生端会忽略该字段（只显示题干）。
fn render_samples(ui: &mut egui::Ui, samples: &[common::model::QuestionSample]) {
    for (idx, sample) in samples.iter().enumerate() {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(format!("示例 {}", idx + 1))
                .size(12.0)
                .color(egui::Color32::GRAY),
        );
        sample_box(ui, idx, "输入", &sample.input);
        sample_box(ui, idx, "输出", &sample.output);
    }
    if !samples.is_empty() {
        ui.add_space(2.0);
    }
}

fn sample_box(ui: &mut egui::Ui, idx: usize, label: &str, text: &str) {
    ui.add_space(2.0);
    ui.label(
        egui::RichText::new(label)
            .size(12.0)
            .color(egui::Color32::GRAY),
    );
    // 空输入是合法的（程序不需要输入）；用灰色占位符区分"真的空"和"没写"。
    let empty = text.is_empty();
    let shown = if empty { "（空）" } else { text };
    egui::Frame::none()
        .fill(ui.visuals().extreme_bg_color)
        .inner_margin(egui::Margin::same(8.0))
        .show(ui, |ui| {
            egui::ScrollArea::both()
                .max_height(240.0)
                .id_salt(("sample", idx, label))
                .show(ui, |ui| {
                    let rich = egui::RichText::new(shown).monospace().size(13.0);
                    if empty {
                        ui.label(rich.color(egui::Color32::GRAY));
                    } else {
                        ui.label(rich);
                    }
                });
        });
}

fn render_stem(ui: &mut egui::Ui, stem: &str) {
    let blocks = crate::markdown::parse_cached(stem);
    render_blocks(ui, blocks.as_ref(), false);
}

/// 渲染一组已解析的块（题干与选项共用）。
///
/// `compact` = 选项里的渲染：代码块**不套横向滚动区**（滚动区会吃掉整块点击），
/// 长行自动折行。
fn render_blocks(ui: &mut egui::Ui, blocks: &[crate::markdown::Block], compact: bool) {
    use crate::markdown::Block;

    for block in blocks.iter() {
        match block {
            Block::Paragraph(spans) => {
                let w = avail_w(ui);
                render_spans(ui, spans, 15.0, w);
            }
            Block::Heading { level, spans } => {
                let size = match *level {
                    1 => 18.0,
                    2 => 16.5,
                    _ => 15.5,
                };
                ui.add_space(2.0);
                let w = avail_w(ui);
                render_spans(ui, spans, size, w);
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                ui.indent("md_list", |ui| {
                    for (i, item) in items.iter().enumerate() {
                        let bullet = if *ordered {
                            format!("{}. ", *start + i as u64)
                        } else {
                            "• ".to_owned()
                        };
                        let text: String = item
                            .iter()
                            .map(|sp| match sp {
                                crate::markdown::Span::Text(t)
                                | crate::markdown::Span::Code(t)
                                | crate::markdown::Span::Bold(t) => t.as_str(),
                            })
                            .collect();
                        ui.label(egui::RichText::new(format!("{bullet}{text}")).size(15.0));
                    }
                });
            }
            Block::Quote(spans) => {
                egui::Frame::none()
                    .fill(ui.visuals().faint_bg_color)
                    .inner_margin(egui::Margin {
                        left: 10.0,
                        right: 8.0,
                        top: 6.0,
                        bottom: 6.0,
                    })
                    .show(ui, |ui| {
                        let w = avail_w(ui);
                        render_spans(ui, spans, 14.5, w);
                    });
            }
            Block::Code { lines, .. } => {
                if compact {
                    render_mono_block_wrapped(ui, lines);
                } else {
                    render_mono_block(ui, lines, false);
                }
            }
            Block::Table {
                header,
                rows,
                aligns,
            } => render_table(ui, header, rows, aligns),
            Block::Image { alt, src, key } => render_image(ui, alt, src, *key),
        }
    }
}

/// 行内混排：普通文本 + 行内代码 + 加粗。
///
/// `wrap` 是换行宽度：段落用可用宽度，表格单元格固定 360pt
/// （否则一个 500 字的单元格会把表格撑到没法看）。
fn render_spans(ui: &mut egui::Ui, spans: &[crate::markdown::Span], size: f32, wrap: f32) {
    render_spans_ex(ui, spans, size, wrap, false);
}

fn render_spans_ex(
    ui: &mut egui::Ui,
    spans: &[crate::markdown::Span],
    size: f32,
    wrap: f32,
    bold_text: bool,
) {
    let job = build_job(ui, spans, size, wrap, bold_text);
    ui.label(job);
}

/// 把行内片段拼成 LayoutJob（段落与选项按钮共用）。
fn build_job(
    ui: &egui::Ui,
    spans: &[crate::markdown::Span],
    size: f32,
    wrap: f32,
    bold_text: bool,
) -> egui::text::LayoutJob {
    use crate::markdown::Span;

    let visuals = ui.visuals().clone();
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = wrap.max(60.0);
    job.halign = egui::Align::LEFT;

    for span in spans {
        match span {
            Span::Text(text) => {
                let (font_id, color) = if bold_text {
                    bold_style(ui, size)
                } else {
                    (egui::FontId::proportional(size), visuals.text_color())
                };
                job.append(
                    text,
                    0.0,
                    egui::TextFormat {
                        font_id,
                        color,
                        ..Default::default()
                    },
                );
            }
            Span::Code(code) => job.append(
                code,
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::monospace(size * 0.95),
                    color: visuals.text_color(),
                    background: visuals.extreme_bg_color,
                    ..Default::default()
                },
            ),
            Span::Bold(text) => {
                let (font_id, color) = bold_style(ui, size);
                job.append(
                    text,
                    0.0,
                    egui::TextFormat {
                        font_id,
                        color,
                        ..Default::default()
                    },
                );
            }
        }
    }

    job
}

/// 加粗：优先用系统粗体字族，找不到就用强调色（缺字形时不能变方块）。
fn bold_style(ui: &egui::Ui, size: f32) -> (egui::FontId, egui::Color32) {
    let visuals = ui.visuals();
    let bold_ready = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(egui::Id::new("ees_bold_family")))
        .unwrap_or(false);
    if bold_ready {
        (
            egui::FontId::new(size, egui::FontFamily::Name("bold".into())),
            visuals.text_color(),
        )
    } else {
        (
            egui::FontId::proportional(size),
            visuals.strong_text_color(),
        )
    }
}

/// 表格：横向滑块（可拖拽）+ 长表格限高纵向滚动。
///
/// ## 为什么不用 `egui::Grid`
///
/// Grid 放进横向 ScrollArea 后，列宽是按"可用宽度"推算的；一旦可用宽度
/// 异常（横向布局里可能是 INFINITY），布局会无界展开——实测内存能涨到
/// 十几 GB 后卡死。这里改成**先量文字宽度、再自己排**：
/// 内容总宽是显式算出来的，ScrollArea 只是视口，不存在无界展开。
fn render_table(
    ui: &mut egui::Ui,
    header: &[Vec<crate::markdown::Span>],
    rows: &[Vec<Vec<crate::markdown::Span>>],
    aligns: &[crate::markdown::Align],
) {
    const PAD: f32 = 16.0;
    const MAX_COL: f32 = 360.0;

    let ncols = header.len().max(1);
    let mut widths = vec![60.0f32; ncols];
    let measure = measure_spans;

    for (i, cell) in header.iter().enumerate() {
        widths[i] = widths[i].max((measure(ui, cell) + PAD).min(MAX_COL));
    }
    for row in rows {
        for (i, cell) in row.iter().enumerate().take(ncols) {
            widths[i] = widths[i].max((measure(ui, cell) + PAD).min(MAX_COL));
        }
    }
    let total: f32 = widths.iter().sum();

    egui::Frame::none()
        .fill(ui.visuals().faint_bg_color)
        .inner_margin(egui::Margin::same(6.0))
        .show(ui, |ui| {
            let avail = avail_w(ui);
            ui.set_max_width(avail);
            let tall = rows.len() > 30;
            let mut area = if tall {
                egui::ScrollArea::both().max_height(360.0).max_width(avail)
            } else {
                egui::ScrollArea::horizontal().max_width(avail)
            };
            area = area.drag_to_scroll(true).auto_shrink([false, true]);
            area.show(ui, |ui| {
                // 显式给出内容宽度：这是避免无界展开的关键
                ui.set_width(total.max(avail - 16.0));
                table_row(ui, header, &widths, aligns, true);
                ui.add_space(2.0);
                for row in rows {
                    table_row(ui, row, &widths, aligns, false);
                }
            });
        });
}

/// 量一段富文本的宽度：按每个 span 自己的字体累加。
///
/// 行内代码是等宽字体，比比例字体宽；统一按比例字体量会让代码列偏窄、代码被折行。
fn measure_spans(ui: &egui::Ui, spans: &[crate::markdown::Span]) -> f32 {
    use std::cell::RefCell;
    use std::collections::HashMap;

    // 每帧对每个单元格重新排版太贵（40×8 的表就是 320 次/帧）。
    // 按 (文字, 是否等宽) 缓存；上限定 1024 条，避免题库特别大时无限增长。
    thread_local! {
        static WIDTHS: RefCell<HashMap<(String, bool), f32>> = RefCell::new(HashMap::new());
    }
    const LIMIT: usize = 1024;

    let mut width = 0.0;
    for span in spans {
        let (text, is_code) = match span {
            crate::markdown::Span::Text(t) => (t.as_str(), false),
            crate::markdown::Span::Bold(t) => (t.as_str(), false),
            crate::markdown::Span::Code(t) => (t.as_str(), true),
        };
        let key = (text.to_owned(), is_code);
        let cached = WIDTHS.with(|c| c.borrow().get(&key).copied());
        let w = match cached {
            Some(w) => w,
            None => {
                let font = if is_code {
                    egui::FontId::monospace(13.3)
                } else {
                    egui::FontId::proportional(14.0)
                };
                let w = ui.fonts(|f| {
                    f.layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE)
                        .size()
                        .x
                });
                WIDTHS.with(|c| {
                    let mut c = c.borrow_mut();
                    if c.len() < LIMIT {
                        c.insert(key, w);
                    }
                });
                w
            }
        };
        width += w;
    }
    width
}

fn table_row(
    ui: &mut egui::Ui,
    cells: &[Vec<crate::markdown::Span>],
    widths: &[f32],
    aligns: &[crate::markdown::Align],
    header: bool,
) {
    use crate::markdown::Align;

    ui.horizontal(|ui| {
        for (i, cell) in cells.iter().enumerate() {
            let Some(w) = widths.get(i) else { break };
            let align = aligns.get(i).copied().unwrap_or(Align::Left);
            let layout = match align {
                Align::Left => egui::Layout::top_down(egui::Align::Min),
                Align::Center => egui::Layout::top_down(egui::Align::Center),
                Align::Right => egui::Layout::top_down(egui::Align::Max),
            };
            ui.allocate_ui_with_layout(egui::vec2(*w, 0.0), layout, |ui| {
                render_spans_ex(ui, cell, 14.0, *w - 4.0, header);
            });
        }
    });
}

/// 图片：只接受 data URI；解码失败显示占位文字，不影响其它题目。
///
/// `key` 是解析时算好的缓存键（`Block::Image` 携带）：渲染时不再对整条 base64
/// 做 blake3，否则一道 1.5MB 图片题每帧都要哈希 2MB（C-P2-3）。
fn render_image(ui: &mut egui::Ui, alt: &str, src: &str, key: [u8; 16]) {
    match crate::images::texture_for_key(ui.ctx(), key, src) {
        Some(tex) => {
            let max_w = avail_w(ui).min(720.0);
            let size = fit_image(tex.size_vec2(), max_w, 480.0);
            ui.add(egui::Image::new((tex.id(), size)));
        }
        None => {
            ui.label(
                egui::RichText::new(format!("[图片无法显示：{alt}]"))
                    .color(egui::Color32::from_rgb(180, 120, 60)),
            );
        }
    }
}

/// 等比缩放到最大宽/高之内。
fn fit_image(size: egui::Vec2, max_w: f32, max_h: f32) -> egui::Vec2 {
    if size.x <= 0.0 || size.y <= 0.0 {
        return egui::vec2(1.0, 1.0);
    }
    let k = (max_w / size.x).min(max_h / size.y).min(1.0);
    egui::vec2(size.x * k, size.y * k)
}

/// 等宽代码块（折行版）：选项里用，避免 ScrollArea 抢走整块点击。
fn render_mono_block_wrapped(ui: &mut egui::Ui, lines: &[String]) {
    egui::Frame::none()
        .fill(ui.visuals().extreme_bg_color)
        .inner_margin(egui::Margin::same(8.0))
        .show(ui, |ui| {
            for line in lines {
                ui.label(egui::RichText::new(line).monospace().size(13.0));
            }
        });
}

/// 等宽代码块：底色 + 横向滚动（长行不能被裁掉）。
fn render_mono_block(ui: &mut egui::Ui, lines: &[String], numbered: bool) {
    egui::Frame::none()
        .fill(ui.visuals().extreme_bg_color)
        .inner_margin(egui::Margin::same(8.0))
        .show(ui, |ui| {
            egui::ScrollArea::horizontal().show(ui, |ui| {
                for (i, line) in lines.iter().enumerate() {
                    let text = if numbered {
                        format!("{:>3}  {}", i + 1, line)
                    } else {
                        line.clone()
                    };
                    ui.label(egui::RichText::new(text).monospace().size(13.0));
                }
            });
        });
}

/// 按题目形态渲染正文。
///
/// 三种形态的差别不是"排版喜好"，而是**信息结构**：
/// - 选项题：键（A/B/C/D）是答案的坐标，必须原样显示；
/// - 补全题：`____①____` 是作答位置的锚点，必须等宽显示，否则对不齐；
/// - 改错题：行号是"第几行错了"的唯一坐标，必须逐行带号。
fn render_body(ui: &mut egui::Ui, item: &common::picker::PaperItem) {
    use common::model::QuestionBody;

    match &item.body {
        // 选项由 render_answer_inputs 统一绘制（可点击/禁用两种状态）。
        // 这里再画一遍会让每道选择题的选项出现两次——v0.3.5 实测的观感问题。
        QuestionBody::Options { .. } => {}
        QuestionBody::Template {
            template,
            blank_count,
        } => {
            ui.label(
                egui::RichText::new(format!(
                    "本小题有 {blank_count} 处空白，请在答题纸上按 ①②③ 顺序作答"
                ))
                .size(12.0)
                .color(egui::Color32::GRAY),
            );
            egui::Frame::none()
                .fill(ui.visuals().extreme_bg_color)
                .inner_margin(egui::Margin::same(8.0))
                .show(ui, |ui| {
                    // 横向滚动：代码行不能被裁掉，裁掉等于看不到后半句
                    egui::ScrollArea::horizontal().show(ui, |ui| {
                        ui.label(egui::RichText::new(template).monospace().size(13.0));
                    });
                });
        }
        QuestionBody::Code { code, blank_count } => {
            ui.label(
                egui::RichText::new(format!("本小题有 {blank_count} 处错误，请指出行号并改正"))
                    .size(12.0)
                    .color(egui::Color32::GRAY),
            );
            render_mono_block(ui, code, true);
        }
        QuestionBody::Text => {
            // 旧题库：没有 body，只有 options 数组
            for (j, opt) in item.options.iter().enumerate() {
                ui.label(format!("{}. {opt}", workflow::option_label(j)));
            }
        }
    }
}

/// 小题分隔线的颜色：比 egui 默认的 `bg_stroke` 略深，避免长题干下看不见。
///
/// 默认分隔线暗色是 `gray(60)`、亮色是 `gray(190)`；这里各加深一档，
/// 仍然跟随主题（不用硬编码同一个灰值）。
fn divider_color(visuals: &egui::Visuals) -> egui::Color32 {
    // 以主题自带的分隔线颜色为基准：暗色提亮、亮色压暗，各约 15–40 灰阶。
    // 这样以后换主题/高对比度时，线条会跟着变，而不是钉死两个灰值。
    let base = visuals.widgets.noninteractive.bg_stroke.color;
    if visuals.dark_mode {
        base.gamma_multiply(1.4)
    } else {
        base.gamma_multiply(0.9)
    }
}

/// 小题之间的分隔：上下留白 + 一条跟随主题的细线。
///
/// 只画在两道题之间（本大题第一题之前不画），避免和【大题】标题叠在一起。
fn draw_divider_line(ui: &mut egui::Ui, width: f32) {
    let rect = ui.available_rect_before_wrap();
    ui.painter().hline(
        rect.x_range(),
        rect.top(),
        egui::Stroke::new(width, divider_color(ui.visuals())),
    );
}

fn question_divider(ui: &mut egui::Ui) {
    ui.add_space(12.0);
    draw_divider_line(ui, 1.0);
    ui.add_space(13.0);
}

/// 试卷子树**不可选中复制**（与网页端的 `user-select: none` 对齐）。
///
/// egui 的 `Label` 默认 `selectable_labels = true`：学生可以拖选或三击选中整段
/// 题干，再 `Ctrl+C` 原样带出考场——「防截屏」挡得住截图，却挡不住这条捷径。
///
/// **只在 [`render_paper`] 的题目区调用**（元数据/指纹/进度渲染之后）：`Ui::style_mut`
/// 只影响该 `Ui` 及其子 `Ui`，不碰 `Context` 的全局样式。早先是每帧在
/// [`eframe::App::update`] 里用 `ctx.style_mut(...)` 全局关掉的，结果把
/// `Stage::Blocked` 拦截页的期望路径、顶部保存失败 / 账本失败错误条也一起关进了
/// 不可复制——那些恰恰是学生要发给监考排障的信息（路径要复制给老师找卡）。
/// 只读回看页同样走 `render_paper`，题干也一并受保护；试卷元数据（学号/场次/
/// 网络时间/试卷指纹/作答进度）仍然可以选中复制。代码题的答案框是 `TextEdit`，
/// 选区由它自己维护，不受这个开关影响，学生照样能改 / 复制自己的答案。
fn lock_paper_text_selection(ui: &mut egui::Ui) {
    ui.style_mut().interaction.selectable_labels = false;
}

/// 渲染试卷。返回（滚动偏移, 是否有改动, 需要显示给学生的一条提示）。
#[allow(clippy::too_many_arguments)]
fn render_paper(
    ui: &mut egui::Ui,
    unlocked: &Unlocked,
    nav: &mut crate::nav::NavState,
    now: Option<u64>,
    sheet: &mut common::answer_sheet::AnswerSheet,
    editable: bool,
    confirm_at: &mut Option<Instant>,
    now_instant: Instant,
    now_unix: u64,
    focus_lost: u32,
) -> (egui::Vec2, bool, Option<String>) {
    let mut changed = false;
    let mut notice: Option<String> = None;
    let mut qidx = 0usize;
    let viewport_top = ui.clip_rect().top();
    let out = egui::ScrollArea::vertical().show(ui, |ui| {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("学号 {}", unlocked.student_id)).strong());
            ui.separator();
            ui.label(format!("场次 #{}", unlocked.session_id));
            ui.separator();
            ui.label(format!("{} ~ {}", unlocked.start, unlocked.end));
        });

        if let Some(net) = &unlocked.net {
            // 显示的是 SyncedClock 推进后的"现在"，不是解锁那一刻的固定值。
            let shown = now.unwrap_or(net.unix);
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!(
                    "网络时间 {}（{} 个源，分歧 {} 秒）",
                    common::timegate::format_unix_local_zoned(shown),
                    net.sources,
                    net.spread
                ))
                .size(12.0)
                .color(egui::Color32::GRAY),
            );

            if now.is_some() {
                let left = workflow::remaining_secs(shown, unlocked.end_unix);
                let text = format!("距离结束还有 {}", format_duration(left));
                // 最后 5 分钟标红，给学生明确的紧迫感
                let color = if left <= 300 {
                    egui::Color32::from_rgb(200, 60, 60)
                } else {
                    egui::Color32::GRAY
                };
                ui.label(egui::RichText::new(text).size(12.0).color(color));
            }
        }

        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(format!("试卷指纹 {}", unlocked.paper.fingerprint()))
                .size(11.0)
                .color(egui::Color32::GRAY),
        );

        // 作答进度 + 交卷（二次确认，避免误点）
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("已作答 {}/{}", sheet.answered(), sheet.qids.len()))
                    .size(13.0),
            );
            if sheet.submitted {
                ui.label(
                    egui::RichText::new("✔ 已交卷")
                        .size(13.0)
                        .color(egui::Color32::from_rgb(60, 160, 90)),
                );
            } else if editable {
                ui.separator();
                let confirm_active = confirm_is_active(*confirm_at, now_instant);
                let label = if confirm_active {
                    "确认交卷（不可再修改）"
                } else {
                    "交卷"
                };
                if ui.button(label).clicked() {
                    if confirm_active {
                        // 交卷前硬校验：整卡超限时**不冻结**（冻结就改不回来了，
                        // 而且 seal 会失败 → 学生「已交卷」却没有答题卡）。
                        // #3：切屏次数随冻结写进卡；#4：调用方据此写提交账本。
                        match try_submit(sheet, now_unix, focus_lost) {
                            Ok(()) => {
                                *confirm_at = None;
                                changed = true;
                            }
                            Err(reason) => notice = Some(reason),
                        }
                    } else {
                        *confirm_at = Some(now_instant);
                    }
                }
                if confirm_active && ui.button("取消").clicked() {
                    *confirm_at = None;
                }
            }
        });

        ui.add_space(12.0);
        ui.separator();

        // 防复制只锁**题目区**：上面那几行元数据（学号/场次/网络时间/试卷指纹/作答进度）
        // 是监考排障时要核对的，必须仍可选中复制；从这里往下的题干、选项、模板、
        // 代码块、表格才不可选中。`Ui::style_mut` 只影响本 Ui 及其子 Ui，不写回 ctx。
        lock_paper_text_selection(ui);

        let mut seq = 0usize;
        let mut first_section = true;
        for sec in &unlocked.paper.sections {
            if first_section {
                first_section = false;
                ui.add_space(10.0);
            } else {
                // 大题之间也拉开：先留白、画线，再写标题（与小题线同色）。
                ui.add_space(10.0);
                // 大题线比小题线粗一档，长卷里两级层次一眼能分开。
                draw_divider_line(ui, 2.0);
                ui.add_space(10.0);
            }
            ui.label(
                egui::RichText::new(format!(
                    "【{}】共 {} 题，{} 分",
                    sec.title,
                    sec.items.len(),
                    sec.total_score()
                ))
                .size(16.0)
                .strong(),
            );
            ui.add_space(6.0);
            for (i, item) in sec.items.iter().enumerate() {
                if i > 0 {
                    question_divider(ui);
                }
                seq += 1;
                let this_index = qidx;
                qidx += 1;
                // 记录整道题（题干 + 选项）的矩形，供题号卡跳转用。
                let resp = ui
                    .push_id(format!("item{seq}"), |ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("{seq}. ({}分)", item.score))
                                        .size(15.0),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "#{}",
                                        display_question_id(&item.id)
                                    ))
                                    .size(11.5)
                                    .color(egui::Color32::GRAY)
                                    .monospace(),
                                )
                                .on_hover_text(format!("题库编号：{}（{}）", item.id, sec.title));
                            });
                            render_stem(ui, &item.stem);
                            render_samples(ui, &item.samples);
                            ui.indent(format!("q{seq}"), |ui| {
                                render_body(ui, item);
                                if render_answer_inputs(
                                    ui, item, sheet, this_index, editable, now_unix,
                                ) {
                                    changed = true;
                                }
                            });
                        })
                    })
                    .response;
                nav.record(seq, resp.rect);
                ui.add_space(6.0);
            }
        }
        // 底部留白：让**最后一题也能真正置顶**。
        //
        // 滚动区最多只能滚到 `内容高 - 视窗高`；若最后几道题之后的空白
        // 不足一屏，跳过去时会被"顶到上限"，题号卡点了也到不了顶部。
        // 实测 10 道题时第 10 题只能滚到 553，而它的目标位置是 1124。
        // 这里按视窗高度留出一屏空白，使任意题目都能贴顶。
        // 用当前窗口高度而不是固定 900pt：窗口更高时末题也能贴顶。
        // ScrollArea 内部的 available_height() 在内容撑开后接近 0，不能用。
        ui.add_space(ui.ctx().screen_rect().height().max(BOTTOM_PAD_MIN));

        // 全部题目渲染完毕，此时 rects 是本帧最新的，消费跳转请求。
        nav.apply_pending_scroll(ui);
    });
    nav.update_current(viewport_top);
    (out.state.offset, changed, notice)
}

/// 中文字体候选（按优先级）。
/// 粗体字体候选：Markdown 的 **加粗** 用；全缺失时退化为强调色。
const BOLD_CANDIDATES: &[&str] = &[
    "C:/Windows/Fonts/msyhbd.ttc",
    "C:/Windows/Fonts/simhei.ttf",
    "C:/Windows/Fonts/arialbd.ttf",
    "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
];

const CJK_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\msyh.ttc", // 微软雅黑
    r"C:\Windows\Fonts\msyhbd.ttc",
    r"C:\Windows\Fonts\simhei.ttf", // 黑体
    r"C:\Windows\Fonts\simsun.ttc", // 宋体
    "/System/Library/Fonts/PingFang.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
];

/// 安装中文字体；返回是否成功。
///
/// egui 自带字体只覆盖拉丁字母，中文会显示成豆腐块。
/// 找不到任何候选字体时**不 panic**，但要在界面上提示——否则学生只看到
/// 一屏方块，不知道为什么（中文提示本身也是方块，所以提示用英文）。
fn font_candidates(system: &[&str], name: &str) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    // 使用真正的内层 ELF 路径找随包字体，而不是外层 AppImage 所在目录。
    if let Ok(exe) = std::env::current_exe()
        && let Some(prefix) = exe.parent().and_then(|dir| dir.parent())
    {
        paths.push(prefix.join("share/fonts").join(name));
    }
    paths.extend(system.iter().map(std::path::PathBuf::from));
    paths
}

fn install_cjk_font(ctx: &egui::Context) -> bool {
    let paths = font_candidates(CJK_CANDIDATES, "NotoSansCJK-Regular.ttc");
    let names: Vec<_> = paths.iter().filter_map(|path| path.to_str()).collect();
    install_cjk_font_from(ctx, &names)
}

fn install_cjk_font_from(ctx: &egui::Context, candidates: &[&str]) -> bool {
    let mut fonts = egui::FontDefinitions::default();
    let mut ok = false;
    for path in candidates {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        fonts
            .font_data
            .insert("cjk".to_owned(), egui::FontData::from_owned(bytes));
        // 插到最前面：优先用 CJK 字体渲染，缺字时回退到默认。
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "cjk".to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push("cjk".to_owned());
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::new("ees_cjk_font_source"), (*path).to_owned());
        });
        ok = true;
        break;
    }

    // 粗体字族：Markdown 的 **加粗** 用它；找不到就退化为强调色（见 bold_style）。
    let mut bold_ok = false;
    for path in font_candidates(BOLD_CANDIDATES, "NotoSansCJK-Bold.ttc") {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        fonts
            .font_data
            .insert("bold".to_owned(), egui::FontData::from_owned(bytes));
        let mut chain = vec!["bold".to_owned()];
        if fonts.font_data.contains_key("cjk") {
            chain.push("cjk".to_owned());
        }
        if let Some(defaults) = fonts.families.get(&egui::FontFamily::Proportional) {
            chain.extend(defaults.iter().cloned());
        }
        fonts
            .families
            .insert(egui::FontFamily::Name("bold".into()), chain);
        bold_ok = true;
        break;
    }
    ctx.data_mut(|d| d.insert_temp(egui::Id::new("ees_bold_family"), bold_ok));

    if ok {
        ctx.set_fonts(fonts);
    } else {
        eprintln!("⚠ 未找到系统中文字体，界面中文可能显示为方块");
    }
    ok
}

/// 启动 GUI。
pub fn run(opts: UnlockOpts) -> eframe::Result<()> {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([760.0, 720.0])
            .with_min_inner_size([600.0, 480.0])
            .with_app_id("io.github.December172.ExamClient")
            .with_title(common::branding().product.clone()),
        ..Default::default()
    };
    eframe::run_native(
        &common::branding().product,
        native_options,
        Box::new(move |cc| Ok(Box::new(ExamApp::new(cc, opts)))),
    )
}

#[cfg(test)]
mod clock_tests {
    use super::SyncedClock;
    use std::time::Duration;

    /// 网络时间必须随时间推进，而**不是**固定在解锁那一刻。
    #[test]
    fn clock_advances_with_elapsed() {
        let c = SyncedClock::new(1_000_000);
        assert_eq!(c.now_unix_at(Duration::from_secs(0)), 1_000_000);
        assert_eq!(c.now_unix_at(Duration::from_secs(1)), 1_000_001);
        assert_eq!(c.now_unix_at(Duration::from_secs(3_600)), 1_003_600);
        // 亚秒不进位（显示到秒即可）
        assert_eq!(c.now_unix_at(Duration::from_millis(999)), 1_000_000);
    }

    /// 推进后的时间要能与结束时刻比较，触发收卷。
    #[test]
    fn clock_reaches_end() {
        let c = SyncedClock::new(1_000_000);
        let end = 1_000_010;
        assert!(!crate::workflow::is_expired(
            c.now_unix_at(Duration::from_secs(9)),
            end
        ));
        assert!(crate::workflow::is_expired(
            c.now_unix_at(Duration::from_secs(10)),
            end
        ));
    }
}

#[cfg(test)]
mod font_tests {
    use super::{CJK_CANDIDATES, install_cjk_font_from};
    use eframe::egui;

    /// 候选表不能是空的，否则永远加载不到字体。
    #[test]
    fn candidates_not_empty() {
        assert!(CJK_CANDIDATES.len() >= 3);
    }

    /// 找不到字体时必须返回 false（界面据此显示英文提示），而不是 panic。
    #[test]
    fn missing_font_reports_failure() {
        let ctx = egui::Context::default();
        assert!(!install_cjk_font_from(&ctx, &["/definitely/not/here.ttf"]));
        assert!(!install_cjk_font_from(&ctx, &[]));
    }
}

#[cfg(test)]
mod brand_wiring {
    /// 收卷页与欢迎弹窗必须共用同一份品牌内容。
    ///
    /// 两处各写一遍的话，改版权信息时必然漏掉一处——这里用"读源码"的接线测试守住。
    #[test]
    fn locked_page_reuses_welcome_brand_body() {
        let gui_src = include_str!("gui.rs");
        assert!(
            gui_src.contains("crate::welcome::brand_body(ui)"),
            "收卷页应调用 welcome::brand_body，而不是自己另写一份"
        );
        let welcome_src = include_str!("welcome.rs");
        assert!(
            welcome_src.contains("pub fn brand_body"),
            "brand_body 应定义在 welcome.rs"
        );
    }

    /// 产品名必须来自 branding.json：改名时窗口标题要跟着变。
    #[test]
    fn product_name_comes_from_branding() {
        let gui_src = include_str!("gui.rs");
        assert!(
            gui_src.contains("common::branding().display_name()"),
            "主标题应使用 branding().display_name()"
        );
        assert!(
            gui_src.contains("with_title(common::branding().product"),
            "窗口标题应使用 branding().product"
        );
        // rustfmt 会把 format! 拆成多行，所以分两段断言
        assert!(
            gui_src.contains("\"{} · 考试已结束\""),
            "收卷标题的模板应保留"
        );
        assert!(
            gui_src.matches("common::branding().product").count() >= 2,
            "窗口标题与收卷标题都应使用 branding().product"
        );
    }
}

/// 答题卡落盘路径。
///
/// 优先放在**学生端所在目录**（监考可以直接拷走），不可写时回退到
/// `%LOCALAPPDATA%\ExamSystem\answers\`：机房常见 Program Files、只读 U 盘、
/// 光盘，直接写同目录会失败。
/// 没有网络时钟时（debug / 跳门禁）回退到本机时间，避免写出 1970 的时间戳。
fn now_or_wall_clock(now: Option<u64>) -> u64 {
    now.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

fn answer_sheet_path(
    student_id: u64,
    session_id: u32,
    paper_fingerprint: &str,
) -> Option<std::path::PathBuf> {
    let name = answer_sheet_file_name(student_id, session_id, paper_fingerprint);

    if let Ok(exe) = crate::paths::executable_path()
        && let Some(dir) = exe.parent()
        && is_writable(dir)
    {
        return Some(dir.join(&name));
    }

    // 回退到用户数据目录（Windows `%LOCALAPPDATA%`、Linux `$XDG_DATA_HOME` 等）。
    // **不再**回退到 `"."`：从开始菜单启动时当前目录是 System32，写不进去，
    // 而学生完全看不出发生了什么。宁可明确返回 None、由调用方提示「不会落盘」。
    let dir = crate::paths::user_data_dir()?.join("answers");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(name))
}

/// 答题卡文件名。
///
/// **必须带上试卷指纹**：同一学生同一场次在不同包里都叫 `answers-<学号>-<场次>.eea`，
/// 老师在同一台机器上试开第二份包就会把学生的真实答案覆盖掉（实测：第二份包
/// 会把第一份挤成 `.bak`，第三份再把 `.bak` 顶掉——真的会丢数据）。
fn answer_sheet_file_name(student_id: u64, session_id: u32, paper_fingerprint: &str) -> String {
    let short = paper_fingerprint.get(..8).unwrap_or(paper_fingerprint);
    format!("answers-{student_id}-{session_id}-{short}.eea")
}

/// 备份失败时写入的 `*.eea.recovered*`；下次启动必须优先尝试它，
/// 否则原卡损坏会让学生再次得到空卡。
///
/// 命名规则（见 `poll` 里的备份分支）：`name.eea.recovered` 是第 0 份，
/// 之后递增成 `.recovered.1`、`.recovered.2`……**序号越大越新**。
/// 因此恢复必须取序号最大的那份：旧实现 `sort()` 后取第一个（字典序最小），
/// 恰好是最旧的一份——学生最近一轮作答被永久忽略，后续还会继续写进旧文件。
fn find_recovered_sheet(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let dir = path.parent()?;
    let name = path.file_name()?.to_string_lossy();
    let prefix = format!("{name}.recovered");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter_map(|p| {
            let seq = recovered_seq(p.file_name()?.to_string_lossy().as_ref(), &prefix)?;
            Some((seq, p))
        })
        .max_by(|(a_seq, a_path), (b_seq, b_path)| {
            // 先比序号，再比文件名（极少见的并列时保证结果稳定）。
            a_seq
                .cmp(b_seq)
                .then_with(|| a_path.as_os_str().cmp(b_path.as_os_str()))
        })
        .map(|(_, p)| p)
}

/// 从 `answers-….eea.recovered[.N]` 里解出序号：无后缀 = 0，`.N` = N。
///
/// 只接受纯数字后缀，避免把 `…recovered.bak` 之类误当成有效备份。
fn recovered_seq(file_name: &str, prefix: &str) -> Option<u32> {
    let rest = file_name.strip_prefix(prefix)?;
    if rest.is_empty() {
        return Some(0);
    }
    let digits = rest.strip_prefix('.')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// 把旧命名（无指纹段）的答题卡迁移到新名字。
///
/// 为什么不能"不迁移直接读旧文件"：旧文件会永远躺在磁盘上，而新版本按新名字
/// 找，学生升级客户端后作答会被当成"没有答题卡"。
fn migrate_legacy_sheet(new_path: &std::path::Path, legacy_path: &std::path::Path) {
    if !new_path.exists() && legacy_path.exists() {
        let _ = std::fs::rename(legacy_path, new_path);
    }
}

/// 目录可写探测：写一个探针文件再删掉。
fn is_writable(dir: &std::path::Path) -> bool {
    let probe = dir.join(".ees-write-probe");
    match std::fs::write(&probe, b"x") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

impl ExamApp {
    /// 进入「已交卷 / 到点收卷」页时自动复制答题卡完整路径并在资源管理器里选中。
    ///
    /// 只在 `frozen && durable && 文件在盘上` 时动作，且**只做一次**（`post_submit_revealed`
    /// 闸门）。未冻结（含超限拒绝冻结）、未 durable 落盘都不动作：前者页面上根本没有
    /// 路径区块，后者路径只是"打算写到这里"。
    fn maybe_auto_reveal(&mut self, ctx: &egui::Context, frozen: bool, durable: bool) {
        let Some(path) = self.sheet_path.clone() else {
            // 没有可写路径（`answer_sheet_path` 返回 None）：页面已有红字告警，不重复弹错。
            return;
        };
        let decision = auto_reveal_decision(
            self.post_submit_revealed,
            frozen,
            durable,
            true,
            path.is_file(),
            auto_reveal_supported(),
        );
        // 先过一次性闸门：第一次才置位并返回 true；第二次/条件不满足直接返回。
        let mut revealed = self.post_submit_revealed;
        if !mark_auto_reveal_decision(&mut revealed, decision) {
            return;
        }
        self.post_submit_revealed = revealed;
        match decision {
            // 文件缺失的告警由提交路径区块（submitted_path_state 的 MissingFile 分支）
            // 按实时查盘结果显示，不能塞进可被「复制路径」清空的 folder_error。
            AutoRevealDecision::MissingFile => {
                write_reveal_log(&path, "auto reveal: file missing");
                // C-P3-5：记下「本次是文件缺失」，学生点「重试保存」把文件补出来后
                // 要重新触发一次自动定位（一次性闸门此时已置位）。
                self.auto_reveal_missing = true;
                // 让下一帧立刻画上“文件不在预期位置”的红字，不等 1s 周期重绘。
                ctx.request_repaint();
            }
            AutoRevealDecision::Reveal => {
                ctx.copy_text(path.display().to_string());
                self.copy_notice = Some(COPY_PATH_OK.to_string());
                // C-P3-6：写下「这张卡已自动定位过」标记，重启不再重复弹窗/覆盖剪贴板。
                remember_reveal_marker(&path);
                self.start_reveal(path);
            }
            AutoRevealDecision::Wait => unreachable!("Wait 已被一次性闸门拦截"),
        }
    }

    /// 启动后台线程「打开答题卡所在文件夹并选中文件」。
    ///
    /// 同一时刻只允许一个在途请求：连点按钮不该起来一堆线程/资源管理器窗口，
    /// 更不能在 Shell 卡死时每点一次就再起一个永不返回的线程（P2）。
    /// 用 mpsc 回传结果（和登录/解锁同一模式），不要为了一行错误加锁。
    fn start_reveal(&mut self, path: std::path::PathBuf) {
        // 已进入终态（超时/后台线程异常退出）：不再自动重试，也不再起新线程。
        // 每张卡只尝试一次；学生改用「复制路径」手动打开（按钮本身仍可用）。
        if self.reveal_abandoned {
            self.folder_error = Some(format!(
                "「打开文件夹」上次已超时放弃（资源管理器可能无响应）；\
                 请点「复制路径」后手动打开：{}",
                path.display()
            ));
            return;
        }
        if self.reveal_rx.is_some() {
            let waited = self.reveal_started.map(|t| t.elapsed());
            self.folder_error = Some(if reveal_request_allowed(true, waited) {
                // 已超过超时阈值：poll_reveal 下一帧会把它置为"已放弃"。
                "打开文件夹仍在等待资源管理器响应；可点「复制路径」后手动打开".to_string()
            } else {
                // 旧实现只吞掉点击，学生不知道点了有没有生效（C-P3-5）。
                "正在打开文件夹，请稍候".to_string()
            });
            return;
        }
        self.folder_error = None;
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        let spawned = std::thread::Builder::new()
            .name("reveal-sheet".into())
            .spawn(move || {
                let result = reveal_blocking(path.clone());
                // 诊断：把尝试/结果/耗时写进 EES_DEBUG_REVEAL 指定文件（仅 debug 构建编译生效）。
                #[cfg(debug_assertions)]
                diag_reveal(&path, &result, started.elapsed());
                let _ = tx.send(result);
            });
        match spawned {
            Ok(handle) => {
                self.reveal_started = Some(started);
                self.reveal_rx = Some(rx);
                // 保存句柄：线程结束后 join 回收（on_frame 的 poll_reveal 会做）。
                self.reveal_handle = Some(handle);
            }
            Err(e) => {
                // 起线程都失败（极端资源不足）：直接给可行动文案，别让按钮看起来没反应。
                self.reveal_started = None;
                self.folder_error = Some(format!(
                    "无法启动「打开所在文件夹」的后台任务：{e}；请点「复制路径」后手动打开"
                ));
            }
        }
    }

    /// 回收已经结束的后台线程句柄（不阻塞：`is_finished()` 为真才 join）。
    ///
    /// 旧实现直接丢掉 `reveal_rx`，线程句柄无人回收；Shell 卡死时每 5 秒可再起
    /// 一个永不返回的线程（P2）。现在完成即 join，卡死的最多每张卡一个。
    fn reap_reveal_thread(&mut self) {
        reap_finished_thread(&mut self.reveal_handle);
    }

    /// 每帧轮询后台「打开文件夹」的结果（渲染前调用）。
    fn poll_reveal(&mut self, ctx: &egui::Context) {
        self.reap_reveal_thread();
        let Some(rx) = &self.reveal_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(())) => {
                // 成功（含"选中失败但目录已打开"的降级）：清掉旧错误，别让学生以为还失败。
                self.folder_error = None;
                self.reveal_rx = None;
                self.reveal_started = None;
            }
            Ok(Err(e)) => {
                // 一次明确的失败结果（不是卡死）：如实显示，允许学生再点一次。
                self.folder_error = Some(e);
                self.reveal_rx = None;
                self.reveal_started = None;
            }
            Err(TryRecvError::Empty) => {
                match reveal_wait_action(self.reveal_started.map(|t| t.elapsed())) {
                    RevealWait::Poll => {
                        // 后台线程完成时没有输入事件：不主动请求重绘会一直停在旧状态。
                        ctx.request_repaint_after(Duration::from_millis(100));
                    }
                    RevealWait::Abandon => {
                        // P2：进入「已放弃」终态——丢弃 receiver（线程完成时 send 失败不影响），
                        // **停止 100ms 重绘**、不再自动重试。线程句柄保留，完成时由
                        // reap_reveal_thread 回收（不再产生新的高频重绘）。
                        self.reveal_rx = None;
                        self.reveal_started = None;
                        self.reveal_abandoned = true;
                        self.folder_error = Some(
                            "打开文件夹已超时，已放弃自动定位；请点「复制路径」后手动打开"
                                .to_string(),
                        );
                        // 让这条终态提示立刻画上一帧，之后不再请求重绘。
                        ctx.request_repaint();
                    }
                }
            }
            Err(TryRecvError::Disconnected) => {
                // 后台线程没送回结果就退出了（panic/被系统终止）：同样进入终态，
                // 避免反复重试一个已经死掉的路径。
                self.folder_error =
                    Some("打开文件夹的后台任务异常退出；请点「复制路径」后手动打开".to_string());
                self.reveal_rx = None;
                self.reveal_started = None;
                self.reveal_abandoned = true;
                ctx.request_repaint();
            }
        }
    }

    /// 防抖保存：改动后 400ms 落盘；已交卷的卡立即落盘。
    fn maybe_save_sheet(&mut self) {
        if !self.sheet_dirty {
            return;
        }
        let submitted = self.sheet.as_ref().is_some_and(|s| s.submitted);
        if !submitted && self.last_edit.elapsed() < Duration::from_millis(400) {
            return;
        }
        self.save_sheet_now();
    }

    /// 点「退出考试」：尝试保存；返回 `true` = 已 durable 落盘，允许关窗（P1）。
    ///
    /// 失败时**不关窗**，把原因写进 `CloseGuard.exit_failure` 供确认框显示。
    /// 旧实现只 `save_sheet_now()` 就无条件 `Close`：磁盘满/目录只读/U 盘拔出时，
    /// 对话框承诺的"会保存到答题卡"没有兑现，学生却已经关了窗口。
    fn try_save_before_exit(&mut self) -> bool {
        self.save_sheet_now();
        let path_present = matches!(self.stage, Stage::Paper(_)) && self.sheet_path.is_some();
        match exit_after_save_decision(path_present, self.sheet_dirty, self.save_error.as_deref()) {
            Ok(()) => true,
            Err(reason) => {
                self.close_guard.block_exit(reason);
                false
            }
        }
    }

    /// 立即把答题卡加密写盘。
    fn save_sheet_now(&mut self) {
        let (k_manifest, path) = match (&self.stage, &self.sheet_path) {
            (Stage::Paper(u), Some(p)) => (u.k_manifest, p.clone()),
            _ => {
                // 没有可写目录（见 `answer_sheet_path`）：已经提示过，别再每帧重试，
                // 否则界面会无限重绘、CPU 一直转。
                self.sheet_dirty = false;
                self.last_save_durable = false;
                // 没有答题卡落盘路径时**不写账本**（submission_ledger::write_record
                // 会跳过）：先把学生拦住而卡根本不在盘上，只会让他既交不了也改不了。
                self.flush_submission_ledger();
                return;
            }
        };
        let Some(sheet) = self.sheet.as_ref() else {
            return;
        };
        let sealed = match common::answer_sheet::seal(&k_manifest, sheet) {
            Ok(b) => b,
            Err(e) => {
                self.last_save_durable = false;
                self.save_error = Some(format!("答题卡加密失败：{e}"));
                return;
            }
        };
        // 交卷那一份必须真正落盘（断电也要在）；自动保存不 fsync，见 write_atomic 的注释。
        match common::answer_sheet::write_atomic(&path, &sealed, sheet.submitted) {
            Ok(()) => {
                self.sheet_dirty = false;
                self.save_error = None;
                if sheet.submitted {
                    // 交卷那份是 durable 写：只有它成功，交卷页才敢说「已保存到」。
                    self.last_save_durable = true;
                    // C-P3-5：自动定位曾因「文件缺失」告警过，现在重试保存把文件补出来了
                    // → 重新打开一次性闸门，让本帧随后的 maybe_auto_reveal 再定位一次。
                    if self.auto_reveal_missing {
                        self.auto_reveal_missing = false;
                        self.post_submit_revealed = false;
                    }
                }
                // #4：答题卡落盘成功之后才写提交账本——账本用来拦"删卡重考"，
                // 若卡都没写成功就先写账本，会把没真正交成的学生永久拦在门外。
                self.flush_submission_ledger();
            }
            Err(e) => {
                // 保存失败必须让学生/监考看见：静默失败等于答题卡丢了
                self.last_save_durable = false;
                self.save_error = Some(format!("保存答题卡失败：{e}\n路径：{}", path.display()));
            }
        }
    }

    /// 交卷成功后写提交账本（#4「一机一次提交」）。best-effort，不阻断交卷。
    ///
    /// 分类处理（#5）：
    /// - 用户数据目录或注册表至少一处成功 → 正常；
    /// - 只有答题卡同目录隐藏文件成功 → **常驻告警**（删卡后重启可能还能再考）；
    /// - 全部失败 → 常驻告警（原来只写 `save_error`，会被下次保存成功清空）；
    /// - 没有答题卡路径 → `write_record` 直接跳过（不写账本）。
    fn flush_submission_ledger(&mut self) {
        if !self.ledger_pending {
            return;
        }
        let Some((k_manifest, student, session, fingerprint, at)) = ({
            match (&self.stage, &self.sheet) {
                (Stage::Paper(u), Some(sheet)) if sheet.submitted => Some((
                    u.k_manifest,
                    u.student_id,
                    u.session_id,
                    u.paper.fingerprint(),
                    sheet
                        .submitted_unix
                        .unwrap_or_else(|| now_or_wall_clock(None)),
                )),
                _ => None,
            }
        }) else {
            return;
        };
        // 只尝试一次：失败也置回 false，避免每帧重复写盘/重复告警。
        self.ledger_pending = false;
        let paths = crate::submission_ledger::LedgerPaths::for_machine(
            self.sheet_path.as_deref().and_then(std::path::Path::parent),
        );
        let record =
            crate::submission_ledger::SubmissionRecord::new(student, session, &fingerprint, at);
        let report = crate::submission_ledger::write_record(&k_manifest, &record, &paths);
        if report.skipped_no_sheet {
            // 无卡可保护：不写账本，也不额外弹告警（交卷页已有「答题卡未落盘」红字）。
            eprintln!("提交账本未写：{}", report.errors.join("；"));
            return;
        }
        if report.any_written() {
            eprintln!(
                "提交账本写入 {} 处：{}",
                report.written.len(),
                report.written.join("；")
            );
        }
        match ledger_warning(&report) {
            // 用户数据目录或注册表至少一处成功：重启/删卡后仍能拦住，清除旧告警。
            None => self.ledger_error = None,
            // 常驻告警放独立字段：答题卡下次保存成功会清空 `save_error`，不能把这条抹掉。
            Some(msg) => {
                self.ledger_error = Some(msg.clone());
                self.save_error = Some(match self.save_error.take() {
                    Some(prev) => format!("{prev}\n{msg}"),
                    None => msg,
                });
            }
        }
    }
}

/// 提交账本写入结果 → 界面上的**常驻**告警文案（`None` = 正常）。
///
/// 抽成纯函数便于单测（不用起 GUI）：只有「用户数据目录/注册表全失败」或
/// 「只写了删卡即消失的隐藏文件」才需要常驻告警；durable 成功绝不能误报。
fn ledger_warning(report: &crate::submission_ledger::WriteReport) -> Option<String> {
    if report.skipped_no_sheet || report.durable_ok() || !report.needs_persistent_warning() {
        return None;
    }
    let detail = if report.errors.is_empty() {
        "（无错误详情）".to_string()
    } else {
        report.errors.join("；")
    };
    Some(if report.hidden_only {
        format!(
            "⚠ 提交账本只写入了答题卡同目录的隐藏文件（用户数据目录/注册表不可用）：\
             学生删掉答题卡后重启可能可以再次作答，请告知监考。原因：{detail}"
        )
    } else {
        format!("⚠ 提交账本三处都没写成功（重启后本机可能还能再次作答，请告知监考）：{detail}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_sheet_name_includes_paper_fingerprint() {
        let a = answer_sheet_file_name(2, 1, "91d7055714f35f870b8790ff3a19a20f");
        let b = answer_sheet_file_name(2, 1, "ffffffffffffffffffffffffffffffff");
        assert_eq!(a, "answers-2-1-91d70557.eea");
        assert_ne!(a, b, "不同试卷必须落到不同文件，否则会互相覆盖");
    }

    #[test]
    fn answer_sheet_name_tolerates_short_fingerprint() {
        let name = answer_sheet_file_name(2, 1, "abc");
        assert_eq!(name, "answers-2-1-abc.eea");
    }

    #[test]
    fn essay_value_trims_blank_and_rejects_over_limit() {
        assert_eq!(essay_value("   \n\t "), Ok(None));
        assert_eq!(essay_value("我的回答"), Ok(Some("我的回答".to_string())));

        // 超限**拒绝保存**而不是静默截断：报错要说明当前字数、上限与下一步。
        let long = "字".repeat(ESSAY_MAX_CHARS + 10);
        let err = essay_value(&long).expect_err("超 5000 字符必须拒绝保存");
        assert!(
            err.contains(&format!("{} 字符", ESSAY_MAX_CHARS + 10)),
            "{err}"
        );
        assert!(err.contains("超过 5000 字符上限"), "{err}");
        assert!(err.contains("未保存"), "{err}");
        assert!(err.contains("删减"), "{err}");

        // 恰好 5000 字符仍然可以保存（边界不能误伤）。
        let exact = "字".repeat(ESSAY_MAX_CHARS);
        assert_eq!(
            essay_value(&exact),
            Ok(Some(exact.clone())),
            "恰好 {ESSAY_MAX_CHARS} 字符应可保存"
        );
    }

    /// C-P2-5 / P3：计数必须显示 `N/5000`；恰好 5000 说「已达上限」（不是"超出"），
    /// 只有真的超过才说「超出部分不会保存」。
    #[test]
    fn essay_counter_shows_limit_and_warns_at_cap() {
        let below = essay_counter_text(12);
        assert_eq!(below, "12/5000 字符");
        assert!(!essay_at_limit(12));

        let at = essay_counter_text(ESSAY_MAX_CHARS);
        assert!(at.starts_with("5000/5000 字符"), "{at}");
        assert!(at.contains("已达上限"), "{at}");
        assert!(
            !at.contains("超出部分不会保存"),
            "恰好 5000 并没有超出，措辞不能误导：{at}"
        );
        assert!(essay_at_limit(ESSAY_MAX_CHARS));

        let over = essay_counter_text(ESSAY_MAX_CHARS + 10);
        assert!(over.starts_with("5010/5000 字符"), "{over}");
        assert!(over.contains("已超过上限"), "{over}");
        assert!(over.contains("超出部分不会保存"), "{over}");
    }

    /// P3：`char_limit` 对粘贴是静默截断，必须在粘贴当帧说明被截断了多少。
    #[test]
    fn essay_paste_over_limit_reports_truncation() {
        let paste = |n: usize| vec![egui::Event::Paste("字".repeat(n))];
        // 4000 + 6000 > 5000：截断 5000 字（只保留前 5000）。
        let notice =
            paste_notice_for_frame(false, true, &paste(6000), 4000).expect("超限粘贴必须给提示");
        assert!(notice.contains("已截断 5000 字符"), "{notice}");
        assert!(notice.contains("5000 字符"), "{notice}");

        // 空白粘贴不提示；预算内不提示。
        assert!(paste_notice_for_frame(false, true, &[], 100).is_none());
        assert!(paste_notice_for_frame(false, true, &paste(2000), 1000).is_none());
        // 未聚焦 / 代码编辑器：不提示（粘贴不一定落在这个输入框）。
        assert!(paste_notice_for_frame(false, false, &paste(6000), 0).is_none());
        assert!(paste_notice_for_frame(true, true, &paste(6000), 0).is_none());

        // 纯函数边界：0 粘贴、恰好到上限都不算截断。
        assert!(paste_truncation_notice(0, 0, ESSAY_MAX_CHARS).is_none());
        assert!(paste_truncation_notice(4000, 1000, ESSAY_MAX_CHARS).is_none());
        assert!(paste_truncation_notice(5000, 1, ESSAY_MAX_CHARS).is_some());
    }

    /// C-P2-5：输入框本身要设 `char_limit`（防止粘贴超长内容"看起来都在、实际只存前 5000"）。
    #[test]
    fn essay_input_is_char_limited() {
        let item = common::picker::PaperItem {
            id: "e1".into(),
            qtype: "essay".into(),
            stem: "请简述".into(),
            options: vec![],
            body: common::model::QuestionBody::Text,
            code_languages: Vec::new(),
            samples: Vec::new(),
            score: 10,
        };
        let mut sheet = common::answer_sheet::AnswerSheet {
            version: 1,
            student_id: 1,
            session_id: 1,
            paper_fingerprint: "0".repeat(64),
            qids: vec!["e1".into()],
            answers: vec![None],
            updated_unix: 0,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        let ctx = egui::Context::default();
        let mut build = |ui: &mut egui::Ui| {
            let _ = render_answer_inputs(ui, &item, &mut sheet, 0, true, 0);
        };
        let output = run_ui_frame(&ctx, vec![], &mut build);
        let text = collect_text(&output);
        assert!(
            text.contains("0/5000 字符"),
            "问答计数必须显示 N/5000：{text}"
        );
        assert!(
            text.contains("上限 5000 字符"),
            "输入框提示必须写明上限：{text}"
        );
    }

    #[test]
    fn code_value_preserves_indentation_and_trailing_spaces() {
        let code = "def f():\n\treturn 1  \n";
        assert_eq!(code_value(code), Ok(Some(code.to_string())));
        assert_eq!(
            code_value("a\r\n\tb  \r\n"),
            Ok(Some("a\r\n\tb  \r\n".to_string()))
        );
        assert_eq!(code_value(""), Ok(None));
        assert_eq!(code_value(" \n\t "), Ok(None), "纯空白代码视为未作答");
        let max = "x".repeat(crate::code_editor::CODE_MAX_BYTES);
        assert!(code_value(&max).is_ok(), "1 MiB 边界内必须接受");
        let too_long = "x".repeat(crate::code_editor::CODE_MAX_BYTES + 1);
        assert!(code_value(&too_long).is_err(), "超过 1 MiB 必须拒绝");
    }

    #[test]
    fn code_input_renders_without_panic_and_keeps_answer() {
        let item = common::picker::PaperItem {
            id: "c1".into(),
            qtype: "code".into(),
            stem: "请实现".into(),
            options: vec![],
            code_languages: Vec::new(),
            samples: Vec::new(),
            body: common::model::QuestionBody::Text,
            score: 10,
        };
        let code = "def f():\n\treturn 1  \n";
        let mut sheet = common::answer_sheet::AnswerSheet {
            version: 1,
            student_id: 1,
            session_id: 1,
            paper_fingerprint: "0".repeat(64),
            qids: vec!["c1".into()],
            answers: vec![Some(code.to_string())],
            updated_unix: 0,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                render_answer_inputs(ui, &item, &mut sheet, 0, true, 0);
            });
        });
        assert_eq!(sheet.answers[0].as_deref(), Some(code));
    }

    fn run_code_editor_frame(
        ctx: &egui::Context,
        text: &mut String,
        events: Vec<egui::Event>,
        focus: bool,
    ) -> egui::Rect {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut rect = egui::Rect::NOTHING;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if focus {
                    let id = egui::Id::new(("answer_editor", 0));
                    ui.memory_mut(|m| m.request_focus(id));
                }
                rect = crate::code_editor::render_code_editor(ui, text, true, 0, &[], None, "")
                    .response
                    .rect;
            });
        });
        rect
    }

    #[test]
    fn code_input_accepts_paste_event() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        run_code_editor_frame(&ctx, &mut text, vec![], true);
        let code = "def f():\n\treturn 1  \n";
        run_code_editor_frame(
            &ctx,
            &mut text,
            vec![egui::Event::Paste(code.to_string())],
            false,
        );
        assert_eq!(text, code, "Event::Paste 必须原样进入 code 输入框");
    }

    #[test]
    fn code_input_paste_preserves_crlf() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        run_code_editor_frame(&ctx, &mut text, vec![], true);
        let code = "def f():\r\n\treturn 1  \r\n";
        run_code_editor_frame(
            &ctx,
            &mut text,
            vec![egui::Event::Paste(code.to_string())],
            false,
        );
        assert_eq!(text, code, "粘贴 CRLF 代码不能丢失行尾格式");
    }

    #[test]
    fn code_input_accepts_ime_commit() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        run_code_editor_frame(&ctx, &mut text, vec![], true);
        run_code_editor_frame(
            &ctx,
            &mut text,
            vec![egui::Event::Ime(egui::ImeEvent::Enabled)],
            false,
        );
        run_code_editor_frame(
            &ctx,
            &mut text,
            vec![egui::Event::Ime(egui::ImeEvent::Commit("中文".into()))],
            false,
        );
        assert!(text.contains("中文"), "IME Commit 必须进入 code 输入框");
    }

    #[test]
    fn code_input_replaces_selection_with_text() {
        let ctx = egui::Context::default();
        let mut text = "abcdef".to_string();
        run_code_editor_frame(&ctx, &mut text, vec![], true);
        run_code_editor_frame(
            &ctx,
            &mut text,
            vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    command: true,
                    ..Default::default()
                },
            }],
            false,
        );
        run_code_editor_frame(&ctx, &mut text, vec![egui::Event::Text("XY".into())], false);
        assert_eq!(text, "XY", "Ctrl+A 后输入应替换选中文本");
    }

    fn divider_test_item(id: &str) -> common::picker::PaperItem {
        common::picker::PaperItem {
            id: id.to_string(),
            qtype: "essay".to_string(),
            stem: format!("题目 {id}"),
            options: Vec::new(),
            body: common::model::QuestionBody::Text,
            code_languages: Vec::new(),
            samples: Vec::new(),
            score: 2,
        }
    }

    fn divider_test_paper(sections: usize, items_per_section: usize) -> common::picker::Paper {
        let mut paper = common::picker::Paper {
            student_id: 1,
            session_id: 1,
            sections: Vec::new(),
        };
        for s in 0..sections {
            let items = (0..items_per_section)
                .map(|i| divider_test_item(&format!("s{s}i{i}")))
                .collect();
            paper.sections.push(common::picker::PaperSection {
                exam_id: format!("sec{s}"),
                title: format!("第{}大题", s + 1),
                items,
                parts: Vec::new(),
            });
        }
        paper
    }

    /// 渲染一份测试卷，收集所有"分隔线颜色"的线段（不含状态栏等其他线）。
    fn divider_strokes(sections: usize, items_per_section: usize) -> Vec<f32> {
        let paper = divider_test_paper(sections, items_per_section);
        let mut sheet = common::answer_sheet::AnswerSheet::from_paper(&paper, 1, 1, 0);
        let unlocked = workflow::Unlocked {
            student_id: 1,
            session_id: 1,
            start: "2026-01-01T09:00:00+08:00".to_string(),
            end: "2026-01-01T11:00:00+08:00".to_string(),
            end_unix: 0,
            net: None,
            paper,
            key_source: workflow::KeySource::Package,
            k_manifest: [0u8; 32],
            student_review: common::model::StudentReviewPolicy::None,
            capture_guard: true,
        };
        let mut nav = crate::nav::NavState::default();
        let mut confirm_at: Option<Instant> = None;
        let ctx = egui::Context::default();
        // 视口要足够大：内容被滚动区裁剪后，线段会从 shapes 里消失，
        // 数量断言会随字体/DPI 变化而误报。
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1200.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_paper(
                    ui,
                    &unlocked,
                    &mut nav,
                    None,
                    &mut sheet,
                    true,
                    &mut confirm_at,
                    Instant::now(),
                    0,
                    0,
                );
            });
        });
        let divider = divider_color(&egui::Visuals::dark());
        output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::LineSegment { stroke, .. } => match &stroke.color {
                    egui::epaint::ColorMode::Solid(c) if *c == divider => Some(stroke.width),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn divider_line_count(sections: usize, items_per_section: usize) -> usize {
        divider_strokes(sections, items_per_section).len()
    }

    #[test]
    fn samples_render_input_and_output_boxes() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let samples = [
            common::model::QuestionSample {
                input: "3".to_string(),
                output: "*\n**\n***".to_string(),
            },
            common::model::QuestionSample {
                input: String::new(),
                output: "EMPTY".to_string(),
            },
        ];
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                render_samples(ui, &samples);
            });
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "示例 1"),
            "缺少示例编号：{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("**")),
            "输出内容被改坏：{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "（空）"),
            "空输入应有占位符：{texts:?}"
        );
    }

    #[test]
    fn question_id_is_sanitized_and_capped() {
        assert_eq!(display_question_id("q\n1"), "q_1");
        assert_eq!(display_question_id("q\u{202e}1"), "q_1");
        let long = "x".repeat(50);
        let shown = display_question_id(&long);
        assert_eq!(shown.chars().count(), 41);
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn question_header_shows_bank_id() {
        let mut paper = divider_test_paper(1, 1);
        paper.sections[0].items[0].id = "S2-B13".to_string();
        let mut sheet = common::answer_sheet::AnswerSheet::from_paper(&paper, 1, 1, 0);
        let unlocked = workflow::Unlocked {
            student_id: 1,
            session_id: 1,
            start: "2026-01-01T09:00:00+08:00".to_string(),
            end: "2026-01-01T11:00:00+08:00".to_string(),
            end_unix: 0,
            net: None,
            paper,
            key_source: workflow::KeySource::Package,
            k_manifest: [0u8; 32],
            student_review: common::model::StudentReviewPolicy::None,
            capture_guard: true,
        };
        let mut nav = crate::nav::NavState::default();
        let mut confirm_at: Option<Instant> = None;
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1200.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_paper(
                    ui,
                    &unlocked,
                    &mut nav,
                    None,
                    &mut sheet,
                    true,
                    &mut confirm_at,
                    Instant::now(),
                    0,
                    0,
                );
            });
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t == "#S2-B13"),
            "缺少题库编号：{texts:?}"
        );
    }

    #[test]
    fn question_divider_only_between_items_and_sections() {
        let base = divider_line_count(1, 1);
        assert_eq!(
            divider_line_count(1, 2),
            base + 1,
            "同一大题的两道题之间应正好多一条线"
        );
        assert_eq!(
            divider_line_count(2, 1),
            base + 1,
            "两个大题之间应正好多一条线"
        );
        assert_eq!(
            divider_line_count(2, 2),
            base + 3,
            "两个大题各两题：大题间 1 条 + 每大题内部 1 条，共 3 条"
        );
    }

    #[test]
    fn section_divider_is_thicker_than_question_divider() {
        let section = divider_strokes(2, 1);
        assert_eq!(section.len(), 1, "两个大题之间应只有一条分隔线");
        assert!(
            section[0] >= 1.5,
            "大题分隔线要比小题粗，实测 {}",
            section[0]
        );

        let question = divider_strokes(1, 2);
        assert_eq!(question.len(), 1);
        assert!(
            question[0] <= 1.1,
            "小题分隔线保持 1px，实测 {}",
            question[0]
        );
    }

    #[test]
    fn divider_color_has_visible_contrast() {
        for visuals in [egui::Visuals::dark(), egui::Visuals::light()] {
            let line = divider_color(&visuals);
            let bg = visuals.panel_fill;
            let delta = (line.r() as i32 - bg.r() as i32).abs();
            assert!(
                delta >= 45,
                "分隔线与背景对比度不足：line={line:?} bg={bg:?} delta={delta}"
            );
        }
    }

    #[test]
    fn question_divider_draws_line_and_adds_space() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };
        let mut before = 0.0_f32;
        let mut after = 0.0_f32;
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                before = ui.cursor().top();
                question_divider(ui);
                after = ui.cursor().top();
            });
        });
        let lines = output
            .shapes
            .iter()
            .filter(|s| matches!(s.shape, egui::Shape::LineSegment { .. }))
            .count();
        assert!(lines >= 1, "小题分隔必须画出一条线");
        assert!(
            after - before >= 20.0,
            "分隔线上下要留出间距，实测 {}",
            after - before
        );
    }

    #[test]
    fn code_input_accepts_text_event() {
        let item = common::picker::PaperItem {
            id: "c1".into(),
            qtype: "code".into(),
            stem: "请实现".into(),
            options: vec![],
            code_languages: Vec::new(),
            samples: Vec::new(),
            body: common::model::QuestionBody::Text,
            score: 10,
        };
        let mut sheet = common::answer_sheet::AnswerSheet {
            version: 1,
            student_id: 1,
            session_id: 1,
            paper_fingerprint: "0".repeat(64),
            qids: vec!["c1".into()],
            answers: vec![None],
            updated_unix: 0,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let id = egui::Id::new(("answer_editor", 0));
                ui.memory_mut(|m| m.request_focus(id));
                render_answer_inputs(ui, &item, &mut sheet, 0, true, 0);
            });
        });
        let mut typed = input();
        typed.events.push(egui::Event::Text("abc".into()));
        let _ = ctx.run(typed, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                render_answer_inputs(ui, &item, &mut sheet, 0, true, 1);
            });
        });
        assert_eq!(
            sheet.answers[0].as_deref(),
            Some("abc"),
            "真实 TextEdit 输入应写入 code 答案"
        );
    }

    #[test]
    fn essay_stores_multiline_text_in_sheet() {
        let mut sheet = common::answer_sheet::AnswerSheet {
            version: 1,
            student_id: 1,
            session_id: 1,
            paper_fingerprint: "0".repeat(32),
            qids: vec!["e1".into()],
            answers: vec![None],
            updated_unix: 0,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        assert!(sheet.set_answer(
            0,
            essay_value("第一行\n第二行").expect("正常长度应可保存"),
            100
        ));
        assert_eq!(sheet.answers[0].as_deref(), Some("第一行\n第二行"));
        assert!(
            !sheet.set_answer(
                0,
                essay_value("第一行\n第二行").expect("正常长度应可保存"),
                101
            ),
            "同值不应重复写"
        );
    }

    /// 造一张带指定各题答案长度的答题卡（只用于上限判定）。
    fn answer_sheet_with(sizes: &[usize]) -> common::answer_sheet::AnswerSheet {
        common::answer_sheet::AnswerSheet {
            version: common::answer_sheet::VERSION,
            student_id: 1,
            session_id: 1,
            paper_fingerprint: "0".repeat(common::answer_sheet::FP_LEN),
            qids: (0..sizes.len()).map(|i| format!("q{i}")).collect(),
            answers: sizes.iter().map(|n| Some("x".repeat(*n))).collect(),
            updated_unix: 0,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        }
    }

    /// 整卡上限：恰好 16 MiB 放行，多 1 字节拒绝；改写同长度题目不算超限。
    ///
    /// 为什么必须在写入前判：旧实现先写内存、交卷落盘时 `validate` 才失败，
    /// 学生会「已交卷但磁盘上没有卡」，而且冻结后连删减都做不到。
    #[test]
    fn card_limit_allows_exactly_full_and_rejects_one_more() {
        const LIMIT: usize = common::answer_sheet::MAX_TOTAL_ANSWER_BYTES;
        let mut sheet = answer_sheet_with(&[LIMIT - 1, 0]);

        // 第 2 题再写 1 字节 → 总量恰好 LIMIT：放行
        assert!(
            !card_would_overflow(&sheet, 1, Some("x")),
            "恰好 16 MiB 应放行"
        );
        // 写 2 字节 → 超 1 字节：拒绝
        assert!(
            card_would_overflow(&sheet, 1, Some("xx")),
            "超 1 字节必须拒绝"
        );

        // 改写第 1 题为同样长度：总量不变，不该误判
        let same_len = "y".repeat(LIMIT - 1);
        assert!(
            !card_would_overflow(&sheet, 0, Some(&same_len)),
            "同长度改写不改变总量"
        );

        // 清空第 1 题后，第 2 题可以写满整个上限
        sheet.answers[0] = None;
        let full = "x".repeat(LIMIT);
        assert!(!card_would_overflow(&sheet, 1, Some(&full)));
    }

    /// 填空/改错也必须走「写入前判整卡上限」。
    ///
    /// 旧实现只守卫了问答题：填空题可以把卡撑过 16 MiB，自动保存时 `seal` 失败，
    /// 到点冻结后就变成「已交卷但磁盘上没有卡」，而且冻结后无法删减。
    #[test]
    fn fill_writes_are_limited_too() {
        const LIMIT: usize = common::answer_sheet::MAX_TOTAL_ANSWER_BYTES;
        // 第 1 题占掉「上限 - 32 字节」，只剩 32 字节空间给第 2 题。
        let mut sheet = answer_sheet_with(&[LIMIT - 32, 0]);

        // 编码后远超剩余 32 字节：必须拒写，原答案保持为空
        let too_big = common::answer_sheet::encode_parts(&["x".repeat(40)]);
        assert!(
            write_answer_checked(&mut sheet, 1, Some(too_big), 1).is_err(),
            "超限的填空必须被拒"
        );
        assert_eq!(
            sheet.answers[1].as_deref().unwrap_or(""),
            "",
            "被拒时不能写入内存（原答案必须保持为空）"
        );

        // 放得下的填空正常写入
        let small = common::answer_sheet::encode_parts(&["x".to_string()]);
        assert_eq!(
            write_answer_checked(&mut sheet, 1, Some(small), 1),
            Ok(true),
            "限内必须写入"
        );
        assert!(sheet.answers[1].is_some());
    }

    /// 到点自动收卷：超限时**不冻结**（否则「已冻结但磁盘上没有卡」），并给出监考提示。
    ///
    /// 为什么单独测：`update()` 里的收卷分支跑不起来（需要真实窗口与时钟），
    /// 所以把决策抽成 `expiry_action`；这里固定「超限 → 不冻结」与「正常 → 冻结」两条。
    #[test]
    fn expiry_does_not_freeze_an_oversized_sheet() {
        const LIMIT: usize = common::answer_sheet::MAX_TOTAL_ANSWER_BYTES;

        let over = answer_sheet_with(&[LIMIT + 1]);
        let (freeze, note) = expiry_action(&over);
        assert!(!freeze, "超限时不得冻结（冻结后既交不出去也改不了）");
        let note = note.expect("超限必须给出提示");
        assert!(note.contains("监考"), "提示要指向下一步：{note}");
        assert!(!over.submitted, "决策本身不应改状态");

        let ok = answer_sheet_with(&[16]);
        assert_eq!(expiry_action(&ok), (true, None), "正常卡到点必须冻结");
    }

    /// 交卷前硬校验：只有超限才拦，恰好用满放行。
    #[test]
    fn submit_blocked_only_when_over_limit() {
        const LIMIT: usize = common::answer_sheet::MAX_TOTAL_ANSWER_BYTES;
        let at_limit = answer_sheet_with(&[LIMIT]);
        assert_eq!(
            submit_blocked_reason(&at_limit),
            None,
            "恰好 16 MiB 可以交卷"
        );

        let over = answer_sheet_with(&[LIMIT + 1]);
        let msg = submit_blocked_reason(&over).expect("超限必须拦下");
        assert!(
            msg.contains("MiB") && msg.contains("未交卷"),
            "提示要说清原因与后果：{msg}"
        );
    }

    /// 被拒绝的交卷**不能**冻结答题卡：`submitted=true` 不可逆，学生会既改不回来、
    /// 也没有卡（`seal` 会因超限失败）。
    #[test]
    fn blocked_submit_does_not_freeze_the_sheet() {
        const LIMIT: usize = common::answer_sheet::MAX_TOTAL_ANSWER_BYTES;

        let mut over = answer_sheet_with(&[LIMIT + 1]);
        let err = try_submit(&mut over, 123, 0).expect_err("超限必须拒绝交卷");
        assert!(err.contains("未交卷"));
        assert!(
            !over.submitted,
            "被拒绝时绝不能置 submitted（否则学生改不回来、也没有卡）"
        );
        assert_eq!(over.submitted_unix, None);
        assert_eq!(over.focus_lost, 0, "被拒绝时也不能写切屏次数");

        let mut fit = answer_sheet_with(&[LIMIT]);
        try_submit(&mut fit, 123, 0).expect("恰好 16 MiB 可以交卷");
        assert!(fit.submitted);
        assert_eq!(fit.submitted_unix, Some(123), "交卷时间必须一并写入");
    }

    /// 交卷/到点收卷：切屏累计随冻结写进卡，交卷后不再覆盖（#3）。
    #[test]
    fn submit_freezes_focus_count_once() {
        let mut sheet = answer_sheet_with(&[2]);
        try_submit(&mut sheet, 123, 4).expect("正常卡可以交卷");
        assert!(sheet.submitted);
        assert_eq!(sheet.focus_lost, 4, "冻结时写入交卷那一刻的切屏次数");

        // 交卷后再触发冻结（例如到点收卷晚到一帧）不得改掉已冻结的值。
        freeze_sheet(&mut sheet, 999, 9);
        assert_eq!(sheet.submitted_unix, Some(123), "首次交卷时间不可被改写");
        assert_eq!(sheet.focus_lost, 4, "交卷后切屏次数不能再变");

        // 提交后不再计数（纯逻辑级：GUI 用 should_count_focus 当门闩）。
        let mut count = sheet.focus_lost;
        for focused in [false, true, false, true] {
            if should_count_focus(true, false, sheet.submitted) {
                count += u32::from(!focused);
            }
        }
        assert_eq!(count, 4, "提交后计数不得增长");
        assert!(!should_count_focus(true, false, true), "已交卷必须停止计数");
        assert!(!should_count_focus(true, true, false), "已结束必须停止计数");
        assert!(should_count_focus(true, false, false), "作答中必须计数");
        assert!(!should_count_focus(false, false, false), "非试卷阶段不计数");
    }

    /// 启动拦截决策：
    /// - 无卡 + 账本命中/损坏 → 拦截（原有行为）；
    /// - **恢复出的卡未交卷 + 账本命中 → 也要拦截**（#2 旧副本回滚，本轮新增）；
    /// - 恢复出的卡已交卷 → 放行走已交卷/回看页。
    #[test]
    fn blocked_page_when_ledger_hits_even_with_restored_unsubmitted_card() {
        use crate::submission_ledger::{LedgerState, SubmissionRecord};
        let found = LedgerState::Found(SubmissionRecord::new(1, 1, "ab", 5));
        // 没卡：三种账本状态。
        assert!(should_block_startup(false, &found), "无卡 + 有账本 → 拦截");
        assert!(
            should_block_startup(false, &LedgerState::Corrupted),
            "无卡 + 账本损坏 → 按 fail-closed 拦截"
        );
        assert!(
            !should_block_startup(false, &LedgerState::None),
            "无卡 + 无账本 → 正常开考"
        );
        // 有卡但未交卷：账本命中时仍要拦（旧副本回滚）。
        assert!(
            should_block_startup(false, &found),
            "恢复出未交卷旧副本 + 账本命中 → 必须拦截，不能继续作答"
        );
        assert!(
            should_block_startup(false, &LedgerState::Corrupted),
            "恢复出未交卷旧副本 + 账本损坏 → fail-closed 拦截"
        );
        assert!(
            !should_block_startup(false, &LedgerState::None),
            "恢复出未交卷旧副本 + 无账本 → 正常继续作答"
        );
        // 已交卷卡：走正常的已交卷/回看页，不拦。
        assert!(
            !should_block_startup(true, &found),
            "已交卷卡不能被账本拦成 Blocked"
        );
        assert!(!should_block_startup(true, &LedgerState::Corrupted));
    }

    /// 锁定页路径区块：durable 成功 → 正常路径 + 可复制/打开；
    /// 保存失败 → 红字「答题卡未落盘，立即举手」+ 重试，且禁用复制/打开。
    #[test]
    fn submitted_path_state_distinguishes_durable_and_failure() {
        let path = std::path::Path::new("D:/考试/answers-2021001-1-ab12cd34.eea");

        // durable 成功：正常展示。
        let ok = submitted_path_state(Some(path), true, true);
        assert_eq!(ok.title, "答题卡已保存到：");
        assert_eq!(ok.path.as_deref(), Some(path), "必须给完整路径");
        assert!(ok.show_actions, "成功时复制/打开可用");
        assert!(!ok.show_retry, "成功时不需要重试");
        assert!(!ok.danger);
        // 交卡指引必须来自 branding.json 单一来源（旧实现写死在 gui.rs 里，改发布流程时会漂移）。
        assert_eq!(
            ok.action,
            common::branding().answer_submit_hint,
            "交卡指引必须引用 branding().answer_submit_hint"
        );
        assert!(
            ok.action.contains('①') && ok.action.contains('②') && ok.action.contains('③'),
            "指引必须是 ①②③ 三步：{}",
            ok.action
        );
        // P1-6：文案必须中性——先给「按监考要求提交」的总口径，群链接是条件句，
        // 并且有现场交卡的兜底；不能把「打开 QQ 群」写成必经步骤。
        assert!(
            ok.action.contains("按监考要求"),
            "交卡指引必须给出「按监考要求」的总口径（不预设渠道）：{}",
            ok.action
        );
        assert!(
            ok.action.contains("如监考提供了") && ok.action.contains("现场交卡"),
            "群链接必须是条件句，且要有现场交卡的兜底：{}",
            ok.action
        );
        assert!(
            !ok.action.contains("打开 QQ 群"),
            "不得把「打开 QQ 群」写成交卡必经步骤：{}",
            ok.action
        );
        assert!(
            ok.action.contains("不要用 QQ 直接发文件"),
            "必须明确不要用 QQ 直接发文件：{}",
            ok.action
        );
        assert!(
            ok.action.contains("删除它会导致无法再次提交"),
            "必须写清删除后果：{}",
            ok.action
        );

        // 已 durable 但盘上文件消失：不能继续显示“已保存到”，不能允许复制/打开旧路径。
        let missing = submitted_path_state(Some(path), true, false);
        assert_eq!(missing.title, CARD_FILE_MISSING_WARNING);
        assert!(missing.title.contains("答题卡文件不在预期位置"));
        assert_eq!(
            missing.path.as_deref(),
            Some(path),
            "仍要把预期路径给监考看"
        );
        assert!(missing.danger, "文件缺失必须是红色告警");
        assert!(missing.show_retry, "文件缺失应允许重试保存重新写入");
        assert!(!missing.show_actions, "文件缺失时不能复制/打开旧路径");
        assert!(
            missing.action.contains("不要上传旧文件") && missing.action.contains("重试保存"),
            "文件缺失的处置要求必须说清不要上传旧文件 + 重试保存：{}",
            missing.action
        );

        // 写盘失败但知道期望路径：红字 + 重试，禁用复制/打开。
        let failed = submitted_path_state(Some(path), false, true);
        assert_eq!(failed.title, CARD_NOT_DURABLE_WARNING);
        assert!(CARD_NOT_DURABLE_WARNING.contains("答题卡未落盘"));
        assert!(CARD_NOT_DURABLE_WARNING.contains("举手"));
        assert_eq!(failed.path.as_deref(), Some(path));
        assert!(failed.show_retry, "失败分支必须有重试按钮");
        assert!(!failed.show_actions, "失败分支必须禁用复制/打开");
        assert!(failed.danger, "失败分支必须是红色告警");

        // 连路径都没有（没有可写目录）：仍然红字 + 重试，没有可复制的东西。
        let none = submitted_path_state(None, false, false);
        assert_eq!(none.title, CARD_NOT_DURABLE_WARNING);
        assert!(none.path.is_none());
        assert!(
            !none.show_retry,
            "没有可写目录时「重试保存」点了也不会有任何效果（死按钮，C-P3-3）"
        );
        assert!(!none.show_actions);
        assert!(none.danger);
    }

    /// #5：账本写入分类 → 界面常驻告警：只写隐藏文件必须告警，durable 成功不告警。
    #[test]
    fn ledger_warning_only_for_hidden_or_total_failure() {
        use crate::submission_ledger::WriteReport;
        // durable 成功（用户数据目录/注册表至少一处）：不告警。
        let ok = WriteReport {
            written: vec!["文件：x".into()],
            errors: vec![],
            durable_written: true,
            hidden_only: false,
            skipped_no_sheet: false,
        };
        assert!(ledger_warning(&ok).is_none());

        // 只写了答题卡同目录隐藏文件：删卡即消失，必须常驻告警。
        let hidden = WriteReport {
            written: vec!["文件：.submitted".into()],
            errors: vec!["文件：用户数据目录不可用".into()],
            durable_written: false,
            hidden_only: true,
            skipped_no_sheet: false,
        };
        let msg = ledger_warning(&hidden).expect("隐藏文件成功必须告警");
        assert!(msg.contains("隐藏文件"), "{msg}");
        assert!(msg.contains("删掉答题卡"), "{msg}");
        assert!(msg.contains("用户数据目录不可用"), "要带上原因：{msg}");

        // 三处全失败：必须告警。
        let failed = WriteReport {
            written: vec![],
            errors: vec!["磁盘满".into()],
            durable_written: false,
            hidden_only: false,
            skipped_no_sheet: false,
        };
        let msg = ledger_warning(&failed).expect("全失败必须告警");
        assert!(msg.contains("都没写成功"), "{msg}");
        assert!(msg.contains("磁盘满"), "要带上失败原因：{msg}");

        // 没有答题卡路径：不写账本，也不在账本面板重复告警（交卷页已有红字）。
        let skipped = WriteReport {
            written: vec![],
            errors: vec![],
            durable_written: false,
            hidden_only: false,
            skipped_no_sheet: true,
        };
        assert!(ledger_warning(&skipped).is_none());
    }

    /// 在 `target/` 下造一个真实存在的答题卡占位文件。
    ///
    /// 锁定页现在会实时查盘（防止 durable 成功但文件已被删除时仍显示“已保存到”），
    /// 测试若用不存在的路径，就会走进“文件缺失”分支——必须用真实文件。
    fn sheet_path_on_disk(tag: &str) -> std::path::PathBuf {
        let dir = std::path::Path::new("target").join("locked-page-fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("answers-2021001-1-ab12cd34-{tag}.eea"));
        std::fs::write(&path, b"fixture").unwrap();
        path
    }

    /// 从 egui 的渲染输出里收集所有文本（无头渲染测试用）。
    fn collect_text(output: &egui::FullOutput) -> String {
        fn walk(shape: &egui::Shape, out: &mut String) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push_str(text.galley.text());
                    out.push('\n');
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut text = String::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut text);
        }
        text
    }

    /// **无头渲染**失败分支：必须真的画出红字告警与「重试保存」按钮。
    ///
    /// 只断言纯函数不够：渲染路径漏掉参数/分支写错时界面照样是「已保存到」，
    /// 而学生在考场里只能看到界面。
    #[test]
    fn locked_failure_branch_renders_warning_and_retry_button() {
        let ctx = egui::Context::default();
        let path = sheet_path_on_disk("failure");
        let mut folder_error = None;
        let mut retry = false;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                retry = render_submitted_path_block(
                    ui,
                    Some(&path),
                    false,
                    &mut folder_error,
                    &mut None,
                    &mut None,
                );
            });
        });
        let text = collect_text(&output);
        assert!(
            text.contains(CARD_NOT_DURABLE_WARNING),
            "失败分支必须渲染红字「{CARD_NOT_DURABLE_WARNING}」，实际：{text}"
        );
        assert!(
            text.contains(RETRY_SAVE_LABEL),
            "失败分支必须渲染「{RETRY_SAVE_LABEL}」按钮，实际：{text}"
        );
        assert!(
            text.contains(&path.display().to_string()),
            "失败分支仍要显示期望路径，便于监考去找：{text}"
        );
        assert!(!retry, "没有点击时不应误报重试");

        // 成功分支：不能出现红字告警，且复制/打开可用（纯函数已断言 show_actions）。
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                retry = render_submitted_path_block(
                    ui,
                    Some(&path),
                    true,
                    &mut folder_error,
                    &mut None,
                    &mut None,
                );
            });
        });
        let text = collect_text(&output);
        assert!(
            text.contains("答题卡已保存到："),
            "成功分支必须显示保存路径：{text}"
        );
        assert!(!text.contains(CARD_NOT_DURABLE_WARNING));
    }

    /// #8 换目录恢复：期望路径没有卡时，从 exe 目录/用户数据目录按
    /// (学生, 场次, 指纹, 题目列表) 精确找回；指纹/学号/场次不符的卡不能恢复。
    #[test]
    fn restores_sheet_from_other_directory() {
        use common::answer_sheet::AnswerSheet;
        let root = std::path::Path::new("target").join("sheet-restore-dirs");
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home-answers");
        let other = root.join("other-dir");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let k_manifest = [0x42u8; 32];
        let paper_fp = "ab12cd34".repeat(8);
        let qids = vec!["q1".to_string(), "q2".to_string()];
        let make_sheet = |student: u64, session: u32, fp: &str| {
            let mut sheet = AnswerSheet {
                version: common::answer_sheet::VERSION,
                student_id: student,
                session_id: session,
                paper_fingerprint: fp.to_string(),
                qids: qids.clone(),
                answers: vec![Some("B".into()), None],
                updated_unix: 1,
                submitted: false,
                submitted_unix: None,
                chosen_code_languages: Default::default(),
                focus_lost: 0,
            };
            sheet.set_answer(0, Some("B".into()), 2);
            sheet
        };
        let name = answer_sheet_file_name(2021001, 1, &paper_fp);

        // 同名但指纹不同的卡：必须跳过。
        let wrong = other.join(&name);
        std::fs::write(
            &wrong,
            common::answer_sheet::seal(&k_manifest, &make_sheet(2021001, 1, &"ff".repeat(32)))
                .unwrap(),
        )
        .unwrap();
        assert!(
            find_restorable_sheet(
                std::slice::from_ref(&other),
                &name,
                &k_manifest,
                2021001,
                1,
                &paper_fp,
                &qids
            )
            .is_none(),
            "指纹不同的同名卡不能恢复"
        );

        // 用户数据目录里的正确卡：应能找到并解密。
        let good = home.join(&name);
        std::fs::write(
            &good,
            common::answer_sheet::seal(&k_manifest, &make_sheet(2021001, 1, &paper_fp)).unwrap(),
        )
        .unwrap();
        let found = find_restorable_sheet(
            &[other.clone(), home.clone()],
            &name,
            &k_manifest,
            2021001,
            1,
            &paper_fp,
            &qids,
        )
        .expect("换目录后应能从用户数据目录恢复");
        assert_eq!(found.0, good, "必须返回真正找到的完整路径");
        assert_eq!(found.1.answers[0].as_deref(), Some("B"), "答案必须完整恢复");
        assert!(!found.1.submitted);

        // 学号/场次不同的卡：不能恢复。
        assert!(
            find_restorable_sheet(
                std::slice::from_ref(&home),
                &name,
                &k_manifest,
                2021002,
                1,
                &paper_fp,
                &qids
            )
            .is_none(),
            "学号不同不能恢复"
        );

        // 旧命名（无指纹段）也兼容：换目录后旧客户端留下的卡不能丢。
        let legacy = other.join("answers-2021001-1.eea");
        std::fs::write(
            &legacy,
            common::answer_sheet::seal(&k_manifest, &make_sheet(2021001, 1, &paper_fp)).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&good).unwrap();
        assert!(
            find_restorable_sheet(
                std::slice::from_ref(&other),
                &name,
                &k_manifest,
                2021001,
                1,
                &paper_fp,
                &qids
            )
            .is_some(),
            "旧命名的同卷卡也应能恢复"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// P0/P1：换目录恢复也必须能读到 `.eea.recovered*` 备份（原卡损坏且备份失败时，
    /// 唯一的作答就在这个文件里；不扫它 → 学生会拿到空卡）。
    #[test]
    fn find_restorable_sheet_searches_recovered_backups() {
        use common::answer_sheet::AnswerSheet;
        let root = std::path::Path::new("target").join("restore-recovered-dirs");
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("other");
        std::fs::create_dir_all(&dir).unwrap();
        let k_manifest = [0x33u8; 32];
        let student = 2021007u64;
        let session = 4u32;
        let paper_fp = "cd34ef56".repeat(8);
        let qids = vec!["q1".to_string()];
        let sheet = AnswerSheet {
            version: common::answer_sheet::VERSION,
            student_id: student,
            session_id: session,
            paper_fingerprint: paper_fp.clone(),
            qids: qids.clone(),
            answers: vec![Some("C".into())],
            updated_unix: 9,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        let name = answer_sheet_file_name(student, session, &paper_fp);
        // 只有 .recovered 备份（主卡已经不存在），且序号 1 比 0 新。
        let rec0 = dir.join(format!("{name}.recovered"));
        let rec1 = dir.join(format!("{name}.recovered.1"));
        let mut older = sheet.clone();
        older.answers = vec![Some("OLD".into())];
        std::fs::write(
            &rec0,
            common::answer_sheet::seal(&k_manifest, &older).unwrap(),
        )
        .unwrap();
        std::fs::write(
            &rec1,
            common::answer_sheet::seal(&k_manifest, &sheet).unwrap(),
        )
        .unwrap();

        let found = find_restorable_sheet(
            std::slice::from_ref(&dir),
            &name,
            &k_manifest,
            student,
            session,
            &paper_fp,
            &qids,
        )
        .expect("换目录恢复必须能找到 .recovered 备份");
        assert_eq!(found.0, rec1, "必须取序号最大的（最新）备份");
        assert_eq!(
            found.1.answers[0].as_deref(),
            Some("C"),
            "必须是新备份里的作答"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // ------------------------------------------------ P0 / P1 / P2 回归

    /// P0 回归：原卡损坏、`.eea.recovered` 内有作答时，必须恢复出答案，
    /// 且恢复后的首次落盘不能把唯一幸存的 `.recovered` 覆盖成空卡。
    ///
    /// 两种真实触发条件都覆盖：
    /// - 原卡能改名备份（P0 实际丢数据的路径：chosen 指向 recovered 但答案被丢弃）；
    /// - 改名失败（杀软/共享占用，chosen 走 `.recovered.N`）。
    #[test]
    fn recovered_sheet_restores_answers_and_is_not_overwritten() {
        use common::answer_sheet::AnswerSheet;
        let root = std::path::Path::new("target").join("restore-recovered-regression");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let k_manifest = [0x5Au8; 32];
        let student = 2021001u64;
        let session = 3u32;
        let paper_fp = "ab12cd34".repeat(8);
        let qids = vec!["q1".to_string(), "q2".to_string()];
        let good = AnswerSheet {
            version: common::answer_sheet::VERSION,
            student_id: student,
            session_id: session,
            paper_fingerprint: paper_fp.clone(),
            qids: qids.clone(),
            answers: vec![Some("A".into()), Some("BD".into())],
            updated_unix: 1,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        let sealed = common::answer_sheet::seal(&k_manifest, &good).unwrap();
        let name = answer_sheet_file_name(student, session, &paper_fp);
        let path = root.join(&name);
        let rec = path.with_extension("eea.recovered");

        let rename_ok = |a: &Path, b: &Path| std::fs::rename(a, b);
        let rename_fail = |_a: &Path, _b: &Path| {
            Err::<(), std::io::Error>(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "被占用",
            ))
        };
        type RenameFn = dyn Fn(&Path, &Path) -> std::io::Result<()>;
        let cases: [(&str, &RenameFn); 2] = [("改名成功", &rename_ok), ("改名失败", &rename_fail)];

        for (label, rename) in cases {
            // 每个用例重置磁盘：原卡损坏 + 唯一的 .recovered 里有作答。
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("eea.bak"));
            let _ = std::fs::remove_file(path.with_extension("eea.recovered.1"));
            std::fs::write(&path, b"corrupted-not-an-answer-sheet").unwrap();
            std::fs::write(&rec, &sealed).unwrap();

            let outcome = restore_sheet_with(
                &path,
                &k_manifest,
                student,
                session,
                &paper_fp,
                &qids,
                |p| std::fs::read(p),
                rename,
            );
            let sheet = outcome.sheet.unwrap_or_else(|| {
                panic!("{label}：必须从 .eea.recovered 恢复出作答（P0 丢答案回归）")
            });
            assert_eq!(
                sheet.answers[0].as_deref(),
                Some("A"),
                "{label}：恢复出的答案必须完整"
            );
            assert_eq!(
                outcome.save_path.as_deref(),
                Some(rec.as_path()),
                "{label}：必须继续写回 .recovered，不能改回主路径"
            );

            // 模拟首帧 `maybe_save_sheet`：把恢复出的卡写回 save_path。
            let sealed_back = common::answer_sheet::seal(&k_manifest, &sheet).unwrap();
            common::answer_sheet::write_atomic(
                outcome.save_path.as_deref().unwrap(),
                &sealed_back,
                false,
            )
            .expect("恢复后落盘应成功");
            // 用户可见结果：磁盘上的 .recovered 仍是含作答的有效答题卡。
            let reread = common::answer_sheet::open(&k_manifest, &std::fs::read(&rec).unwrap())
                .unwrap_or_else(|e| panic!("{label}：.recovered 被覆盖成无效文件：{e}"));
            assert_eq!(
                reread.answers[0].as_deref(),
                Some("A"),
                "{label}：恢复后的作答不能被空卡覆盖（P0）"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// P1：`read_file_with_retry` 必须真的重试——第 2 次成功要返回内容，
    /// 连续 3 次失败要把最后一个错误原样上报（不能 panic）。
    #[test]
    fn read_with_retry_recovers_on_second_attempt() {
        let mut attempts = 0;
        let bytes = read_with_retry(3, || {
            attempts += 1;
            if attempts == 1 {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "瞬时占用",
                ))
            } else {
                Ok(vec![7u8, 8, 9])
            }
        })
        .expect("第 2 次成功必须返回 Ok");
        assert_eq!(bytes, vec![7, 8, 9]);
        assert_eq!(attempts, 2, "第 1 次失败后必须再试一次");
    }

    /// P1：瞬时读失败保护不能退化成"只试一次"——读一次失败会被当损坏，
    /// 触发改名备份 + 新建空卡，把好卡变成空卷（P0 的温床）。
    #[test]
    fn read_file_with_retry_keeps_at_least_three_attempts() {
        assert_eq!(
            READ_ATTEMPTS, 3,
            "读答题卡必须至少尝试 3 次（首次 + 2 次重试）；调大/调小时同步更新本断言"
        );
    }

    /// P1：3 次全失败返回可展示错误（不 panic、不无限重试）。
    #[test]
    fn read_with_retry_reports_after_all_attempts_fail() {
        let mut attempts = 0;
        let err = read_with_retry(3, || {
            attempts += 1;
            Err::<Vec<u8>, _>(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"))
        })
        .expect_err("全失败必须返回 Err");
        assert_eq!(attempts, 3, "必须试满 3 次");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::NotFound,
            "最后一个错误要原样返回"
        );
    }

    /// P1：关窗判定必须是"保存结果"而不是"尝试过保存"。
    #[test]
    fn close_allowed_only_when_save_is_durable() {
        assert_eq!(exit_after_save_decision(true, false, None), Ok(()));
        assert!(
            exit_after_save_decision(true, true, None).is_err(),
            "仍有未落盘内容不能关窗"
        );
        let err = exit_after_save_decision(true, false, Some("磁盘已满")).unwrap_err();
        assert_eq!(err, "磁盘已满", "必须把保存失败原因带进确认框");
        assert!(
            exit_after_save_decision(false, false, None).is_err(),
            "没有可写路径（答案只在内存）不能关窗"
        );
        let err = exit_after_save_decision(false, false, None).unwrap_err();
        assert!(
            err.contains("没有落盘"),
            "无路径时原因必须说清答案没落盘：{err}"
        );
    }

    /// P1：保存失败的确认框状态机——不关窗，且「继续考试」能清掉失败态。
    #[test]
    fn close_guard_blocks_exit_until_user_decides() {
        let mut g = CloseGuard::default();
        assert_eq!(g.on_frame(true, true), CloseFrame::AskToConfirm);
        g.block_exit("保存答题卡失败：磁盘已满".into());
        assert!(g.asking, "失败后确认框必须继续显示");
        assert!(g.exit_failure.is_some(), "必须记住失败原因");
        assert!(!g.allowed, "保存失败绝不能放行关窗");
        g.cancel();
        assert!(!g.asking);
        assert!(g.exit_failure.is_none(), "继续考试后失败态必须清空");
    }

    /// P3：放行后窗口没关成时 `allowed` 必须复位，否则之后 Alt+F4 直接退出。
    #[test]
    fn close_guard_rearms_when_window_does_not_close() {
        let mut g = CloseGuard::default();
        assert_eq!(g.on_frame(true, true), CloseFrame::AskToConfirm);
        g.confirm_exit();
        // 正常路径：下一帧看到自己发出的 Close → 放行。
        assert_eq!(g.on_frame(true, true), CloseFrame::AllowClose);
        assert!(g.allowed);
        // 异常：窗口没有关（之后连续无关闭请求）→ 闩锁复位，再按 X 重新确认。
        for _ in 0..CLOSE_ALLOW_GRACE_FRAMES {
            assert_eq!(g.on_frame(false, true), CloseFrame::None);
        }
        assert!(!g.allowed, "窗口没关成时必须复位闩锁，否则之后关窗不再确认");
        assert_eq!(
            g.on_frame(true, true),
            CloseFrame::AskToConfirm,
            "复位后必须重新要求确认"
        );
    }

    /// P3：欢迎弹窗打开时按 Enter 只能关弹窗，不能同一帧发起登录。
    #[test]
    fn welcome_enter_does_not_leak_into_login_submit() {
        // 纯函数矩阵：本帧开始时弹窗开着 → 任何提交动作都被拦下。
        assert!(
            !should_submit_login(false, true, true),
            "弹窗开着按 Enter 不得登录"
        );
        assert!(
            !should_submit_login(true, false, true),
            "弹窗开着点按钮不得登录"
        );
        assert!(should_submit_login(false, true, false));
        assert!(should_submit_login(true, false, false));

        // 真实接线：Enter 帧内弹窗被关闭，而守卫用的是帧前的 was_open。
        let ctx = egui::Context::default();
        let mut w = crate::welcome::Welcome::open_for_test();
        let was_open = w.is_open();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let mut guard = None;
        let _ = ctx.run(input, |ctx| {
            let _ = w.show(ctx);
            guard = Some(should_submit_login(false, true, was_open));
        });
        assert!(!w.is_open(), "Enter 应关闭欢迎弹窗");
        assert_eq!(guard, Some(false), "同一帧不能把 Enter 透传给登录提交");
    }

    /// P2：无写目录告警必须是**不可点掉**的常驻横幅（多帧都在、没有「知道了」）。
    #[test]
    fn no_writable_dir_banner_is_persistent_and_not_dismissible() {
        let ctx = egui::Context::default();
        let run = || {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::TopBottomPanel::top("sheet_dir_missing").show(ctx, |ui| {
                    render_sheet_dir_missing_banner(ui);
                });
            });
            collect_text(&output)
        };
        for frame in 0..3 {
            let text = run();
            assert!(
                text.contains("本次作答不会落盘"),
                "第 {frame} 帧必须仍显示「不会落盘」横幅：{text}"
            );
            assert!(
                !text.contains(STARTUP_NOTICE_ACK),
                "常驻横幅不能有「知道了」按钮（点掉后整场就看不到）：{text}"
            );
            assert!(
                text.contains("不要关闭窗口"),
                "横幅必须给出可行动指引：{text}"
            );
        }
    }

    /// P2：自动定位的在途等待 5 秒进入「已放弃」终态（不再 10Hz 重绘）。
    #[test]
    fn reveal_wait_enters_abandon_terminal_state() {
        assert_eq!(reveal_wait_action(None), RevealWait::Poll);
        assert_eq!(
            reveal_wait_action(Some(Duration::from_secs(1))),
            RevealWait::Poll,
            "未超时必须继续轮询"
        );
        assert_eq!(
            reveal_wait_action(Some(REVEAL_TIMEOUT)),
            RevealWait::Abandon,
            "到超时阈值必须放弃（边界含等号）"
        );
        assert_eq!(
            reveal_wait_action(Some(REVEAL_TIMEOUT + Duration::from_secs(30))),
            RevealWait::Abandon
        );
    }

    /// P2：已结束的后台线程句柄必须被回收；仍在运行的绝不能 join（会卡渲染线程）。
    #[test]
    fn finished_reveal_thread_is_reaped() {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut finished = Some(std::thread::spawn(move || {
            let _ = done_tx.send(());
        }));
        done_rx.recv().expect("线程应已执行");
        // send 之后线程可能还没完全退出：等到 is_finished 再回收。
        let deadline = Instant::now() + Duration::from_secs(5);
        while !finished.as_ref().is_some_and(|h| h.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        reap_finished_thread(&mut finished);
        assert!(finished.is_none(), "已结束的线程句柄必须被回收（P2）");

        // 仍在运行的线程：不能回收/join，否则渲染线程会被卡死。
        let (block_tx, block_rx) = mpsc::channel::<()>();
        let mut live = Some(std::thread::spawn(move || {
            let _ = block_rx.recv();
        }));
        reap_finished_thread(&mut live);
        assert!(live.is_some(), "仍在运行的线程不能被回收");
        drop(block_tx);
        if let Some(handle) = live.take() {
            let _ = handle.join();
        }
    }

    /// 拦截页要显示「期望路径」：有期望路径显示它；没有就列出候选目录下的文件名。
    #[test]
    fn blocked_page_shows_expected_paths() {
        let path = std::path::Path::new("D:/考试/answers-2021001-1-ab12cd34.eea");
        assert_eq!(
            blocked_expected_paths(Some(path), "answers-2021001-1-ab12cd34.eea"),
            vec![path.to_path_buf()]
        );
        // 没有期望路径时：至少不能是空列表（否则学生/监考无从找卡）。
        let dirs = candidate_sheet_dirs(None);
        let expected = blocked_expected_paths(None, "answers-2021001-1-ab12cd34.eea");
        assert!(!expected.is_empty(), "候选目录 {:?} 下应给出期望路径", dirs);
        assert!(
            expected
                .iter()
                .all(|p| p.ends_with("answers-2021001-1-ab12cd34.eea")),
            "{expected:?}"
        );
    }

    /// 「本场切屏 N 次（已冻结）」只在 N>0 时显示。
    #[test]
    fn frozen_switch_notice_only_when_positive() {
        assert_eq!(frozen_switch_notice(0), None);
        let text = frozen_switch_notice(3).expect("3 次应显示");
        assert!(text.contains("本场切屏 3 次"), "{text}");
        assert!(text.contains("已冻结"), "{text}");
    }

    /// 自动定位决策矩阵：只有「已冻结 + 已 durable + 有路径 + 文件在盘上 + 平台支持」
    /// 才 Reveal；其余一律 Wait（不能每帧弹窗），文件不在盘上时 MissingFile（红字找监考）。
    #[test]
    fn auto_reveal_decision_matrix() {
        // 1) 全部满足 → Reveal。
        assert_eq!(
            auto_reveal_decision(false, true, true, true, true, true),
            AutoRevealDecision::Reveal
        );
        // 2) 已经自动定位过 → Wait（只弹一次；这是「每帧新开资源管理器」的回归点）。
        assert_eq!(
            auto_reveal_decision(true, true, true, true, true, true),
            AutoRevealDecision::Wait,
            "revealed=true 必须 Wait，否则每帧都新开窗口"
        );
        // 3) 未冻结（含到点超限拒绝冻结）→ Wait：页面上根本没有路径区块。
        assert_eq!(
            auto_reveal_decision(false, false, true, true, true, true),
            AutoRevealDecision::Wait,
            "未冻结不得自动复制/弹窗"
        );
        // 4) 未 durable 落盘 → Wait：路径只是「打算写到这里」，
        //    等学生点「重试保存」成功后的下一帧再自然触发。
        assert_eq!(
            auto_reveal_decision(false, true, false, true, true, true),
            AutoRevealDecision::Wait,
            "未落盘不得复制路径"
        );
        // 5) 没有落盘路径 → Wait。
        assert_eq!(
            auto_reveal_decision(false, true, true, false, true, true),
            AutoRevealDecision::Wait
        );
        // 6) 平台不支持（macOS 等）→ Wait：不自动尝试，也不把「不支持」弹成错误。
        assert_eq!(
            auto_reveal_decision(false, true, true, true, true, false),
            AutoRevealDecision::Wait,
            "不支持平台必须静默等待"
        );
        // 7) 已冻结 + durable，但盘上没有文件 → MissingFile（红字「请立即举手」）。
        assert_eq!(
            auto_reveal_decision(false, true, true, true, false, true),
            AutoRevealDecision::MissingFile,
            "文件不在预期位置必须提示监考"
        );
        // 8) 文件缺失 + 平台不支持 → Wait（不支持优先，不报错）。
        assert_eq!(
            auto_reveal_decision(false, true, true, true, false, false),
            AutoRevealDecision::Wait
        );
        // 9) 未 durable 且文件缺失 → Wait：没落盘不判「文件丢失」，可能只是还没写完。
        assert_eq!(
            auto_reveal_decision(false, true, false, true, false, true),
            AutoRevealDecision::Wait
        );
        // 10) 未冻结且文件缺失 → Wait（同理）。
        assert_eq!(
            auto_reveal_decision(false, false, true, true, false, true),
            AutoRevealDecision::Wait
        );
    }

    /// 自动定位的「只弹一次」语义：置位后即使条件变化/文件消失也不再动作。
    ///
    /// 同时覆盖真正的状态转换函数 `mark_auto_reveal_decision`：旧测试只调纯决策函数，
    /// 把 `post_submit_revealed = true` 或两个调用点删掉仍然全绿。
    #[test]
    fn auto_reveal_happens_only_once() {
        // 第一次 Reveal：闸门打开并返回 true。
        let mut revealed = false;
        assert!(mark_auto_reveal_decision(
            &mut revealed,
            AutoRevealDecision::Reveal
        ));
        assert!(revealed, "第一次 Reveal 必须置位一次性闸门");
        // 第二次即使决策仍是 Reveal，也不能再动作（模拟调用点每帧调用）。
        assert!(!mark_auto_reveal_decision(
            &mut revealed,
            AutoRevealDecision::Reveal
        ));
        // Wait 不置位，也不动作。
        let mut wait = false;
        assert!(!mark_auto_reveal_decision(
            &mut wait,
            AutoRevealDecision::Wait
        ));
        assert!(!wait);
        // MissingFile 也走同一闸门：只告警一次。
        let mut missing = false;
        assert!(mark_auto_reveal_decision(
            &mut missing,
            AutoRevealDecision::MissingFile
        ));
        assert!(missing);
        assert!(!mark_auto_reveal_decision(
            &mut missing,
            AutoRevealDecision::MissingFile
        ));

        for file_exists in [true, false] {
            assert_eq!(
                auto_reveal_decision(true, true, true, true, file_exists, true),
                AutoRevealDecision::Wait,
                "revealed=true 后即使条件变化也不得再动作（file_exists={file_exists}）"
            );
        }
        // 支持性判断必须与 `reveal_blocking` 的实现范围一致，不能一边说支持一边返回
        // 「当前平台不支持」。
        assert_eq!(
            auto_reveal_supported(),
            cfg!(any(target_os = "windows", target_os = "linux")),
            "auto_reveal_supported 与平台实现范围不一致"
        );
    }

    /// 调用点接线守卫：两个锁定页都必须真的调用 `maybe_auto_reveal`，且方法里
    /// 真的复制路径 / 置位闸门。删掉其中任一处，这个测试必须变红（纯决策测试抓不到）。
    #[test]
    fn auto_reveal_is_wired_into_both_locked_page_branches() {
        let src = include_str!("gui.rs");
        // 只看测试模块之前的**生产代码**：测试源码里也会出现这些调用字符串，
        // 用全文匹配会自己匹配自己（本测试初版就因此误报 3 处）。
        let prod = src
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("gui.rs 至少应包含测试模块标记");
        assert_eq!(
            prod.matches("self.maybe_auto_reveal(ctx,").count(),
            2,
            "到点收卷与提前交卷两个锁定页都必须调用 maybe_auto_reveal"
        );
        assert!(
            prod.contains("fn maybe_auto_reveal"),
            "缺少 maybe_auto_reveal 实现（生产代码）"
        );
        assert!(
            prod.contains("ctx.copy_text(path.display().to_string());"),
            "自动定位必须真的把完整路径写进剪贴板"
        );
        assert!(
            prod.contains("mark_auto_reveal_decision(&mut revealed, decision)"),
            "自动定位必须经过一次性闸门"
        );
        // 只断言“调用了 mark”还不够：若读字段被改成 `let mut revealed = false;`
        // 或把写回删掉，下一次调用仍会重新 Reveal（每帧复制/弹窗的 P0 回归）。
        assert!(
            prod.contains("let mut revealed = self.post_submit_revealed;"),
            "必须先读取持久的一次性闸门状态"
        );
        assert!(
            prod.contains("self.post_submit_revealed = revealed;"),
            "决策后必须把一次性闸门写回字段"
        );
        // 日志必须真的走脱敏函数（只测 redact 纯函数抓不到“写日志时用错路径”）。
        assert!(
            prod.contains("let line = reveal_log_line(path, reason);"),
            "write_reveal_log 必须使用脱敏后的 reveal_log_line"
        );
    }

    /// 排障日志必须脱敏学号：TEMP 下同一 Windows 账户的多名学生共用一份日志。
    #[test]
    fn reveal_log_redacts_student_id() {
        let path = std::path::Path::new("D:/考试/answers-202408010620-1-ab12cd34.eea");
        let redacted = redact_answer_sheet_path(path);
        assert!(
            !redacted.contains("202408010620"),
            "日志路径不得包含学号：{redacted}"
        );
        assert!(
            redacted.contains("answers-<学号已脱敏>-1-ab12cd34.eea"),
            "必须保留指纹/场次段供排障：{redacted}"
        );
        assert!(
            redacted.contains("D:/考试") || redacted.contains("D:\\考试"),
            "必须保留父目录：{redacted}"
        );
        // 真正写日志用的行也必须脱敏（只测 redact 纯函数抓不到接线错误）。
        let line = reveal_log_line(path, "测试原因");
        assert!(!line.contains("202408010620"), "日志行不得含学号：{line}");
        assert!(line.contains("测试原因"), "日志行必须带原因：{line}");
    }

    /// 文件不存在时，手动「打开所在文件夹」也必须报错，不能靠“打开父目录成功”冒充定位成功。
    #[test]
    fn reveal_missing_answer_sheet_reports_error() {
        let dir = std::path::Path::new("target").join("locked-page-fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("answers-2021001-1-ab12cd34-definitely-missing.eea");
        let _ = std::fs::remove_file(&path);
        let err = reveal_in_file_manager(&path).expect_err("文件不存在时不能返回成功");
        assert!(
            err.contains("答题卡文件不在预期位置"),
            "报错必须说明文件不在预期位置：{err}"
        );
    }

    /// 「打开所在文件夹」的参数：Windows 必须选中文件，Linux 打开目录。
    #[test]
    fn reveal_invocation_targets_the_answer_sheet() {
        let path = std::path::Path::new("D:/考试/answers-2021001-1-ab12cd34.eea");
        let (program, arg) = reveal_invocation(path);
        #[cfg(target_os = "windows")]
        {
            assert_eq!(program, "explorer.exe");
            assert!(arg.starts_with("/select,"), "Windows 要选中文件：{arg}");
            assert!(arg.ends_with("answers-2021001-1-ab12cd34.eea"), "{arg}");
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(program, "xdg-open");
            assert_eq!(arg, "D:/考试");
        }
        let _ = (program, arg);
    }

    /// 交卷确认只在 5 秒内有效。
    ///
    /// 旧实现是个 bool，置 true 后只有「再点一次/取消/换卷」才复位：误点一次后
    /// 继续答题 40 分钟，之后再点一次就直接交卷了。
    #[test]
    fn confirm_window_expires_after_five_seconds() {
        let now = Instant::now();
        assert!(!confirm_is_active(None, now), "没点过时不是确认态");
        assert!(confirm_is_active(
            now.checked_sub(Duration::from_secs(4)),
            now
        ));
        assert!(
            confirm_is_active(now.checked_sub(Duration::from_secs(5)), now),
            "边界 5 秒仍有效"
        );
        assert!(
            !confirm_is_active(now.checked_sub(Duration::from_secs(6)), now),
            "6 秒必须失效"
        );
        // 时钟回拨/抖动时 `saturating_duration_since` 返回 0：视为刚点过，不 panic。
        assert!(confirm_is_active(Some(now + Duration::from_secs(1)), now));
    }

    /// 代码答案上限按 **UTF-8 字节**：中文不能因为「字符数没超」就被放行。
    #[test]
    fn code_answer_limit_counts_utf8_bytes() {
        let limit = crate::code_editor::CODE_MAX_BYTES;
        assert!(code_value(&"x".repeat(limit)).is_ok(), "1 MiB ASCII 应放行");
        assert!(
            code_value(&"x".repeat(limit + 1)).is_err(),
            "超 1 字节必须拒绝"
        );

        // 40 万个汉字：字符数 40 万 < 1 Mi，但字节数 1.2 MB > 上限
        let chinese = "中".repeat(400_000);
        assert!(chinese.chars().count() < limit);
        assert!(chinese.len() > limit);
        let err = code_value(&chinese).expect_err("按字节必须拒绝");
        assert!(err.contains("字节"), "提示要说明按字节算：{err}");

        // 30 万个汉字 ≈ 900 KB：放行
        assert!(code_value(&"中".repeat(300_000)).is_ok());
    }

    /// 多份 recovered 备份时，恢复**序号最大**（最新）的一份。
    ///
    /// 写入侧是 `.recovered`、`.recovered.1`、`.recovered.2` 递增，
    /// 旧实现恢复时 `sort()` 取第一个 = 最旧的一份，最近一轮作答被永久忽略。
    #[test]
    fn recovered_sheet_prefers_newest_sequence() {
        let dir = std::path::Path::new("target").join("sheet-recovered-newest");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("answers-2-1-91d70557.eea");
        let old = dir.join("answers-2-1-91d70557.eea.recovered");
        let newest = dir.join("answers-2-1-91d70557.eea.recovered.3");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&newest, b"new").unwrap();
        // 干扰项：非数字后缀不是有效备份
        std::fs::write(dir.join("answers-2-1-91d70557.eea.recovered.bak"), b"x").unwrap();

        let found = find_recovered_sheet(&base).expect("应找到备份");
        assert_eq!(found, newest, "必须取序号最大的那份（最近一轮作答）");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recovered_seq_parses_suffixes() {
        let prefix = "a.eea.recovered";
        assert_eq!(recovered_seq("a.eea.recovered", prefix), Some(0));
        assert_eq!(recovered_seq("a.eea.recovered.0", prefix), Some(0));
        assert_eq!(recovered_seq("a.eea.recovered.12", prefix), Some(12));
        assert_eq!(recovered_seq("a.eea.recovered.bak", prefix), None);
        assert_eq!(recovered_seq("a.eea.recovered.", prefix), None);
        assert_eq!(recovered_seq("other", prefix), None);
    }

    /// 收集一帧里 egui 真正提交的文本（程序自报，不依赖截图）。
    fn frame_texts(output: egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_string()),
                _ => None,
            })
            .collect()
    }

    fn render_locked_frame(
        sheet_path: Option<&std::path::Path>,
        focus_lost: u32,
        frozen: bool,
        durable: bool,
    ) -> Vec<String> {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 1000.0),
            )),
            ..Default::default()
        };
        let mut review_requested = false;
        let mut folder_error: Option<String> = None;
        let mut reveal_requested: Option<std::path::PathBuf> = None;
        let mut retry_requested = false;
        let mut copy_notice: Option<String> = None;
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_locked(
                    ui,
                    1,
                    "2026-01-01T11:00:00+08:00",
                    None,
                    LockedMode::Submitted { at: 1_700_000_000 },
                    false,
                    &mut review_requested,
                    sheet_path,
                    focus_lost,
                    frozen,
                    durable,
                    &mut folder_error,
                    &mut reveal_requested,
                    &mut retry_requested,
                    &mut copy_notice,
                );
            });
        });
        frame_texts(output)
    }

    /// 跑一帧无头 egui：固定视口，把 `CentralPanel` 的根 Ui 交给 `ui_build` 画内容。
    ///
    /// 拖选 / 复制必须**分帧**模拟：egui 的 label 选中状态在 `begin_pass` / `end_pass`
    /// 之间维护，把「按下」和「松开」放进同一帧时 `is_pointer_button_down_on()` 为
    /// false，拖动根本不会生效——那样测出来的「复制不到」是假阴性。
    fn run_ui_frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        ui_build: &mut dyn FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 1000.0),
            )),
            events,
            ..Default::default()
        };
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| ui_build(ui));
        })
    }

    /// 收集一帧里所有文本 shape 的（文本, 矩形）：label 的拖选区域就是它。
    fn text_shape_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    out.push((text.galley.text().to_owned(), rect));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut rects);
        }
        rects
    }

    /// 找本帧里第一个包含 `needle` 的文本 shape 的矩形（找不到直接失败：拖选坐标不可瞎猜）。
    fn find_text_rect(output: &egui::FullOutput, needle: &str) -> egui::Rect {
        text_shape_rects(output)
            .into_iter()
            .find(|(text, _)| text.contains(needle))
            .unwrap_or_else(|| panic!("本帧没有画出「{needle}」，无法定位拖选区域"))
            .1
    }

    /// 模拟「按下 → 拖动 → 松开 → Ctrl+C」，返回 egui 这一帧交给系统的剪贴板文本。
    fn drag_copy_text(
        ctx: &egui::Context,
        ui_build: &mut dyn FnMut(&mut egui::Ui),
        from: egui::Pos2,
        to: egui::Pos2,
    ) -> String {
        let modifiers = egui::Modifiers::default();
        // 第 1 帧：按下起点，egui 在这里创建选区（此时 primary = secondary）。
        run_ui_frame(
            ctx,
            vec![
                egui::Event::PointerMoved(from),
                egui::Event::PointerButton {
                    pos: from,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ],
            ui_build,
        );
        // 第 2 帧：按钮保持按下、多次移动，primary 光标才会移到终点。
        let halfway = from + (to - from) * 0.5;
        run_ui_frame(
            ctx,
            vec![
                egui::Event::PointerMoved(halfway),
                egui::Event::PointerMoved(egui::pos2(halfway.x, to.y)),
                egui::Event::PointerMoved(to),
            ],
            ui_build,
        );
        // 第 3 帧：松开。
        run_ui_frame(
            ctx,
            vec![egui::Event::PointerButton {
                pos: to,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
            ui_build,
        );
        // 第 4 帧：Ctrl+C；egui 在 label 的 on_label / TextEdit 的 events 里处理。
        run_ui_frame(ctx, vec![egui::Event::Copy], ui_build)
            .platform_output
            .copied_text
    }

    /// 造一份只含一道题干的最小试卷（题干用真实 Markdown，可含围栏代码块）。
    fn paper_with_stem(stem: &str) -> (workflow::Unlocked, common::answer_sheet::AnswerSheet) {
        let mut item = divider_test_item("stem1");
        item.stem = stem.to_string();
        let mut paper = common::picker::Paper {
            student_id: 1,
            session_id: 1,
            sections: Vec::new(),
        };
        paper.sections.push(common::picker::PaperSection {
            exam_id: "sec1".to_string(),
            title: "第1大题".to_string(),
            items: vec![item],
            parts: Vec::new(),
        });
        let sheet = common::answer_sheet::AnswerSheet::from_paper(&paper, 1, 1, 0);
        let unlocked = workflow::Unlocked {
            student_id: 1,
            session_id: 1,
            start: "2026-01-01T09:00:00+08:00".to_string(),
            end: "2026-01-01T11:00:00+08:00".to_string(),
            end_unix: 0,
            net: None,
            paper,
            key_source: workflow::KeySource::Package,
            k_manifest: [0u8; 32],
            student_review: common::model::StudentReviewPolicy::None,
            capture_guard: true,
        };
        (unlocked, sheet)
    }

    /// 题干（含围栏代码块）在**真实试卷入口** `render_paper` 里复制不到。
    ///
    /// 只断言 `style` 字段属于自证（旧测试就栽在这里）：这里走完整的
    /// 「按下 → 拖动 → 松开 → Ctrl+C」事件序列，断言最终交给剪贴板的内容。
    /// 带**正向对照**：同一条渲染路径不关选中时必须能复制到，否则负向断言是空转。
    #[test]
    fn paper_stem_text_cannot_be_selected_copied() {
        let stem = "机密题干 ABC\n```\ncode_secret\n```";

        // 正向对照：不调用 lock_paper_text_selection 时，拖选 + Ctrl+C 能带走题干与代码块。
        let ctx = egui::Context::default();
        let mut plain = |ui: &mut egui::Ui| render_stem(ui, stem);
        let layout = run_ui_frame(&ctx, vec![], &mut plain);
        let paragraph = find_text_rect(&layout, "机密题干 ABC");
        let code = find_text_rect(&layout, "code_secret");
        // 从题干行首拖到代码块行尾（多 label 选区），覆盖整段题干 + 代码块。
        let from = paragraph.left_center() + egui::vec2(2.0, 0.0);
        let to = code.right_center() - egui::vec2(2.0, 0.0);
        let copied = drag_copy_text(&ctx, &mut plain, from, to);
        assert!(
            copied.contains("机密题干 ABC"),
            "正向对照没选中题干（事件序列或坐标有问题）：{copied:?}"
        );
        assert!(
            copied.contains("code_secret"),
            "正向对照没选中代码块：{copied:?}"
        );

        // 负向：同一份题干走真实 render_paper（题目区已 lock），复制不到任何内容。
        let ctx = egui::Context::default();
        let (unlocked, mut sheet) = paper_with_stem(stem);
        let mut nav = crate::nav::NavState::default();
        let mut confirm_at: Option<Instant> = None;
        let mut paper = |ui: &mut egui::Ui| {
            let _ = render_paper(
                ui,
                &unlocked,
                &mut nav,
                None,
                &mut sheet,
                true,
                &mut confirm_at,
                Instant::now(),
                0,
                0,
            );
        };
        let layout = run_ui_frame(&ctx, vec![], &mut paper);
        // 先确认内容真的画出来了：否则「复制不到」可能只是题干根本没渲染。
        let paragraph = find_text_rect(&layout, "机密题干 ABC");
        let code = find_text_rect(&layout, "code_secret");
        // 从题干行首拖到代码块行尾（多 label 选区），覆盖整段题干 + 代码块。
        let from = paragraph.left_center() + egui::vec2(2.0, 0.0);
        let to = code.right_center() - egui::vec2(2.0, 0.0);
        let copied = drag_copy_text(&ctx, &mut paper, from, to);
        assert!(
            copied.is_empty(),
            "试卷子树必须复制不到题干，实际剪贴板：{copied:?}"
        );
    }

    /// 试卷元数据（学号/场次/试卷指纹）仍可复制：它们是监考对卡/排障要核对的信息。
    ///
    /// 防复制只锁题目区，不能把元数据一起锁掉——这是「全局关闸」方案的真实回归点。
    #[test]
    fn paper_metadata_can_still_be_selected_copied() {
        let ctx = egui::Context::default();
        let (unlocked, mut sheet) = paper_with_stem("机密题干 ABC");
        let mut nav = crate::nav::NavState::default();
        let mut confirm_at: Option<Instant> = None;
        let mut paper = |ui: &mut egui::Ui| {
            let _ = render_paper(
                ui,
                &unlocked,
                &mut nav,
                None,
                &mut sheet,
                true,
                &mut confirm_at,
                Instant::now(),
                0,
                0,
            );
        };
        let layout = run_ui_frame(&ctx, vec![], &mut paper);
        let fingerprint = find_text_rect(&layout, "试卷指纹 ");
        let from = fingerprint.left_center() + egui::vec2(2.0, 0.0);
        let to = fingerprint.right_center() - egui::vec2(2.0, 0.0);
        let copied = drag_copy_text(&ctx, &mut paper, from, to);
        assert!(
            copied.contains("试卷指纹 "),
            "试卷元数据必须仍可选中复制，实际剪贴板：{copied:?}"
        );
    }

    /// 防复制只作用于试卷子树，不能泄漏成全局：Blocked 拦截页的路径 / 顶部错误条要能复制。
    #[test]
    fn paper_text_selection_lock_is_scoped_to_paper() {
        let ctx = egui::Context::default();
        // `Cell` 避免「闭包还在用 → 外部变量仍被可变借用」的冲突（闭包要跨帧复用）。
        let in_ui = std::cell::Cell::new(true);
        let in_ctx = std::cell::Cell::new(false);
        let mut locked = |ui: &mut egui::Ui| {
            lock_paper_text_selection(ui);
            in_ui.set(ui.style().interaction.selectable_labels);
            in_ctx.set(ui.ctx().style().interaction.selectable_labels);
            ui.label("机密题干 ABC");
        };
        let layout = run_ui_frame(&ctx, vec![], &mut locked);
        assert!(!in_ui.get(), "试卷子树必须关掉 label 选中");
        assert!(in_ctx.get(), "锁不能写回 Context 全局样式");
        // 关掉之后真的复制不到（不是只改了个布尔字段）。
        let rect = find_text_rect(&layout, "机密题干 ABC");
        let copied_locked = drag_copy_text(
            &ctx,
            &mut locked,
            rect.left_center() + egui::vec2(2.0, 0.0),
            rect.right_center() - egui::vec2(2.0, 0.0),
        );
        assert!(
            copied_locked.is_empty(),
            "关掉选中后拖选 + Ctrl+C 必须复制不到：{copied_locked:?}"
        );

        // 正向对照：同一个 label、同样的拖选/复制事件，不调用 lock 时必须能整段复制；
        // 否则上一条「复制不到」可能只是事件序列/坐标不对（egui 升级时会假绿）。
        let mut plain = |ui: &mut egui::Ui| {
            ui.label("机密题干 ABC");
        };
        let layout = run_ui_frame(&ctx, vec![], &mut plain);
        let rect = find_text_rect(&layout, "机密题干 ABC");
        let copied = drag_copy_text(
            &ctx,
            &mut plain,
            rect.left_center() + egui::vec2(2.0, 0.0),
            rect.right_center() - egui::vec2(2.0, 0.0),
        );
        assert_eq!(
            copied, "机密题干 ABC",
            "正向对照：不关选中时同样操作必须能复制整段题干"
        );

        // 另起一帧渲染普通 label（模拟 Stage::Blocked 拦截页的路径/错误条）：
        // 同一个 ctx、不调用 lock，拖选 + Ctrl+C 必须能复制。
        let mut blocked_page = |ui: &mut egui::Ui| {
            ui.label("本机已交卷，不能再次作答");
        };
        let layout = run_ui_frame(&ctx, vec![], &mut blocked_page);
        let rect = find_text_rect(&layout, "本机已交卷");
        let copied = drag_copy_text(
            &ctx,
            &mut blocked_page,
            rect.left_center() + egui::vec2(2.0, 0.0),
            rect.right_center() - egui::vec2(2.0, 0.0),
        );
        assert_eq!(
            copied, "本机已交卷，不能再次作答",
            "Blocked 页文案必须仍可选中复制（学生要能发给监考）"
        );
    }

    /// 题干锁不能连带锁住作答框：代码题 `TextEdit` 在试卷子树里仍可全选复制自己的答案。
    #[test]
    fn code_answer_text_edit_still_copies_under_paper_lock() {
        let item = common::picker::PaperItem {
            id: "c1".into(),
            qtype: "code".into(),
            stem: "请实现".into(),
            options: vec![],
            code_languages: Vec::new(),
            samples: Vec::new(),
            body: common::model::QuestionBody::Text,
            score: 10,
        };
        let code = "def f():\n\treturn 1  \n";
        let mut sheet = common::answer_sheet::AnswerSheet {
            version: 1,
            student_id: 1,
            session_id: 1,
            paper_fingerprint: "0".repeat(64),
            qids: vec!["c1".into()],
            answers: vec![Some(code.to_string())],
            updated_unix: 0,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        let ctx = egui::Context::default();
        let editor_id = egui::Id::new(("answer_editor", 0));
        let mut build = |ui: &mut egui::Ui| {
            lock_paper_text_selection(ui);
            ui.memory_mut(|m| m.request_focus(editor_id));
            let _ = render_answer_inputs(ui, &item, &mut sheet, 0, true, 0);
        };
        // 帧 1：聚焦作答框（代码题答案框是 TextEdit）。
        run_ui_frame(&ctx, vec![], &mut build);
        // 帧 2：Ctrl+A 全选答案。
        run_ui_frame(
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: true,
                    command: true,
                    ..Default::default()
                },
            }],
            &mut build,
        );
        // 帧 3：Ctrl+C，剪贴板必须是学生自己的答案。
        let output = run_ui_frame(&ctx, vec![egui::Event::Copy], &mut build);
        assert_eq!(
            output.platform_output.copied_text, code,
            "作答框（TextEdit）不受题干防复制影响：Ctrl+A + Ctrl+C 应能复制答案"
        );
    }

    /// #2：已交卷页必须真的画出「答题卡已保存到：」+ 完整路径 + 处置要求 + 两个按钮。
    ///
    /// 用 egui 自报的文本 shapes 断言（AGENTS.md 禁止用截图判断 GUI 布局）。
    #[test]
    fn locked_page_renders_path_and_buttons() {
        let path = sheet_path_on_disk("buttons");
        let texts = render_locked_frame(Some(&path), 3, true, true);
        let joined = texts.join("\n");
        let path_text = path.display().to_string();
        assert!(joined.contains("答题卡已保存到："), "缺大字标题：{joined}");
        assert!(joined.contains(&path_text), "必须给完整路径：{joined}");
        assert!(
            joined.contains("按监考要求提交答题卡"),
            "必须写清交卡总口径（中性、不预设渠道）：{joined}"
        );
        assert!(
            joined.contains('①') && joined.contains('②') && joined.contains('③'),
            "必须保留 ①②③ 三步指引：{joined}"
        );
        assert!(
            joined.contains("删除它会导致无法再次提交"),
            "必须写清删除后果：{joined}"
        );
        assert!(
            texts.iter().any(|t| t == "复制路径"),
            "缺「复制路径」按钮：{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "打开所在文件夹"),
            "缺「打开所在文件夹」按钮：{texts:?}"
        );
    }

    /// #2：路径缺失时必须红字告警（而不是静默显示"已交卷"）。
    #[test]
    fn locked_page_without_path_warns() {
        let texts = render_locked_frame(None, 0, true, false);
        let joined = texts.join("\n");
        assert!(
            joined.contains("答题卡未落盘") && joined.contains("监考"),
            "未落盘必须醒目告警：{joined}"
        );
    }

    /// #6：最后一次 durable 写盘失败时，交卷页必须出现红字 + 重试按钮。
    ///
    /// 这是「保存态」真正接线的证据：render_locked 拿到 durable=false 后，
    /// 整页（而不仅是路径区块）要画出告警与重试按钮。
    #[test]
    fn locked_page_renders_warning_and_retry_when_save_failed() {
        let path = std::path::Path::new("D:/考试/answers-2021001-1-ab12cd34.eea");
        let texts = render_locked_frame(Some(path), 0, true, false);
        let joined = texts.join("\n");
        assert!(
            joined.contains("答题卡未落盘，立即举手"),
            "失败分支必须红字告警：{joined}"
        );
        assert!(
            texts.iter().any(|t| t == RETRY_SAVE_LABEL),
            "失败分支必须出现「{RETRY_SAVE_LABEL}」按钮：{texts:?}"
        );
        assert!(
            !joined.contains("答题卡已保存到："),
            "写盘失败时绝不能显示「已保存到」：{joined}"
        );
    }

    /// durable 成功但盘上文件已不存在：必须红字「答题卡文件不在预期位置」+ 重试保存，
    /// 绝不能继续显示「答题卡已保存到」或允许复制/打开旧路径。
    #[test]
    fn locked_page_warns_when_durable_but_file_missing() {
        let dir = std::path::Path::new("target").join("locked-page-fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("answers-2021001-1-ab12cd34-missing.eea");
        let _ = std::fs::remove_file(&path);
        let texts = render_locked_frame(Some(&path), 0, true, true);
        let joined = texts.join("\n");
        assert!(
            joined.contains(CARD_FILE_MISSING_WARNING),
            "文件缺失必须渲染红字「{CARD_FILE_MISSING_WARNING}」：{joined}"
        );
        assert!(
            texts.iter().any(|t| t == RETRY_SAVE_LABEL),
            "文件缺失必须给「{RETRY_SAVE_LABEL}」：{texts:?}"
        );
        assert!(
            !joined.contains("答题卡已保存到："),
            "文件都不在了，绝不能显示「已保存到」：{joined}"
        );
    }

    /// #3：冻结后的切屏次数显示在锁定页；0 次不显示。
    #[test]
    fn locked_page_shows_frozen_switch_count() {
        let path = sheet_path_on_disk("switch");
        let texts = render_locked_frame(Some(&path), 3, true, true);
        assert!(
            texts.iter().any(|t| t == "本场切屏 3 次（已冻结）"),
            "{texts:?}"
        );
        let zero = render_locked_frame(Some(&path), 0, true, true);
        assert!(
            !zero.iter().any(|t| t.contains("本场切屏")),
            "0 次不应显示切屏提示：{zero:?}"
        );
    }

    /// C-P2-3：**两次渲染**同一道图片题干只能真实解析一次（计数 helper 断言）。
    ///
    /// 旧实现对 >64KiB 的题干直接跳过缓存，图片卷每帧都重新解析+复制整段 base64。
    #[test]
    fn image_stem_rendered_twice_parses_once() {
        let payload = "A".repeat(80 * 1024);
        let stem = format!("题干说明\n![示意](data:image/png;base64,{payload})");
        let ctx = egui::Context::default();
        let before = crate::markdown::PARSE_CALLS.with(|c| c.get());
        {
            let mut build = |ui: &mut egui::Ui| {
                render_stem(ui, &stem);
            };
            let _ = run_ui_frame(&ctx, vec![], &mut build); // 第 1 帧：解析
            let _ = run_ui_frame(&ctx, vec![], &mut build); // 第 2 帧：必须命中缓存
        }
        let calls = crate::markdown::PARSE_CALLS.with(|c| c.get()) - before;
        assert_eq!(calls, 1, "同一道图片题干两次渲染只能真实解析一次（C-P2-3）");
    }

    /// 未冻结（例如超限拒绝冻结的到点页面）不应显示"已保存到"提示；
    /// 但 C-P3-3 要求仍要显示答题卡路径（让监考能现场处理），并说明未交卷原因。
    #[test]
    fn locked_page_without_freeze_has_no_path_notice() {
        let path = std::path::Path::new("D:/考试/answers-2021001-1-ab12cd34.eea");
        let texts = render_locked_frame(Some(path), 0, false, false);
        let joined = texts.join("\n");
        assert!(
            !joined.contains("答题卡已保存到："),
            "卡没冻结就不该声称已保存：{joined}"
        );
        assert!(
            joined.contains("答题卡超过大小上限，本次未能自动交卷"),
            "未冻结时必须说明需监考处理：{joined}"
        );
        assert!(
            joined.contains(&path.display().to_string()),
            "未冻结时也要显示卡路径（P3-3）：{joined}"
        );
    }

    // ------------------------------------------------ P3 / C-P2 回归

    /// C-P2-1：旧卡备份告警必须**多帧常驻**（保存成功/重绘都不能清），
    /// 只有学生点「知道了」才消失。
    #[test]
    fn startup_notice_persists_until_acknowledged() {
        let notice_text =
            "原有答题卡无法解密（可能来自别的试卷、或文件已损坏），已备份到：D:/考试/x.eea.bak";
        let ctx = egui::Context::default();
        let mut notice = Some(notice_text.to_string());
        let run_frame = |notice: &mut Option<String>, events: Vec<egui::Event>| {
            let mut ack = false;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                events,
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                if let Some(text) = notice.as_deref() {
                    egui::TopBottomPanel::top("startup_notice").show(ctx, |ui| {
                        ack = render_startup_notice(ui, text);
                    });
                }
            });
            if ack {
                *notice = None;
            }
            output
        };

        // 帧 1、帧 2（模拟下一次重绘/保存成功后的帧）：告警必须还在。
        let out1 = run_frame(&mut notice, vec![]);
        assert!(
            collect_text(&out1).contains(notice_text),
            "首帧必须画出告警"
        );
        let out2 = run_frame(&mut notice, vec![]);
        assert!(
            collect_text(&out2).contains(notice_text),
            "重绘后告警不能被清掉（C-P2-1）"
        );
        assert!(notice.is_some());

        // 点击「知道了」才清空。
        let pos = find_text_rect(&out2, STARTUP_NOTICE_ACK).center();
        let press = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        };
        let release = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        };
        let _ = run_frame(&mut notice, vec![egui::Event::PointerMoved(pos), press]);
        let _ = run_frame(&mut notice, vec![release]);
        assert!(notice.is_none(), "点「知道了」后告警应清空");
    }

    /// U-P2-4 回归（v1.13.4 真实缺陷）：确认退出后，我们自己发出的 Close 会变成
    /// 下一帧的 `close_requested`；必须**放行**而不是再次取消，否则窗口永远关不掉。
    #[test]
    fn close_guard_confirm_exit_is_not_cancelled_again() {
        let mut g = CloseGuard::default();
        // 帧 1：学生点窗口 X → 取消并弹框。
        assert_eq!(g.on_frame(true, true), CloseFrame::AskToConfirm);
        assert!(g.asking, "必须真的显示确认框");
        // 学生点「退出考试」。
        g.confirm_exit();
        assert!(!g.asking);
        // 帧 2：eframe 把 ViewportCommand::Close 转成 ViewportEvent::Close，
        // close_requested 再次为真。这里必须放行（旧实现在此又发 CancelClose → 死循环）。
        assert_eq!(
            g.on_frame(true, true),
            CloseFrame::AllowClose,
            "确认退出后不得再取消自己的关闭请求（否则按钮无效）"
        );
        // 之后的帧也不会再把它拦回来。
        assert_eq!(g.on_frame(true, true), CloseFrame::AllowClose);
    }

    /// 取消（继续考试）不改变后续行为：再点 X 仍要重新确认，且不会残留弹窗。
    #[test]
    fn close_guard_cancel_keeps_app_open_and_reasks() {
        let mut g = CloseGuard::default();
        assert_eq!(g.on_frame(true, true), CloseFrame::AskToConfirm);
        g.cancel();
        assert!(!g.asking, "取消后弹窗必须收起");
        assert_eq!(g.on_frame(false, true), CloseFrame::None);
        assert!(!g.asking);
        assert_eq!(
            g.on_frame(true, true),
            CloseFrame::AskToConfirm,
            "再点 X 仍要确认"
        );
    }

    /// 已交卷 / 到点：不拦；弹窗期间状态变化要自动收起，不能留一个骗人的确认框。
    #[test]
    fn close_guard_auto_dismisses_when_confirm_no_longer_needed() {
        let mut g = CloseGuard::default();
        assert_eq!(
            g.on_frame(true, false),
            CloseFrame::AllowClose,
            "已交卷/到点放行"
        );
        let mut g = CloseGuard::default();
        assert_eq!(g.on_frame(true, true), CloseFrame::AskToConfirm);
        // 弹窗期间学生交卷成功（或到点）→ 下一帧不再需要确认。
        assert_eq!(g.on_frame(false, false), CloseFrame::None);
        assert!(!g.asking, "不再需要确认时必须自动收起");
    }

    /// 没有关窗请求时不能弹框、不能自放行。
    #[test]
    fn close_guard_idle_frame_does_nothing() {
        let mut g = CloseGuard::default();
        assert_eq!(g.on_frame(false, true), CloseFrame::None);
        assert!(!g.asking);
        assert!(!g.allowed);
    }

    /// 真点击回归（用户报障的直接对象）：确认框里的按钮必须真的收到点击。
    ///
    /// v1.13.4 的按钮其实能收到点击，但点完又被自己的 CancelClose 取消（见
    /// `close_guard_confirm_exit_is_not_cancelled_again`）。这里补上"按钮本身可点"的
    /// 行为断言，覆盖正常态与保存失败态（P1 的「重试保存 / 仍然退出」）。
    #[test]
    fn close_confirm_buttons_receive_real_clicks() {
        fn run_click(needle: &str, blocked: Option<&str>) -> Option<CloseConfirmChoice> {
            let ctx = egui::Context::default();
            let step = |events: Vec<egui::Event>| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000.0, 800.0),
                    )),
                    events,
                    ..Default::default()
                };
                let mut got = None;
                let out = ctx.run(input, |ctx| {
                    got = render_close_confirm(ctx, blocked);
                });
                (out, got)
            };
            // egui 的 Window 首帧只做布局测量，第二帧才画出来。
            let _ = step(vec![]);
            let (out, _) = step(vec![]);
            let pos = find_text_rect(&out, needle).center();
            let modifiers = egui::Modifiers::default();
            let _ = step(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ]);
            let (_, got) = step(vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }]);
            got
        }
        assert_eq!(
            run_click("退出考试", None),
            Some(CloseConfirmChoice::Exit),
            "「退出考试」必须可点"
        );
        assert_eq!(
            run_click("继续考试", None),
            Some(CloseConfirmChoice::Continue),
            "「继续考试」必须可点"
        );
        // P1 保存失败态：两个二次出口都必须可点（否则学生只能强杀进程）。
        assert_eq!(
            run_click(RETRY_SAVE_LABEL, Some("保存答题卡失败：磁盘已满")),
            Some(CloseConfirmChoice::RetrySave),
            "「重试保存」必须可点"
        );
        assert_eq!(
            run_click(EXIT_ANYWAY_LABEL, Some("保存答题卡失败：磁盘已满")),
            Some(CloseConfirmChoice::ExitAnyway),
            "「仍然退出（可能丢失）」必须可点"
        );
    }

    /// P1：保存失败时确认框必须显示失败原因与两个二次出口，不能只承诺"会保存"。
    #[test]
    fn close_confirm_blocked_state_shows_reason_and_choices() {
        let reason = "保存答题卡失败：磁盘已满\n路径：D:/考试/answers-1-1-ab12cd34.eea";
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 800.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input(), |ctx| {
            let _ = render_close_confirm(ctx, Some(reason));
        });
        let output = ctx.run(input(), |ctx| {
            let _ = render_close_confirm(ctx, Some(reason));
        });
        let text = collect_text(&output);
        assert!(text.contains("保存失败"), "必须亮明保存失败：{text}");
        assert!(
            text.contains("磁盘已满"),
            "必须显示失败原因（顶部红条会被遮罩盖住）：{text}"
        );
        assert!(text.contains(RETRY_SAVE_LABEL), "{text}");
        assert!(text.contains(EXIT_ANYWAY_LABEL), "{text}");
        assert!(text.contains("继续考试"), "{text}");
        // 失败态不能再只说"会保存"——那是已被证伪的承诺。
        assert!(
            !text.contains("保存成功才会关闭窗口"),
            "失败态不能重复正常态承诺：{text}"
        );
    }

    /// 遮罩回归：确认框弹出时，弹窗背后的按钮不能被点到
    /// （否则学生可能一边"确认退出"一边误触「交卷」）。
    #[test]
    fn close_confirm_scrim_absorbs_background_clicks() {
        let ctx = egui::Context::default();
        let mut bg_clicked = false;
        let mut step = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 800.0),
                )),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    // 放在左上角，明显在居中对话框之外。
                    if ui.button("背景按钮").clicked() {
                        bg_clicked = true;
                    }
                });
                let _ = render_close_confirm(ctx, None);
            })
        };
        let _ = step(vec![]);
        let out = step(vec![]);
        let pos = find_text_rect(&out, "背景按钮").center();
        let modifiers = egui::Modifiers::default();
        let _ = step(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            },
        ]);
        let _ = step(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        }]);
        assert!(
            !bg_clicked,
            "确认框弹出时背景按钮必须点不动（遮罩要吸掉点击）"
        );
    }

    /// 真实 egui 输入链路：`ViewportEvent::Close` 必须能被 `close_requested()` 读到
    /// （防止我们误用 API 导致"守卫永远不触发"或"永远触发"）。
    #[test]
    fn close_requested_is_visible_from_real_raw_input() {
        let ctx = egui::Context::default();
        let mut seen = None;
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                events: vec![egui::ViewportEvent::Close],
                ..Default::default()
            },
        );
        let with_close = egui::RawInput {
            viewports,
            ..Default::default()
        };
        let _ = ctx.run(with_close, |ctx| {
            seen = Some(ctx.input(|i| i.viewport().close_requested()));
        });
        assert_eq!(
            seen,
            Some(true),
            "带 ViewportEvent::Close 的帧必须判定为关闭请求"
        );

        let mut seen_after = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            seen_after = Some(ctx.input(|i| i.viewport().close_requested()));
        });
        assert_eq!(seen_after, Some(false), "没有事件时不能误判为关闭请求");
    }

    /// U-P2-4：只有「试卷阶段 + 未到点 + 未交卷」才拦关窗；确认框必须画选项文案。
    #[test]
    fn close_confirmation_matrix_and_dialog_text() {
        assert!(
            should_confirm_close(true, false, false),
            "考试中关窗必须确认"
        );
        assert!(
            !should_confirm_close(true, false, true),
            "已交卷后关窗不拦（学生要离开）"
        );
        assert!(
            !should_confirm_close(true, true, false),
            "到点收卷后关窗不拦"
        );
        assert!(!should_confirm_close(false, false, false), "登录页关窗不拦");

        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        };
        // 窗口首帧只做布局测量，第二帧才画出标题栏/正文（egui Window 的常规行为）。
        let _ = ctx.run(input(), |ctx| {
            let _ = render_close_confirm(ctx, None);
        });
        let output = ctx.run(input(), |ctx| {
            let _ = render_close_confirm(ctx, None);
        });
        let text = collect_text(&output);
        assert!(!text.is_empty(), "确认框必须真的画出来（{text:?}）");
        assert!(text.contains(CLOSE_CONFIRM_TITLE), "{text}");
        assert!(
            text.contains("考试时间不会暂停"),
            "正文必须说明剩余时间不暂停：{text}"
        );
        assert!(text.contains("继续考试"), "{text}");
        assert!(text.contains("退出考试"), "{text}");
    }

    /// P3-10：点「复制路径」后必须有可见反馈，且剪贴板里是完整路径。
    #[test]
    fn copy_path_button_shows_feedback_and_copies_path() {
        let ctx = egui::Context::default();
        let path = sheet_path_on_disk("copy-feedback");
        let run_frame = |events: Vec<egui::Event>, copy_notice: &mut Option<String>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 800.0),
                )),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut folder_error = None;
                    let _ = render_submitted_path_block(
                        ui,
                        Some(&path),
                        true,
                        &mut folder_error,
                        &mut None,
                        copy_notice,
                    );
                });
            })
        };
        let mut copy_notice = None;
        let out = run_frame(vec![], &mut copy_notice);
        assert!(copy_notice.is_none(), "未点击时不应显示已复制");
        let pos = find_text_rect(&out, "复制路径").center();
        let press = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        };
        let release = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        };
        let _ = run_frame(
            vec![egui::Event::PointerMoved(pos), press],
            &mut copy_notice,
        );
        let out = run_frame(vec![release], &mut copy_notice);
        assert_eq!(
            copy_notice.as_deref(),
            Some(COPY_PATH_OK),
            "必须有复制成功反馈"
        );
        assert!(
            collect_text(&out).contains(COPY_PATH_OK),
            "反馈文案必须真的画到界面上"
        );
        assert_eq!(
            out.platform_output.copied_text,
            path.display().to_string(),
            "剪贴板必须是完整答题卡路径"
        );
    }

    /// P3-2 / P3-3：交卷页用词（已保存到本机，不说"已提交"）与回看矛盾句条件渲染。
    #[test]
    fn locked_page_wording_matches_actual_state() {
        let ctx = egui::Context::default();
        let render = |review_available: bool| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 1000.0),
                )),
                ..Default::default()
            };
            let path = sheet_path_on_disk("wording");
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut r = false;
                    let mut f = None;
                    let mut rv = None;
                    let mut rr = false;
                    let mut cn = None;
                    let _ = render_locked(
                        ui,
                        1,
                        "2026-01-01T11:00:00+08:00",
                        None,
                        LockedMode::Submitted { at: 1_700_000_000 },
                        review_available,
                        &mut r,
                        Some(&path),
                        0,
                        true,
                        true,
                        &mut f,
                        &mut rv,
                        &mut rr,
                        &mut cn,
                    );
                });
            });
            collect_text(&output)
        };

        let no_review = render(false);
        assert!(
            no_review.contains("答题卡已保存到本机"),
            "交卷页必须说清是保存到本机而不是\"已提交\"：{no_review}"
        );
        assert!(
            no_review.contains("试卷已关闭，无法继续查看"),
            "不可回看时要说明试卷已关闭：{no_review}"
        );

        let review = render(true);
        assert!(review.contains("回看试卷"), "{review}");
        assert!(
            !review.contains("试卷已关闭，无法继续查看"),
            "允许回看时不能同时说无法查看（P3-3）：{review}"
        );
        assert!(
            review.contains("可点上方「回看试卷」只读查看"),
            "允许回看时文案要给出替代说法：{review}"
        );
    }

    /// P3：学号输入错误必须分场景（空 / 全角 / 非数字 / 位数为 0 / 超长）。
    #[test]
    fn student_input_errors_are_specific() {
        assert_eq!(parse_student_input("   "), Err("请输入学号".to_string()));
        assert_eq!(parse_student_input("2021001"), Ok(2021001));
        assert_eq!(parse_student_input(" 2021001 "), Ok(2021001));
        assert_eq!(
            parse_student_input("２０２１００１"),
            Err("学号必须是半角数字（当前含全角数字，请切换输入法后重输）".to_string())
        );
        assert_eq!(
            parse_student_input("abc"),
            Err("学号必须是纯数字（不要包含空格、字母或符号）".to_string())
        );
        assert_eq!(
            parse_student_input("0"),
            Err("学号必须是正整数".to_string())
        );
        let too_long = "9".repeat(20);
        let err = parse_student_input(&too_long).unwrap_err();
        assert!(err.contains("位数不对") && err.contains("20 位"), "{err}");
    }

    /// C-P3-5 / C-P3-6：自动定位的持久标记与「超时后可重试」。
    #[test]
    fn reveal_marker_and_timeout_behaviour() {
        let dir = std::path::Path::new("target").join("reveal-marker-tests");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sheet = dir.join("answers-2021001-1-ab12cd34.eea");
        std::fs::write(&sheet, b"card").unwrap();

        let marker = reveal_marker_path(&sheet);
        assert_eq!(
            marker.file_name().unwrap().to_string_lossy(),
            ".answers-2021001-1-ab12cd34.eea.revealed"
        );
        assert!(!reveal_marker_exists(&sheet), "首次启动不应有标记");
        remember_reveal_marker(&sheet);
        assert!(
            reveal_marker_exists(&sheet),
            "定位后必须写标记（重启不再弹）"
        );
        // 标记命中时，自动定位决策必须是 Wait（不再覆盖剪贴板/弹资源管理器）。
        let decision =
            auto_reveal_decision(reveal_marker_exists(&sheet), true, true, true, true, true);
        assert_eq!(decision, AutoRevealDecision::Wait);
        // 换一份卷 = 另一个文件名 → 另一张卡，标记不命中。
        let other = dir.join("answers-2021001-1-ffffffff.eea");
        std::fs::write(&other, b"card").unwrap();
        assert!(!reveal_marker_exists(&other));

        // 新建空卡时生产代码会删掉同名旧标记（poll 里 `created_new_sheet` 分支）：
        // 这里验证标记确实可清除，清除后同一张卡下次交卷仍会重新自动定位一次。
        std::fs::remove_file(reveal_marker_path(&sheet)).unwrap();
        assert!(!reveal_marker_exists(&sheet), "新卡必须能清掉旧标记");
        let _ = std::fs::remove_dir_all(&dir);

        // 后台请求超时前后：未超时吞掉并给反馈；到超时阈值后进入「已放弃」
        // 终态（不再重发、不再 10Hz 重绘，见 reveal_wait_action 的用例）。
        assert!(reveal_request_allowed(false, None));
        assert!(!reveal_request_allowed(true, Some(Duration::from_secs(1))));
        assert!(reveal_request_allowed(true, Some(REVEAL_TIMEOUT)));
    }

    /// P2-9：选择题必须能用键盘（Tab 聚焦 + Space 选中），不能只能点鼠标。
    #[test]
    fn options_can_be_answered_with_keyboard() {
        use common::model::QuestionBody;
        let item = common::picker::PaperItem {
            id: "k1".into(),
            qtype: "single".into(),
            stem: "选择题".into(),
            options: vec!["甲".into(), "乙".into()],
            body: QuestionBody::Options {
                options: vec![
                    common::model::ChoiceOption {
                        key: "A".into(),
                        text: "甲".into(),
                    },
                    common::model::ChoiceOption {
                        key: "B".into(),
                        text: "乙".into(),
                    },
                ],
            },
            code_languages: Vec::new(),
            samples: Vec::new(),
            score: 2,
        };
        let mut sheet = common::answer_sheet::AnswerSheet {
            version: common::answer_sheet::VERSION,
            student_id: 1,
            session_id: 1,
            paper_fingerprint: "0".repeat(64),
            qids: vec!["k1".into()],
            answers: vec![None],
            updated_unix: 0,
            submitted: false,
            submitted_unix: None,
            chosen_code_languages: Default::default(),
            focus_lost: 0,
        };
        let ctx = egui::Context::default();
        let key = |k: egui::Key| egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        };
        // 帧 1：布局；帧 2：Tab 聚焦第一个选项；帧 3：Space 选中。
        {
            let mut build = |ui: &mut egui::Ui| {
                let _ = render_answer_inputs(ui, &item, &mut sheet, 0, true, 0);
            };
            let _ = run_ui_frame(&ctx, vec![], &mut build);
            let _ = run_ui_frame(&ctx, vec![key(egui::Key::Tab)], &mut build);
            let _ = run_ui_frame(&ctx, vec![key(egui::Key::Space)], &mut build);
        }
        assert_eq!(
            sheet.answers[0].as_deref(),
            Some("A"),
            "Tab 聚焦后按 Space 必须选中选项（纯键盘可作答）"
        );
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn legacy_sheet_is_renamed() {
        let dir = std::path::Path::new("target").join("sheet-migrate");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("answers-2-1.eea");
        let new = dir.join("answers-2-1-91d70557.eea");
        let _ = std::fs::remove_file(&new);
        std::fs::write(&legacy, b"old").unwrap();

        migrate_legacy_sheet(&new, &legacy);
        assert!(new.exists(), "旧文件应被改名为新文件");
        assert!(!legacy.exists(), "旧文件不应残留");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn existing_new_sheet_is_not_overwritten() {
        let dir = std::path::Path::new("target").join("sheet-migrate2");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("answers-2-1.eea");
        let new = dir.join("answers-2-1-91d70557.eea");
        std::fs::write(&legacy, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();

        migrate_legacy_sheet(&new, &legacy);
        assert_eq!(
            std::fs::read(&new).unwrap(),
            b"new",
            "新文件不能被旧文件覆盖"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod markdown_render_tests {
    use super::render_stem;
    use eframe::egui;

    /// 无窗口跑一帧，验证渲染路径不 panic。
    fn run_frame(stem: &str) {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    render_stem(ui, stem);
                });
            });
        });
    }

    #[test]
    fn toggle_key_single_replaces() {
        assert_eq!(super::toggle_key("A", "C", false), Some("C".to_string()));
        assert_eq!(super::toggle_key("", "B", false), Some("B".to_string()));
    }

    #[test]
    fn toggle_key_multi_toggles_and_sorts() {
        assert_eq!(super::toggle_key("A", "C", true), Some("AC".to_string()));
        assert_eq!(super::toggle_key("AC", "A", true), Some("C".to_string()));
        assert_eq!(super::toggle_key("C", "A", true), Some("AC".to_string()));
        assert_eq!(super::toggle_key("A", "A", true), None);
    }

    #[test]
    fn option_with_fenced_code_block_renders() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    let blocks = crate::markdown::parse_cached(
                        "程序如下：\n```c\nint x = 1;\n```\n输出是？",
                    );
                    super::render_blocks(ui, blocks.as_ref(), true);
                });
            });
        });
    }

    #[test]
    fn option_job_renders_inline_code_in_monospace() {
        use crate::markdown::Span;

        let ctx = egui::Context::default();
        let mut sections = 0usize;
        let mut mono = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let spans = vec![
                    Span::Text("A. 程序的输出为 ".into()),
                    Span::Code("1 10".into()),
                    Span::Text("。".into()),
                ];
                let job = super::build_job(ui, &spans, 15.0, 400.0, false);
                sections = job.sections.len();
                mono = job
                    .sections
                    .iter()
                    .any(|s| matches!(s.format.font_id.family, egui::FontFamily::Monospace));
            });
        });
        assert!(
            sections >= 3,
            "题支里的行内代码必须切成独立 section：{sections}"
        );
        assert!(mono, "行内代码段必须用等宽字体");
    }

    #[test]
    fn code_span_is_measured_wider_than_text() {
        use crate::markdown::Span;

        let ctx = egui::Context::default();
        let mut code_w = 0.0;
        let mut text_w = 0.0;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                code_w = super::measure_spans(ui, &[Span::Code("iiiiiiii".into())]);
                text_w = super::measure_spans(ui, &[Span::Text("iiiiiiii".into())]);
            });
        });
        assert!(
            code_w > text_w,
            "等宽字体应更宽：code={code_w} text={text_w}"
        );
    }

    #[test]
    fn renders_text_blocks() {
        run_frame("普通段落，含 `行内代码` 与 **加粗**。");
        run_frame("# 标题\n\n### 三级");
        run_frame("- 甲\n- 乙\n\n1. 一\n2. 二");
        run_frame("> 引用一行");
    }

    #[test]
    fn renders_code_block() {
        run_frame("```c\nint x = 1;\n```");
    }

    #[test]
    fn renders_table() {
        run_frame("| 列1 | 列2 |\n|:--|--:|\n| a | b |");
    }

    #[test]
    fn renders_every_block_kind() {
        let stem = "# 标题\n\n普通段落，含 `行内代码` 与 **加粗**。\n\n- 甲\n- 乙\n\n1. 一\n2. 二\n\n> 引用一行\n\n| 列1 | 列2 |\n|:--|--:|\n| a | b |\n\n```c\nint x = 1;\n```\n\n![图](data:image/png;base64,AAAA)";
        run_frame(stem);
    }

    #[test]
    fn renders_long_table() {
        let mut stem = String::from("| 列1 | 列2 | 列3 |\n|---|---|---|\n");
        for i in 0..40 {
            stem.push_str(&format!("| 数据{i} | 更多{i} | 更长一点的数据{i} |\n"));
        }
        run_frame(&stem);
    }

    #[test]
    fn renders_broken_image() {
        run_frame("![图](data:image/png;base64,AAAA)");
    }

    #[test]
    fn renders_malformed_input_without_panic() {
        for stem in [
            "```未闭合",
            "| 只有表头 |\n| --- |",
            "**未闭合加粗",
            "`未闭合代码",
            "",
        ] {
            run_frame(stem);
        }
    }
}
