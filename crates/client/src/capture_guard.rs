//! 考试内容防外带：窗口捕获排除（Windows）与水印绘制。
//!
//! ## 为什么只做「排除捕获」而不是拦截键盘
//!
//! 键盘钩子（屏蔽 PrtSc）要提权、会被杀软当作恶意软件，而且任务管理器一关就没了；
//! `SetWindowDisplayAffinity` 是系统提供的**正当 API**：窗口在截图/录屏里变黑，
//! 覆盖截图工具、PrintScreen、OBS、会议共享等绝大多数捕获路径。
//!
//! 它挡不住**手机拍照**——那是物理层，只能靠水印追溯，所以水印和它是配套的。
//!
//! ## 版本要求
//!
//! `WDA_EXCLUDEFROMCAPTURE`（0x11）需要 Windows 10 2004+。旧系统回退
//! `WDA_MONITOR`（0x01，捕获时黑屏但本机可见），再失败就在界面明确告警——
//! **不能假装成功**，否则老师会以为学生截不了图。

use std::path::PathBuf;

/// **供 exam-builder 检测 stub 能力用的标记字符串**（v1.11.1 起）。
///
/// 为什么需要它：旧 `stub-template.exe`（< v1.11）根本不认识包里的
/// `capture_guard` 字段——老师勾了「禁止截屏」，学生端却静默忽略，现场看起来
/// 「开了防护」其实没有。builder 打包时扫描 stub 里的这个标记：没有标记就拒绝
/// 在「禁止截屏」开启时打包，而不是产出一个假防护的包。
///
/// ⚠ 必须被 `main()` 用 `black_box` 触碰一次，否则 release 的 LTO 会把这个未被
/// 读取的常量整个删掉，builder 就会把所有新 stub 误判成旧版（与 `keys.rs` 的
/// 密钥状态标记是同一类坑）。
pub const STUB_CAPABILITY_MARKER: &str = "EES-CAPABILITY:capture-guard-v1";

/// 窗口从捕获中排除（Win10 2004+）：本机正常显示，截图/录屏里是黑块。
///
/// 非 Windows 构建里这两个常量与 `apply_with` 只在测试里用；加 `allow(dead_code)`
/// 是为了让 CI 的 Linux `clippy -D warnings` 通过（现场只有 Windows 会调用它们）。
#[cfg_attr(not(windows), allow(dead_code))]
pub const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;
/// 旧系统回退：本机正常显示，捕获时黑屏。
#[cfg_attr(not(windows), allow(dead_code))]
pub const WDA_MONITOR: u32 = 0x01;

/// 捕获排除的最终结果（要显示在界面上，不能静默）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityOutcome {
    /// 0x11 生效：截图/录屏里窗口是黑的。
    ExcludedFromCapture,
    /// 只拿到 0x01：本机可见，捕获时黑屏。
    #[cfg_attr(not(windows), allow(dead_code))]
    MonitorOnly,
    /// 两个都失败（系统太旧 / 被安全软件拦）。
    Failed,
    /// 非 Windows 平台（不做承诺）。
    ///
    /// Windows 构建里不会构造它（`apply_own_window` 的 Linux 分支被 cfg 掉），
    /// 但界面/日志要给非 Windows 留出同一套文案。
    #[allow(dead_code)]
    Unsupported,
}

impl AffinityOutcome {
    /// 给界面/日志用的一句话。
    pub fn describe(self) -> &'static str {
        match self {
            Self::ExcludedFromCapture => "截屏防护已开启（截图/录屏里窗口为黑）",
            Self::MonitorOnly => "截屏防护降级（旧系统：捕获时黑屏）",
            Self::Failed => "⚠ 本机无法开启截屏防护（需 Win10 2004+），内容带学号水印可追溯",
            Self::Unsupported => "当前平台不支持截屏防护（仅水印可追溯）",
        }
    }
}

/// 依次尝试 0x11 → 0x01 → 失败。
///
/// `set` 是可注入的「设置一次 affinity」函数：返回 true 表示该级别被系统接受。
/// 抽出来是为了能在 CI（无窗口/无 Windows）里断言回退顺序与调用值。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn apply_with(mut set: impl FnMut(u32) -> bool) -> AffinityOutcome {
    if set(WDA_EXCLUDEFROMCAPTURE) {
        return AffinityOutcome::ExcludedFromCapture;
    }
    if set(WDA_MONITOR) {
        return AffinityOutcome::MonitorOnly;
    }
    AffinityOutcome::Failed
}

