//! 切屏审计（学生端本地记录）。
//!
//! 学生端是**离线**的：没有服务器可上报，所以「切屏/失焦」写成与答题卡同目录的
//! JSONL 文件，老师收卡时一并收走；网页端则由服务端做实时上报（另一条链路）。
//!
//! 只记时间戳与事件类型，**不记题目、答案、窗口标题**——审计文件本身不能成为
//! 新的泄漏面。

use std::io::Write;
use std::path::{Path, PathBuf};

/// 一次失焦/回到窗口的事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusEvent {
    /// 窗口失去焦点（切到别的程序、Alt+Tab、最小化）。
    Blur,
    /// 窗口重新获得焦点。
    Focus,
}

impl FocusEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blur => "blur",
            Self::Focus => "focus",
        }
    }
}

/// 切屏审计器。
///
/// 状态机很简单：只在**跳变**时写一行（不是每帧），否则日志会被刷爆。
#[derive(Debug, Default)]
pub struct FocusAudit {
    /// 上一帧的焦点状态；`None` = 还没收到第一帧。
    last: Option<bool>,
    /// 失焦次数（界面显示「离开窗口 N 次」）。
    blur_count: u32,
    /// 落盘路径；答题卡还没路径时是 `None`（不丢事件：路径就绪后会补写计数）。
    path: Option<PathBuf>,
    /// 旧命名（不含试卷指纹）的日志路径：只用于**回填计数**（C-P3-7）。
    ///
    /// 旧版本把日志写成 `focus-<学号>-<场次>.jsonl`；新版加了试卷指纹前 8 位
    /// （同一台机器上同一学生第二份包重考同一场次不再互相回填）。升级后旧日志
    /// 里已有的切屏次数仍必须算进来，否则重启一次就"少算"。
    legacy_path: Option<PathBuf>,
    /// 日志行数缓存（C-P3-4：`count_for_freeze()` 在 `Paper` 阶段每帧被调用，
    /// 每次都读盘 + 逐行 JSON 解析在切屏多的机器上会拖帧）。
    count_cache: std::cell::RefCell<Option<CountCache>>,
    /// 第一次写失败的原因（只告警一次，避免刷屏）。
    warned: bool,
    /// 最近一次写盘失败的原因，供界面取走并显示（不能只 eprintln——
    /// 考场里没人看控制台，老师会以为「没有切屏记录」是学生没切屏）。
    last_error: Option<String>,
}

/// 一个日志文件的「新鲜度」戳：路径 + 长度 + mtime。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        path: path.to_path_buf(),
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

/// 上次统计结果 + 当时的文件戳。戳变了就重新统计（外部追加日志也能立刻反映）。
#[derive(Debug, Clone)]
struct CountCache {
    primary: Option<FileStamp>,
    legacy: Option<FileStamp>,
    count: u32,
}

