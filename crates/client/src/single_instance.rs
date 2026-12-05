//! 单实例互斥：同一台机器只允许一个学生端 GUI 在运行（P1）。
//!
//! ## 为什么必须有
//!
//! 考试日学生"点了两下没反应又双击"是真实场景。两个实例会共用同一张答题卡：
//! 各自在内存里作答、各自自动保存，最后写盘的是后关闭的那个——**两台窗口的答案
//! 互相覆盖**，且 `common::answer_sheet::write_atomic` 的临时名是固定的
//! `path.with_extension("tmp")`，两个进程交错 rename 还可能留下半份内容。
//!
//! ## 实现
//!
//! 用用户数据目录下的 lock 文件 + [`std::fs::File::try_lock`]（Rust 1.89 稳定，
//! Windows 上是 `LockFileEx`、其它平台是 `flock`）。进程退出（含崩溃）时操作系统
//! 释放锁，不会留下"永远打不开"的僵尸锁——这正是比 `create_new` 互斥文件好的地方。
//!
//! 只在 **GUI 模式**取锁：教师的 `--reset-submission` 等 CLI 操作应与 GUI 互不干扰
//! （教师完全可能在学生端开着的时候现场重置账本）。
//!
//! 取锁失败（目录不可写等）**不阻断启动**：不能因为一个辅助保护让考场机打不开卷。

use std::path::{Path, PathBuf};

/// 单实例锁的持有者；Drop 时解锁（进程退出时 OS 也会兜底释放）。
pub struct InstanceLock {
    file: std::fs::File,
}

impl InstanceLock {
    /// 尝试在 `path` 上取独占锁。
    ///
    /// - `Ok(Some(_))`：拿到锁，可以启动；
    /// - `Ok(None)`：已有另一个实例在运行，调用方应提示后退出；
    /// - `Err(_)`：锁文件本身不可用（目录不可写等），调用方应警告后继续启动。
    pub fn acquire(path: &Path) -> std::io::Result<Option<Self>> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => {
                // 锁文件内容只用于排障（谁占用着）：写失败不影响锁本身。
                write_lock_info(&file);
                Ok(Some(Self { file }))
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // 显式解锁便于"关掉窗口立刻再开"；失败也无所谓（drop 后 OS 会释放）。
        let _ = self.file.unlock();
    }
}

/// 把 pid 与启动时间写进锁文件（尽力而为，纯排障用）。
fn write_lock_info(file: &std::fs::File) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = file;
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(file, "pid={} started_unix={now}", std::process::id());
}

/// 默认锁文件路径：`<用户数据目录>/client.lock`。
///
/// 与答题卡同目录层级（用户数据目录），不写 exe 目录：考试包可能在只读介质上。
pub fn default_lock_path() -> Option<PathBuf> {
    crate::paths::user_data_dir().map(|dir| dir.join("client.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        // 不用 std::env::temp_dir()：本机 MSYS 环境下它指向 /tmp，原生进程写不进去。
        let dir = PathBuf::from("target")
            .join("single-instance-tests")
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 第二个实例必须被拒绝；第一个实例 drop（窗口关闭）后必须能重新获取。
    #[test]
    fn second_instance_is_refused_and_lock_released_on_drop() {
        let dir = tmp("second-instance");
        let path = dir.join("client.lock");

        let first = InstanceLock::acquire(&path)
            .expect("创建锁文件应成功")
            .expect("第一个实例必须拿到锁");
        assert!(path.is_file(), "锁文件应真实存在");

        assert!(
            InstanceLock::acquire(&path)
                .expect("第二个实例打开锁文件应成功")
                .is_none(),
            "已有实例在运行时，第二个实例必须被拒绝"
        );

        drop(first);
        assert!(
            InstanceLock::acquire(&path)
                .expect("释放后重新打开应成功")
                .is_some(),
            "第一个实例退出（drop）后必须能再次获取锁"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 锁文件父目录不存在时要自动创建（首次运行的用户数据目录可能还不存在）。
    #[test]
    fn lock_file_parent_is_created() {
        let dir = tmp("nested");
        let path = dir.join("deep").join("nested").join("client.lock");
        let lock = InstanceLock::acquire(&path).expect("父目录应被自动创建");
        assert!(lock.is_some(), "首次运行必须能创建锁");
        assert!(path.is_file(), "锁文件应真实存在");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