/// 包策略与 debug 逃生阀的合并结果。
///
/// `EES_CAPTURE_GUARD=0/1` 只在 debug 构建存在（与其它 `EES_*` 诊断变量同口径，
/// 统一经 crate 级 `diag_env` 访问），release 里整段不编译——否则等于给考生
/// 留了一个关掉防护的开关。
pub fn guard_enabled(package_policy: bool) -> bool {
    #[cfg(debug_assertions)]
    {
        if let Some(raw) = crate::diag_env::<String>("EES_CAPTURE_GUARD") {
            match raw.trim() {
                "0" => return false,
                "1" => return true,
                _ => {}
            }
        }
    }
    package_policy
}

/// 对当前进程的主窗口应用捕获排除。
#[cfg(windows)]
pub fn apply_own_window() -> AffinityOutcome {
    let Some(hwnd) = find_own_window() else {
        return AffinityOutcome::Failed;
    };
    apply_with(|level| unsafe {
        // SAFETY: hwnd 来自本进程窗口（find_own_window 已校验 pid），
        // 该 API 只读窗口属性、不转移所有权。
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowDisplayAffinity(hwnd, level) != 0
    })
}

/// 非 Windows：不做虚假承诺（X11/Wayland 没有可靠的窗口捕获排除）。
#[cfg(not(windows))]
pub fn apply_own_window() -> AffinityOutcome {
    AffinityOutcome::Unsupported
}

/// 找到本进程的主窗口句柄。
///
/// eframe 0.29 的 `CreationContext` 不直接给 HWND，所以用 Win32 自取：
/// 1. `GetActiveWindow()` —— 首帧窗口通常已激活，最省事；
/// 2. 校验 `GetWindowThreadProcessId == 当前进程`（防抓到别的程序）；
/// 3. 失败则 `FindWindowW(None, 品牌标题)` 兜底（窗口标题由 `run_native` 设为品牌名）。
#[cfg(windows)]
pub fn find_own_window() -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::Foundation::HWND;
    // windows-sys 0.61 把 GetActiveWindow 放在 Input 模块（不在 WindowsAndMessaging）。
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId};

    // 用 std 的 pid：少引一个 Win32 feature（GetCurrentProcessId 在 Threading 里）。
    let current = std::process::id();
    let is_ours = |hwnd: HWND| -> bool {
        if hwnd.is_null() {
            return false;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        pid == current
    };

    let active = unsafe { GetActiveWindow() };
    if is_ours(active) {
        return Some(active);
    }

    // 兜底：按标题找。标题在 `eframe::run_native` 里就是品牌名（见 gui::run）。
    let title: Vec<u16> = common::branding()
        .product
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let found = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    is_ours(found).then_some(found)
}

/// 水印文本：`学号 2021001 · 场次 #1 · 14:32:07`。
///
/// 时间由调用方传入（`HH:MM:SS`），保持纯函数可单测；实时刷新由界面每秒重绘驱动。
pub fn watermark_text(student_id: u64, session_id: u32, hhmmss: &str) -> String {
    format!("学号 {student_id} · 场次 #{session_id} · {hhmmss}")
}

/// 把 `format_unix_at_offset` 的 `YYYY-MM-DD HH:MM:SS` 取出 `HH:MM:SS`。
///
/// 拿不到预期格式时原样返回（宁可水印难看，也不要 panic 或空字符串——
/// 空水印等于没有追溯能力）。
pub fn hhmmss_from_datetime(datetime: &str) -> String {
    match datetime.split_once(' ') {
        Some((_, time)) if time.len() >= 8 => time[..8].to_string(),
        _ => datetime.to_string(),
    }
}

/// 水印平铺位置：从窗口左上到右下，步长 `step`，每行错开半格。
///
/// 纯函数，便于断言「覆盖整块答题区、不会漏大片空白」。
pub fn tile_positions(
    rect: eframe::egui::Rect,
    step: eframe::egui::Vec2,
) -> Vec<eframe::egui::Pos2> {
    let mut out = Vec::new();
    if step.x <= 1.0 || step.y <= 1.0 || !rect.is_positive() {
        return out;
    }
    // 上限防极端窗口（全屏 4K 且 step 很小）生成过多图元；水印不需要那么密。
    let cols = ((rect.width() / step.x).ceil() as i32).clamp(1, 40);
    let rows = ((rect.height() / step.y).ceil() as i32).clamp(1, 60);
    for row in 0..rows {
        let y = rect.top() + row as f32 * step.y;
        let x_off = if row % 2 == 0 { 0.0 } else { step.x * 0.5 };
        for col in 0..cols {
            let x = rect.left() + col as f32 * step.x + x_off;
            if x <= rect.right() && y <= rect.bottom() {
                out.push(eframe::egui::pos2(x, y));
            }
        }
    }
    out
}