impl FocusAudit {
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置落盘路径（解锁成功、答题卡路径确定后调用）。
    ///
    /// 同时从已存在的 `focus-*.jsonl` 统计 `blur` 行来**回填**计数：学生重启客户端
    /// （或先崩溃再启动）后，内存计数从 0 开始，但之前的切屏记录还在磁盘上。
    /// 不回填的话，界面显示与最终写进答题卡的 `focus_lost` 都会少算之前那部分。
    // 生产路径统一走 `set_path_with_legacy`（带旧命名回填）；本函数保留给测试。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.set_path_with_legacy(path, None);
    }

    /// 同 [`Self::set_path`]，但额外带旧命名日志路径用于回填（C-P3-7）。
    pub fn set_path_with_legacy(&mut self, path: Option<PathBuf>, legacy: Option<PathBuf>) {
        self.path = path;
        self.legacy_path = legacy;
        self.count_cache.borrow_mut().take();
        self.merge_count_from_log();
    }

    pub fn blur_count(&self) -> u32 {
        self.blur_count
    }

    /// 本场「离开窗口」次数（交卷时写进答题卡的 `focus_lost`）。
    ///
    /// 与 `blur_count` 是同一个值；单独暴露 `count()` 是为了让"写卡"与"界面显示"
    /// 用同一个入口，避免以后新增计数口径时两处对不上。
    pub fn count(&self) -> u32 {
        self.blur_count
    }

    /// 从 JSONL 里统计的 blur 行数（原始值，不做合并）。
    ///
    /// C-P3-4：按文件戳缓存，同一帧/相邻帧重复调用不再读盘与逐行解析；
    /// 文件被追加（长度/mtime 变化）后自动失效重算。
    pub fn logged_blur_count(&self) -> u32 {
        let primary = self.path.as_deref().and_then(file_stamp);
        let legacy = self.legacy_path.as_deref().and_then(file_stamp);
        if let Some(cached) = self.count_cache.borrow().as_ref()
            && cached.primary == primary
            && cached.legacy == legacy
        {
            return cached.count;
        }
        let mut count = 0u32;
        if let Some(path) = self.path.as_deref() {
            count = count.saturating_add(count_blur_lines(path));
        }
        if let Some(path) = self.legacy_path.as_deref() {
            count = count.saturating_add(count_blur_lines(path));
        }
        *self.count_cache.borrow_mut() = Some(CountCache {
            primary,
            legacy,
            count,
        });
        count
    }

    /// 把日志里已有的 blur 行数合并进内存计数（取最大值，绝不回退）。
    fn merge_count_from_log(&mut self) {
        let logged = self.logged_blur_count();
        self.blur_count = self.blur_count.max(logged);
    }

    /// 冻结进答题卡用的计数：`max(内存计数, JSONL 里的 blur 行数)`。
    ///
    /// 为什么不是直接用内存值：路径就绪前/写盘失败时的记录可能只落在其中一边；
    /// 两者取最大才能保证「卡里的次数」不少于任何一份可核对的历史记录。
    pub fn count_for_freeze(&self) -> u32 {
        self.count().max(self.logged_blur_count())
    }

    /// 喂入当前焦点状态。返回是否发生了跳变。
    ///
    /// `now_unix` 用本机时间：审计是本地记录，与网络时间门禁无关。
    pub fn update(&mut self, focused: bool, now_unix: u64) -> bool {
        let Some(prev) = self.last else {
            self.last = Some(focused);
            // 第一帧不记：启动瞬间的焦点状态不是「切屏」。
            return false;
        };
        if prev == focused {
            return false;
        }
        self.last = Some(focused);
        let event = if focused {
            FocusEvent::Focus
        } else {
            self.blur_count = self.blur_count.saturating_add(1);
            FocusEvent::Blur
        };
        self.append(event, now_unix);
        true
    }

    fn append(&mut self, event: FocusEvent, now_unix: u64) {
        let Some(path) = &self.path else {
            return;
        };
        // 一事件一行，字段固定：`{"at":<unix>,"event":"blur"|"focus"}`
        let line = format!("{{\"at\":{now_unix},\"event\":\"{}\"}}\n", event.as_str());
        if let Err(e) = append_line(path, &line) {
            // 写盘失败不能阻断作答；但必须让**界面**知道（见 `take_error` 与 gui 顶栏）。
            self.last_error = Some(format!("{}：{e}", path.display()));
            if !self.warned {
                self.warned = true;
                eprintln!("⚠ 切屏审计写入失败（不影响作答）：{}：{e}", path.display());
            }
        }
    }

    /// 取走最近一次写盘失败原因（界面每帧检查一次后清空，避免重复弹/重复显示）。
    pub fn take_error(&mut self) -> Option<String> {
        self.last_error.take()
    }
}

