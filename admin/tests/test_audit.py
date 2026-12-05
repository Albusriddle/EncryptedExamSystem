"""审计日志哈希链（含审计锚点：最新一份被删/清空必须能被发现）。"""

from __future__ import annotations

import json
import os
from pathlib import Path

from app.core import audit as audit_mod
from app.core.audit import ANCHOR_NAME, AuditLog, has_anchor, verify_chain, verify_file


def test_append_and_verify(tmp_path: Path) -> None:
    log = AuditLog(tmp_path)
    log.append("open_project", path="a.eesproj")
    log.append("manual_score", student=1, qid="q1", old=0, new=2)
    assert verify_file(log.path)
    lines = log.path.read_text(encoding="utf-8").splitlines()
    assert len(lines) == 2
    assert '"prev":""' in lines[0] or '"prev": ""' in lines[0]


def test_tamper_detected(tmp_path: Path) -> None:
    log = AuditLog(tmp_path)
    log.append("open_project", path="a.eesproj")
    log.append("save_project", path="a.eesproj")
    text = log.path.read_text(encoding="utf-8").replace('"a.eesproj"', '"b.eesproj"', 1)
    log.path.write_text(text, encoding="utf-8")
    assert not verify_file(log.path)


def test_audit_log_is_created_with_0600(tmp_path: Path, monkeypatch) -> None:
    """日志含学号/题号/绝对路径，创建时就该是 0600（与崩溃日志同口径）。"""
    captured: dict[str, int] = {}
    real_open = audit_mod.os.open

    def spy(path, flags, mode=0o777):  # noqa: ANN001
        if str(path).endswith(".jsonl"):
            captured["mode"] = mode
        return real_open(path, flags, mode)

    monkeypatch.setattr(audit_mod.os, "open", spy)
    AuditLog(tmp_path).append("open_project", path="a")
    assert captured.get("mode") == 0o600


# ---------------------------------------------------------------- 审计锚点


def _two_month_logs(tmp_path: Path) -> tuple[Path, AuditLog]:
    """造出"上个月 + 本月"两份日志，返回 (上个月文件, 本月 AuditLog)。

    做法与真实跨月一致：先写一份本月日志，把它改名为上个月的文件名，再新建本月日志
    ——新文件的第一条 prev 会接锚点里记录的上个月尾哈希。
    """
    log = AuditLog(tmp_path)
    log.append("open_project", path="a.eesproj")
    previous = tmp_path / "audit-202501.jsonl"
    log.path.rename(previous)
    current = AuditLog(tmp_path)
    current.append("save_project", path="a.eesproj")
    return previous, current


def test_append_creates_anchor(tmp_path: Path) -> None:
    log = AuditLog(tmp_path)
    log.append("open_project", path="a")
    assert has_anchor(tmp_path)
    anchor = json.loads((tmp_path / ANCHOR_NAME).read_text(encoding="utf-8"))
    assert anchor["last_file"] == log.path.name
    assert anchor["last_tail"] == log._last


def test_chain_with_anchor_verifies(tmp_path: Path) -> None:
    _two_month_logs(tmp_path)
    ok, problems = verify_chain(tmp_path)
    assert ok, problems


def test_deleting_newest_log_is_detected(tmp_path: Path) -> None:
    """删掉最新一份日志后，现存文件之间自洽——必须靠锚点发现。"""
    _previous, current = _two_month_logs(tmp_path)
    assert verify_chain(tmp_path)[0]
    current.path.unlink()
    ok, problems = verify_chain(tmp_path)
    assert not ok, "最新一份日志被整份删除却仍报通过"
    assert any("不存在" in p for p in problems), problems


def test_emptying_newest_log_is_detected(tmp_path: Path) -> None:
    """最新日志被清空成 0 字节：跨文件链接仍自洽，必须靠锚点尾哈希发现。"""
    _previous, current = _two_month_logs(tmp_path)
    current.path.write_text("", encoding="utf-8")
    ok, problems = verify_chain(tmp_path)
    assert not ok, "最新一份日志被清空却仍报通过"
    assert any("尾哈希" in p for p in problems), problems