/// 把水印画到窗口前景层：**只画字，不接收输入**（Painter 不参与命中测试）。
/// 水印网格间距：按**实际文本宽度**加大空隙，避免长学号（如 12 位）与相邻水印
/// 相互覆盖。旧实现固定 240×130，`学号 202408010620 · 场次 #1 · HH:MM:SS`
/// 这类长文本在 14px 下约 240px 宽，横向几乎首尾相接；手机拍照/截图看起来糊成一片。
///
/// 规则：横向 = 文本宽度 × 1.18 + 80（至少 260），纵向固定 170（原 130，降低密度）。
pub fn watermark_step(text_width: f32) -> eframe::egui::Vec2 {
    let x = (text_width * 1.18 + 80.0).max(260.0);
    eframe::egui::vec2(x, 170.0)
}

pub fn paint_watermark(ctx: &eframe::egui::Context, text: &str) {
    let painter = ctx.layer_painter(eframe::egui::LayerId::new(
        eframe::egui::Order::Foreground,
        eframe::egui::Id::new("exam_capture_watermark"),
    ));
    let rect = ctx.screen_rect();
    let color = eframe::egui::Color32::from_rgba_unmultiplied(110, 120, 140, 18); // alpha≈0.07
    let font = eframe::egui::FontId::proportional(14.0);
    let angle = std::f32::consts::FRAC_PI_4; // 顺时针 45°
    // 排版一次即可：文本每帧只随秒数变化，宽度与格子数无关；旧实现每个格子都排版一次。
    let galley = ctx.fonts(|f| f.layout_no_wrap(text.to_owned(), font.clone(), color));
    let step = watermark_step(galley.size().x);
    for pos in tile_positions(rect, step) {
        let mut shape = eframe::egui::epaint::TextShape::new(pos, galley.clone(), color);
        shape.angle = angle;
        painter.add(shape);
    }
}

/// 水印刷新用的「现在」：本机时间（与网络时间门禁无关，只用于追溯）。
pub fn now_hhmmss() -> String {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let text = common::timegate::format_unix_at_offset(unix, common::timegate::local_offset_secs());
    hhmmss_from_datetime(&text)
}

/// 审计日志文件名里的指纹段：**复用账本的消毒规则**（只保留 ASCII 字母数字
/// 前 8 位，防止来自包内 header 的指纹字符串拼进文件名造成路径穿越）。
///
/// 以前这里有一份与 `submission_ledger::fingerprint_short` 完全相同的实现，
/// 改一处漏一处会让切屏日志与账本文件名口径分叉（P3）。现在只有一个来源。
fn fingerprint_short(fingerprint: &str) -> String {
    crate::submission_ledger::fingerprint_short(fingerprint)
}

/// 切屏审计日志路径：与答题卡同目录，`focus-<学号>-<场次>-<试卷指纹前 8 位>.jsonl`。
///
/// C-P3-7：旧名字不含试卷指纹，同一学生在同一台机器用第二份包重考同一场次时，
/// 会把上一份卷的切屏次数回填进新卡（只多不少）。加上指纹段后两份卷的日志互不干扰。
pub fn focus_log_path(
    sheet_path: &std::path::Path,
    student_id: u64,
    session_id: u32,
    paper_fingerprint: &str,
) -> PathBuf {
    let file = format!(
        "focus-{student_id}-{session_id}-{}.jsonl",
        fingerprint_short(paper_fingerprint)
    );
    match sheet_path.parent() {
        Some(dir) => dir.join(file),
        None => PathBuf::from(file),
    }
}