/// 把切屏审计的落盘路径同步到 `FocusAudit`，返回**新的**「路径已就绪」标志。
///
/// 为什么抽成纯函数：旧实现在第一帧无条件把 `focus_audit_ready` 置位、且只在
/// `sheet_path` 为 `Some` 时 `set_path`。若首帧答题卡路径还没确定（例如解锁后
/// 先渲染了一帧、或调试环境拿不到路径），就**永久不写日志、也没有任何告警**——
/// 老师收卡时会以为「这学生一次都没切屏」。这里改成「真正设置成功后」才置位，
/// 首帧为 `None` 时下一帧继续尝试（`sheet_path` 由 `None` 变 `Some` 后能补上）。
///
/// `student_id` / `session_id` / `paper_fingerprint` 用来拼
/// `focus-<学号>-<场次>-<指纹前 8 位>.jsonl`（见 `capture_guard::focus_log_path`）；
/// 同时把旧命名（不含指纹）的日志作为回填来源，升级后已记录的切屏次数不丢（C-P3-7）。
pub fn sync_path(
    audit: &mut FocusAudit,
    ready: bool,
    sheet_path: Option<&Path>,
    student_id: u64,
    session_id: u32,
    paper_fingerprint: &str,
) -> bool {
    if ready {
        return true;
    }
    let Some(sheet_path) = sheet_path else {
        // 路径还没就绪：不置位，下一帧再试。
        return false;
    };
    audit.set_path_with_legacy(
        Some(crate::capture_guard::focus_log_path(
            sheet_path,
            student_id,
            session_id,
            paper_fingerprint,
        )),
        Some(crate::capture_guard::legacy_focus_log_path(
            sheet_path, student_id, session_id,
        )),
    );
    true
}

/// 顶栏「离开窗口 N 次」的 hover 说明（v1.11.1 学生告知）。
///
/// 语义必须和网页登录页、监考页小字一致：**显示学号水印**、只记录窗口失焦、
/// 看手机/第二显示器不触发、可能被技术手段抑制、**不自动判罚**（考务参考）。
pub fn switch_hint(blur_count: u32) -> String {
    format!(
        "离开窗口 {blur_count} 次：本页显示学号水印，并只记录窗口失焦（切到别的程序/任务栏），\
         看手机、第二显示器不会触发，也可能被技术手段抑制；\
         仅用于考务核对，不自动判罚。"
    )
}

