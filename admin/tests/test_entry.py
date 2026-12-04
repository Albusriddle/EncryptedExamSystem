"""启动入口接线：正常启动与 --dump-ui 共用含默认题库的新工程构造。"""

from __future__ import annotations

from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]


def test_launch_uses_default_project_constructor() -> None:
    src = (ROOT / "admin" / "app" / "main.py").read_text(encoding="utf-8")

    assert src.count("win = MainWindow()") == 2, "正常启动与诊断必须使用相同的默认工程"
    assert "MainWindow(autoload" not in src, "不再有 autoload 参数"


def test_crash_log_rotates_and_does_not_grow_forever(tmp_path: Path) -> None:
    """崩溃日志必须有轮转：无限 append 会写满磁盘、也留不住旧栈（P3-15）。"""
    pytest.importorskip("PySide6")
    from app.main import CRASH_LOG_MAX_BYTES, append_crash_log, rotate_crash_log

    log = tmp_path / "admin-crash.log"
    append_crash_log(log, "第一次崩溃")
    assert "第一次崩溃" in log.read_text(encoding="utf-8")

    # 写超阈值 → 轮转成 .1，新日志只有新内容
    log.write_text("x" * (CRASH_LOG_MAX_BYTES + 1), encoding="utf-8")
    rotate_crash_log(log)
    assert not log.exists() or log.stat().st_size < CRASH_LOG_MAX_BYTES
    rotated = log.with_name("admin-crash.log.1")
    assert rotated.is_file() and rotated.stat().st_size > CRASH_LOG_MAX_BYTES

    # 再次超过阈值：.1 → .2，不会无限增长
    append_crash_log(log, "第二次崩溃")
    assert log.stat().st_size > 0
    log.write_text("y" * (CRASH_LOG_MAX_BYTES + 1), encoding="utf-8")
    rotate_crash_log(log)
    assert rotated.with_name("admin-crash.log.2").is_file()


def test_crash_log_does_not_rotate_small_file(tmp_path: Path) -> None:
    pytest.importorskip("PySide6")
    from app.main import append_crash_log, rotate_crash_log

    log = tmp_path / "admin-crash.log"
    append_crash_log(log, "小日志")
    rotate_crash_log(log)
    assert log.is_file() and not log.with_name("admin-crash.log.1").exists()
