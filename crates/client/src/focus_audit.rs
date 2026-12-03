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
    /// 第一次写失败的原因（只告警一次，避免刷屏）。
    warned: bool,
}

impl FocusAudit {
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置落盘路径（解锁成功、答题卡路径确定后调用）。
    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
    }

    pub fn blur_count(&self) -> u32 {
        self.blur_count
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
            // 写盘失败不能阻断作答；但必须留下痕迹（老师可能以为没有切屏）。
            if !self.warned {
                self.warned = true;
                eprintln!("⚠ 切屏审计写入失败（不影响作答）：{}：{e}", path.display());
            }
        }
    }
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
}