/// 切屏审计写盘失败的界面文案（gui 的独立告警面板用）。
///
/// 抽成纯函数便于单测：这条提示必须说清「不影响作答」并提醒收卡时核对
/// `focus-*.jsonl`——否则老师看到「没有切屏日志」会以为学生没切屏。
pub fn ui_error_text(error: &str) -> String {
    format!("⚠ 切屏审计写入失败（不影响作答）：{error}（收卡时请核对 focus-*.jsonl）")
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

/// 回填时读取的审计日志大小上限：异常大的文件（被脚本刷爆/不是本程序写的）
/// 直接放弃统计，避免启动时读几百 MB 卡住。
const MAX_AUDIT_LOG_BYTES: u64 = 16 * 1024 * 1024;

// 测试用：`count_blur_lines` 真正读盘的次数（用于断言缓存生效，C-P3-4）。
// 用 thread_local：cargo test 并行跑用例，全局计数会被别的用例读日志污染。
#[cfg(test)]
thread_local! {
    pub(crate) static LOG_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 统计一份 `focus-*.jsonl` 里合法的 `blur` 行数（无法解析的行忽略）。
fn count_blur_lines(path: &Path) -> u32 {
    #[cfg(test)]
    LOG_READS.with(|c| c.set(c.get() + 1));
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if meta.len() > MAX_AUDIT_LOG_BYTES {
        return 0;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0;
    };
    let count = text.lines().filter(|line| line_is_blur(line)).count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// 一行是否是本程序写的 blur 事件（只认 JSON 的 `event == "blur"`）。
fn line_is_blur(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    value.get("event").and_then(serde_json::Value::as_str) == Some("blur")
}

/// 本机当前时间（Unix 秒）。审计用；与网络时间门禁无关。
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = PathBuf::from("target").join("focus-audit-tests").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("focus-2021001-1.jsonl")
    }

    fn read_lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// 只记跳变：连续两帧失焦只产生一条 blur。
    #[test]
    fn records_only_transitions_and_counts_blur() {
        let path = tmp("transitions");
        let mut audit = FocusAudit::new();
        audit.set_path(Some(path.clone()));

        assert!(!audit.update(true, 100), "第一帧只记状态，不算切屏");
        assert!(audit.update(false, 101));
        assert!(!audit.update(false, 102), "仍是失焦，不重复记");
        assert!(audit.update(true, 103));
        assert!(audit.update(false, 104));

        assert_eq!(audit.blur_count(), 2);
        let lines = read_lines(&path);
        assert_eq!(lines.len(), 3, "两次 blur + 一次 focus：{lines:?}");
        assert_eq!(lines[0], "{\"at\":101,\"event\":\"blur\"}");
        assert_eq!(lines[1], "{\"at\":103,\"event\":\"focus\"}");
        assert_eq!(lines[2], "{\"at\":104,\"event\":\"blur\"}");
    }

    /// 没有路径时只计数不写盘（解锁前/答题卡无法落盘时不能崩）。
    #[test]
    fn without_path_only_counts() {
        let mut audit = FocusAudit::new();
        assert!(!audit.update(true, 1), "第一帧只记状态");
        assert!(audit.update(false, 2));
        assert_eq!(audit.blur_count(), 1);
    }

    /// 路径不可写时不能 panic，也不能影响后续计数。
    #[test]
    fn unwritable_path_does_not_panic() {
        let mut audit = FocusAudit::new();
        // 目录本身被一个文件占住 → create_dir_all/open 必失败。
        let blocker = PathBuf::from("target")
            .join("focus-audit-tests")
            .join("blocker");
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, b"x").unwrap();
        audit.set_path(Some(blocker.join("focus.jsonl")));

        assert!(!audit.update(true, 1), "第一帧只记状态");
        assert!(audit.update(false, 2));
        assert!(!audit.update(false, 3), "仍是失焦，不重复记");
        assert!(audit.update(true, 4));
        assert!(audit.update(false, 5));
        assert_eq!(audit.blur_count(), 2, "写盘失败不影响计数");
    }

    /// 日志只有时间戳与事件类型：不能出现题目/答案/学号以外的东西。
    #[test]
    fn log_lines_contain_only_timestamp_and_event() {
        let path = tmp("shape");
        let mut audit = FocusAudit::new();
        audit.set_path(Some(path.clone()));
        audit.update(true, 10);
        audit.update(false, 11);
        let line = read_lines(&path)[0].clone();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        let obj = value.as_object().unwrap();
        let mut keys: Vec<_> = obj.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["at".to_string(), "event".to_string()]);
        assert_eq!(obj["event"], "blur");
    }

    /// 首帧没有答题卡路径时**不得**置位 ready；路径出现后要能补设置并真的写盘。
    ///
    /// 这是 v1.11 的真实缺陷：旧实现首帧无条件置 `focus_audit_ready = true`，
    /// 若那一帧 `sheet_path` 还是 `None`，之后永远不调用 `set_path`——整场考试
    /// 的切屏记录静默丢失，老师收卡时看到「没有日志」会误以为零切屏。
    #[test]
    fn path_settled_only_when_sheet_path_available() {
        let dir = PathBuf::from("target")
            .join("focus-audit-tests")
            .join("late-path");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sheet = dir.join("answers-2021001-1-abcd1234.eea");

        let mut audit = FocusAudit::new();
        assert!(
            !sync_path(&mut audit, false, None, 2021001, 1, "abcd1234"),
            "路径没就绪时不能置位"
        );
        assert!(
            sync_path(&mut audit, false, Some(&sheet), 2021001, 1, "abcd1234"),
            "答题卡路径出现后应补设置并置位"
        );
        assert!(!audit.update(true, 10), "第一帧只记状态");
        assert!(audit.update(false, 11), "失焦应产生事件");

        // C-P3-7：日志名带试卷指纹前 8 位，两份卷互不干扰。
        let log = dir.join("focus-2021001-1-abcd1234.jsonl");
        assert!(log.is_file(), "补设置路径后应真的写出日志：{log:?}");
        let lines = read_lines(&log);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0], "{\"at\":11,\"event\":\"blur\"}");

        // 已就绪后重复调用保持就绪，不会把路径重置掉。
        assert!(sync_path(&mut audit, true, None, 2021001, 1, "abcd1234"));
    }

    /// C-P3-7：旧命名（不含试卷指纹）日志里的切屏次数仍要回填，不能升级一次就少算。
    #[test]
    fn legacy_log_is_backfilled_without_fingerprint_name() {
        let dir = PathBuf::from("target")
            .join("focus-audit-tests")
            .join("legacy-backfill");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sheet = dir.join("answers-2021001-1-abcd1234.eea");
        // 旧版本写下的日志（无指纹段）：2 次 blur。
        std::fs::write(
            dir.join("focus-2021001-1.jsonl"),
            "{\"at\":1,\"event\":\"blur\"}\n{\"at\":2,\"event\":\"blur\"}\n",
        )
        .unwrap();

        let mut audit = FocusAudit::new();
        assert!(sync_path(
            &mut audit,
            false,
            Some(&sheet),
            2021001,
            1,
            "abcd1234"
        ));
        assert_eq!(audit.blur_count(), 2, "旧日志里的 blur 必须回填");
        // 新事件只写进带指纹的新文件，旧文件保持不动。
        assert!(!audit.update(true, 2), "第一帧只记状态");
        assert!(audit.update(false, 3));
        assert!(dir.join("focus-2021001-1-abcd1234.jsonl").is_file());
        assert_eq!(read_lines(&dir.join("focus-2021001-1.jsonl")).len(), 2);
    }

    /// C-P3-4：`count_for_freeze()` 每帧调用，不能每帧读盘 + 逐行解析。
    ///
    /// 用读盘计数 helper 断言：第一次统计后，重复调用不再读文件；
    /// 日志被外部追加（长度变化）后必须自动失效重算。
    #[test]
    fn logged_blur_count_is_cached_until_log_changes() {
        let path = tmp("count-cache");
        std::fs::write(
            &path,
            "{\"at\":1,\"event\":\"blur\"}\n{\"at\":2,\"event\":\"blur\"}\n",
        )
        .unwrap();
        let mut audit = FocusAudit::new();
        audit.set_path(Some(path.clone())); // set_path 会统计一次
        let after_first = LOG_READS.with(|c| c.get());
        assert!(after_first >= 1, "首次统计必须真的读盘");

        // 相邻多帧重复调用：命中缓存，不再读盘。
        assert_eq!(audit.count_for_freeze(), 2);
        assert_eq!(audit.logged_blur_count(), 2);
        assert_eq!(
            LOG_READS.with(|c| c.get()),
            after_first,
            "同一帧/相邻帧重复调用必须命中缓存，不能重复读盘"
        );

        // 外部追加一条 → 文件长度变化 → 缓存失效并重算。
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, b"{\"at\":3,\"event\":\"blur\"}\n").unwrap();
        assert_eq!(
            audit.count_for_freeze(),
            3,
            "日志变化后必须重新统计（缓存按长度/mtime 失效）"
        );
        assert!(
            LOG_READS.with(|c| c.get()) > after_first,
            "缓存失效后应重新读盘"
        );
    }

    /// 写盘失败要能被界面取走（不能只 eprintln：考场里没人看控制台）。
    #[test]
    fn write_failure_is_reported_to_ui() {
        let blocker = PathBuf::from("target")
            .join("focus-audit-tests")
            .join("blocker-ui");
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, b"x").unwrap();

        let mut audit = FocusAudit::new();
        audit.set_path(Some(blocker.join("focus.jsonl")));
        assert!(!audit.update(true, 1), "第一帧只记状态");
        assert!(audit.update(false, 2), "失焦应产生事件");
        let err = audit.take_error().expect("写盘失败必须交给界面显示");
        assert!(err.contains("focus.jsonl"), "错误里应带路径：{err}");
        assert!(audit.take_error().is_none(), "错误上报一次后应清空");
    }

    /// 顶栏 hover 说明的语义（学生告知）：窗口失焦 / 水印 / 可被抑制 / 不自动判罚。
    #[test]
    fn switch_hint_states_the_boundary() {
        let text = switch_hint(3);
        assert!(text.contains("离开窗口 3 次"), "{text}");
        assert!(text.contains("窗口失焦"), "{text}");
        assert!(text.contains("水印"), "学生告知必须提到学号水印：{text}");
        assert!(text.contains("第二显示器"), "{text}");
        assert!(text.contains("不自动判罚"), "{text}");
    }

    /// 写盘失败的界面文案：要说明「不影响作答」并提醒收卡核对，不能只是一行异常。
    #[test]
    fn ui_error_text_is_actionable() {
        let text = ui_error_text("C:/answers/focus-2021001-1.jsonl：拒绝访问");
        assert!(text.contains("切屏审计写入失败"), "{text}");
        assert!(text.contains("不影响作答"), "{text}");
        assert!(text.contains("focus-*.jsonl"), "{text}");
    }

    /// 启动时从已存在的 JSONL 回填 blur 计数：重启客户端不代表之前没切过屏。
    #[test]
    fn initializes_blur_count_from_existing_jsonl() {
        let path = tmp("backfill");
        std::fs::write(
            &path,
            "{\"at\":10,\"event\":\"blur\"}\n\
             {\"at\":11,\"event\":\"focus\"}\n\
             {\"at\":12,\"event\":\"blur\"}\n\
             not-json\n\
             {\"at\":13,\"event\":\"visible\"}\n",
        )
        .unwrap();

        let mut audit = FocusAudit::new();
        audit.set_path(Some(path.clone()));
        assert_eq!(
            audit.blur_count(),
            2,
            "必须从 JSONL 回填已有的 blur 行（坏行/其它事件不计）"
        );

        // 回填后继续计数不会从 0 重新数。
        assert!(!audit.update(true, 20), "第一帧只记状态");
        assert!(audit.update(false, 21));
        assert_eq!(audit.blur_count(), 3);
        assert_eq!(
            read_lines(&path).len(),
            6,
            "新事件追加在原日志后：{:?}",
            read_lines(&path)
        );
    }

    /// 冻结计数取 `max(内存, JSONL)`：任何一边多记了都不能漏。
    #[test]
    fn freeze_count_is_max_of_memory_and_jsonl() {
        // 情况 1：JSONL 比内存多（例如上次进程崩溃前写进日志、内存没算上）。
        let path = tmp("freeze-max-log");
        std::fs::write(
            &path,
            "{\"at\":1,\"event\":\"blur\"}\n{\"at\":2,\"event\":\"blur\"}\n",
        )
        .unwrap();
        let mut audit = FocusAudit::new();
        audit.set_path(Some(path.clone()));
        assert_eq!(audit.count_for_freeze(), 2);
        // 再手动往日志追加一条（模拟其它实例/上次会话写入），内存仍是 2。
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, b"{\"at\":3,\"event\":\"blur\"}\n").unwrap();
        assert_eq!(audit.count(), 2, "内存计数不变");
        assert_eq!(audit.logged_blur_count(), 3);
        assert_eq!(audit.count_for_freeze(), 3, "冻结必须取 max(内存, JSONL)");

        // 情况 2：内存比 JSONL 多（日志写盘失败时仍要按内存计数冻结）。
        let blocker = PathBuf::from("target")
            .join("focus-audit-tests")
            .join("freeze-max-blocker");
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, b"x").unwrap();
        let mut audit = FocusAudit::new();
        audit.set_path(Some(blocker.join("focus.jsonl")));
        audit.update(true, 1);
        audit.update(false, 2);
        assert_eq!(audit.count(), 1);
        assert_eq!(
            audit.count_for_freeze(),
            1,
            "日志写不进去时也必须按内存计数冻结"
        );

        // 没有路径时就是内存计数。
        let mut audit = FocusAudit::new();
        audit.update(true, 1);
        audit.update(false, 2);
        assert_eq!(audit.count_for_freeze(), 1);
    }

    /// 不存在的日志 / 超大日志都不能影响启动（返回 0，不 panic）。
    #[test]
    fn missing_log_contributes_zero() {
        let dir = PathBuf::from("target")
            .join("focus-audit-tests")
            .join("missing-log");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut audit = FocusAudit::new();
        audit.set_path(Some(dir.join("focus-none.jsonl")));
        assert_eq!(audit.blur_count(), 0);
        assert_eq!(audit.count_for_freeze(), 0);
    }
}