def test_truncating_newest_log_is_detected(tmp_path: Path) -> None:
    """删掉最新日志的最后几条记录（保留前面几条）也必须被发现。"""
    _previous, current = _two_month_logs(tmp_path)
    lines = current.path.read_text(encoding="utf-8").splitlines()
    current.path.write_text("\n".join(lines[:-1]) + "\n", encoding="utf-8")
    ok, problems = verify_chain(tmp_path)
    assert not ok
    assert any("尾哈希" in p for p in problems), problems


def test_append_after_newest_deleted_keeps_evidence(tmp_path: Path) -> None:
    """删掉最新日志后再写新记录：新记录必须接锚点尾哈希，删除痕迹不能被抹平。"""
    _previous, current = _two_month_logs(tmp_path)
    deleted_prev = current.path.read_text(encoding="utf-8").splitlines()[0]
    current.path.unlink()

    again = AuditLog(tmp_path)
    again.append("save_project", path="b.eesproj")
    new_first = json.loads(again.path.read_text(encoding="utf-8").splitlines()[0])
    # 新文件绝不能把 prev 重置成空（那会把它伪装成"第一份日志"）
    assert new_first["prev"] != ""
    assert json.loads(deleted_prev)["prev"] != new_first["prev"]
    ok, problems = verify_chain(tmp_path)
    assert not ok, "删除最新日志后新写入的记录把证据抹平了"
    assert any("跨文件断链" in p for p in problems), problems


def test_delete_everything_is_reported_with_anchor_evidence(tmp_path: Path) -> None:
    """日志全删光：不能只说"目录里没有日志"，要指出锚点记录的最新文件。"""
    _previous, current = _two_month_logs(tmp_path)
    for path in tmp_path.glob("audit-*.jsonl"):
        path.unlink()
    ok, problems = verify_chain(tmp_path)
    assert not ok
    assert any(current.path.name in p for p in problems), problems


def test_audit_log_tail_hash_is_cheap(tmp_path: Path) -> None:
    """尾哈希只读文件尾部，不整文件重扫（O(1)）。"""
    log = AuditLog(tmp_path)
    log.append("open_project", path="a")
    # 追加一条超长（跨多个 4096 读块）的记录后再取尾哈希，必须仍能解析。
    log.append("save_project", path="x" * 9000)
    assert verify_chain(tmp_path)[0]


def test_anchor_name_does_not_collide_with_log_glob(tmp_path: Path) -> None:
    """锚点不能命中审计日志的 glob（否则会被当成日志校验/被 show_audit 计数）。"""
    log = AuditLog(tmp_path)
    log.append("open_project", path="a")
    anchor = tmp_path / ANCHOR_NAME
    assert not anchor.match("audit-*.jsonl"), "锚点文件名不能被日志 glob 命中"
    assert [p.name for p in tmp_path.glob("audit-*.jsonl")] == [log.path.name]


def test_old_project_without_anchor_still_verifies(tmp_path: Path) -> None:
    """旧版本日志没有锚点：链本身没问题时必须照常通过（界面另行提示校验边界）。"""
    log = AuditLog(tmp_path)
    log.append("open_project", path="a")
    (tmp_path / ANCHOR_NAME).unlink()
    assert not has_anchor(tmp_path)
    ok, problems = verify_chain(tmp_path)
    assert ok, problems


def test_anchor_file_is_not_world_readable_after_creation(tmp_path: Path) -> None:
    """锚点本身不含敏感内容，但同样不应沿用宽松 umask（非 Windows 上验证 0600）。"""
    log = AuditLog(tmp_path)
    log.append("open_project", path="a")
    if os.name != "nt":
        anchor = tmp_path / ANCHOR_NAME
        assert anchor.stat().st_mode & 0o777 == 0o600