/// 旧命名（不含试卷指纹）的日志路径：**只用于回填计数**，不再写入（C-P3-7）。
pub fn legacy_focus_log_path(
    sheet_path: &std::path::Path,
    student_id: u64,
    session_id: u32,
) -> PathBuf {
    let file = format!("focus-{student_id}-{session_id}.jsonl");
    match sheet_path.parent() {
        Some(dir) => dir.join(file),
        None => PathBuf::from(file),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affinity_falls_back_from_exclude_to_monitor() {
        // 正常系统：第一个就成功，不应调用第二次。
        let mut calls = Vec::new();
        let outcome = apply_with(|level| {
            calls.push(level);
            true
        });
        assert_eq!(outcome, AffinityOutcome::ExcludedFromCapture);
        assert_eq!(calls, vec![WDA_EXCLUDEFROMCAPTURE]);

        // 旧系统：0x11 被拒 → 回退 0x01。
        let mut calls = Vec::new();
        let outcome = apply_with(|level| {
            calls.push(level);
            level == WDA_MONITOR
        });
        assert_eq!(outcome, AffinityOutcome::MonitorOnly);
        assert_eq!(calls, vec![WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR]);

        // 都不支持：结果必须是 Failed（界面据此告警，不能假装成功）。
        let mut calls = Vec::new();
        let outcome = apply_with(|level| {
            calls.push(level);
            false
        });
        assert_eq!(outcome, AffinityOutcome::Failed);
        assert_eq!(calls, vec![WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR]);
    }

    #[test]
    fn watermark_text_has_student_session_and_time() {
        let text = watermark_text(2021001, 3, "14:32:07");
        assert_eq!(text, "学号 2021001 · 场次 #3 · 14:32:07");
        assert!(text.contains("2021001"));
        assert!(text.contains("#3"));
        assert!(text.contains("14:32:07"));
    }

    #[test]
    fn hhmmss_extracts_time_or_keeps_original() {
        assert_eq!(hhmmss_from_datetime("2026-12-03 14:32:07"), "14:32:07");
        // 格式不符时原样返回（空水印等于没有追溯能力）。
        assert_eq!(hhmmss_from_datetime("14:32:07"), "14:32:07");
        assert_eq!(hhmmss_from_datetime(""), "");
    }

    #[test]
    fn watermark_step_grows_with_long_ids() {
        // 短学号（如 2021001）与 12 位学号：后者必须更宽，且都不小于保底值。
        let short = watermark_step(150.0);
        let long = watermark_step(260.0);
        assert!(short.x >= 260.0 && short.y >= 170.0);
        assert!(
            long.x > short.x,
            "长文本必须放大横向间距：{long:?} vs {short:?}"
        );
        // 有上限意识：文本再长也不会无限膨胀（避免仅 1~2 列、失去覆盖意义）。
        assert!(watermark_step(10_000.0).x <= 10_000.0 * 1.18 + 80.0);
    }

    #[test]
    fn tiles_cover_the_whole_area() {
        let rect = eframe::egui::Rect::from_min_size(
            eframe::egui::pos2(0.0, 0.0),
            eframe::egui::vec2(800.0, 600.0),
        );
        let tiles = tile_positions(rect, eframe::egui::vec2(240.0, 130.0));
        assert!(!tiles.is_empty());
        // 四个角附近都要有水印，不能只盖住左上。
        assert!(tiles.iter().any(|p| p.y <= 1.0 && p.x <= 1.0));
        assert!(tiles.iter().any(|p| p.y >= 600.0 - 130.0));
        assert!(tiles.iter().any(|p| p.x >= 800.0 - 240.0));
        // 每行错开半格（相邻两行的起始 x 不同）。
        assert!(tiles.iter().any(|p| p.x > 0.0));
    }

    #[test]
    fn degenerate_rect_does_not_panic_or_spam() {
        let empty = eframe::egui::Rect::from_min_size(
            eframe::egui::pos2(0.0, 0.0),
            eframe::egui::vec2(0.0, 0.0),
        );
        assert!(tile_positions(empty, eframe::egui::vec2(240.0, 130.0)).is_empty());
        // 极小步长要夹住上限，不能生成海量图元。
        let big = eframe::egui::Rect::from_min_size(
            eframe::egui::pos2(0.0, 0.0),
            eframe::egui::vec2(4000.0, 3000.0),
        );
        let tiles = tile_positions(big, eframe::egui::vec2(1.0, 1.0));
        assert!(tiles.len() <= 40 * 60);
    }

    #[test]
    fn focus_log_path_sits_next_to_answer_sheet() {
        let sheet = PathBuf::from("dir/answers-2021001-1-abcd1234.eea");
        // C-P3-7：文件名必须带试卷指纹前 8 位，两份卷的切屏计数互不干扰。
        let log = focus_log_path(&sheet, 2021001, 1, "91d7055714f35f87");
        assert_eq!(log, PathBuf::from("dir/focus-2021001-1-91d70557.jsonl"));
        // 旧命名路径保留给回填用（新名字不含它，两份日志会一起统计）。
        let legacy = legacy_focus_log_path(&sheet, 2021001, 1);
        assert_eq!(legacy, PathBuf::from("dir/focus-2021001-1.jsonl"));
        assert_ne!(log, legacy);

        // 指纹必须消毒：不能把路径分隔符/`..` 拼进文件名。
        let weird = focus_log_path(&sheet, 2021001, 1, "../../etc/passwd");
        assert_eq!(weird, PathBuf::from("dir/focus-2021001-1-etcpassw.jsonl"));
        assert!(!weird.to_string_lossy().contains(".."));
    }

    /// P3：切屏日志与账本必须共用**同一份**指纹消毒规则（以前是两份拷贝）。
    #[test]
    fn fingerprint_short_is_shared_with_submission_ledger() {
        for raw in [
            "91d7055714f35f87",
            "../../etc/passwd",
            "",
            "中文-ASCII_1234",
        ] {
            assert_eq!(
                fingerprint_short(raw),
                crate::submission_ledger::fingerprint_short(raw),
                "切屏日志与账本取指纹段的口径必须一致（{raw:?}）"
            );
        }
        assert_eq!(fingerprint_short("91d7055714f35f87"), "91d70557");
        assert_eq!(fingerprint_short(""), "unknown", "空指纹要有稳定兜底");
    }
}
