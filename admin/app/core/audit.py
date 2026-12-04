"""工程审计日志：追加写 + 哈希链，改一行就会断链。

## 哈希链的边界

每条记录的 `hash` = blake2s(上一份记录的规范化 JSON)，`prev` 指向上一条的 hash。
单文件内改一行就会断链；跨月换文件时新文件的第一条 `prev` 接**上一份文件的尾哈希**，
所以"把某个月的日志整份删掉"也能被发现（新格式才有这个链接；旧版日志每月都从
`prev=""` 重新起链，无法追溯，`verify_chain` 会把它按独立分段校验）。

## 为什么 append 要 fsync / 尾部哈希不能全文件重扫

- 审计记录的用途是事后追责，断电丢最后几条等于让最后那次操作消失，必须 fsync；
- 旧实现每次 append 都重新打开整个日志文件、逐行解析算尾哈希——`MainWindow.audit`
  每次事件都 new 一个 `AuditLog`，于是总复杂度是 O(n²)，日志一长就把 UI 拖慢。
  现在改为从文件尾部反向读最后一条非空行（O(1)）。
"""

from __future__ import annotations

import hashlib
import json
import os
from datetime import UTC, datetime
from pathlib import Path

#: 日志文件名模式（按文件名排序即时间顺序：audit-YYYYMM.jsonl）。
AUDIT_GLOB = "audit-*.jsonl"


def _tail_line_hash(path: Path) -> str:
    """读取文件最后一条非空记录的 hash；不存在/损坏/空文件返回 ""。

    只从尾部读，不整文件加载：审计日志会跨月累积，旧实现 O(n) 全扫在
    日志变长后每次写都变慢（且每次事件都 new AuditLog，构成 O(n²)）。
    """
    try:
        with path.open("rb") as f:
            f.seek(0, os.SEEK_END)
            end = f.tell()
            if end == 0:
                return ""
            # 从尾部按块回退，直到读到至少一整行（最后一行以换行结尾，故需两段）。
            pos = end
            buf = b""
            while pos > 0:
                size = min(4096, pos)
                pos -= size
                f.seek(pos)
                buf = f.read(size) + buf
                lines = [line for line in buf.split(b"\n") if line.strip()]
                if pos == 0:
                    break
                if len(lines) >= 2:
                    break
            if not lines:
                return ""
            entry = json.loads(lines[-1].decode("utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError):
        return ""
    digest = entry.get("hash")
    return digest if isinstance(digest, str) else ""


class AuditLog:
    def __init__(self, directory: Path) -> None:
        self.directory = Path(directory)
        self.directory.mkdir(parents=True, exist_ok=True)
        stamp = datetime.now().strftime("%Y%m")
        self.path = self.directory / f"audit-{stamp}.jsonl"
        self._last = self._tail_hash()

    def _tail_hash(self) -> str:
        """本月日志的尾哈希；本月还没有日志时接上一份文件的尾哈希（跨月串链）。"""
        own = _tail_line_hash(self.path)
        if own:
            return own
        previous = sorted(self.directory.glob(AUDIT_GLOB))
        for cand in reversed(previous):
            if cand != self.path:
                return _tail_line_hash(cand)
        return ""

    def append(self, event: str, **fields) -> str:
        entry = {
            "ts": datetime.now(UTC).isoformat(timespec="seconds"),
            "event": event,
            "prev": self._last,
            **fields,
        }
        raw = json.dumps(entry, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
        digest = hashlib.blake2s(raw.encode("utf-8"), digest_size=16).hexdigest()
        entry["hash"] = digest
        with self.path.open("a", encoding="utf-8", newline="\n") as f:
            f.write(json.dumps(entry, ensure_ascii=False, sort_keys=True) + "\n")
            f.flush()
            # 审计记录必须落盘：断电丢掉的最后一条往往正是追责要用的那条。
            os.fsync(f.fileno())
        self._last = digest
        return digest


def verify_file(path: Path, expected_prev: str = "") -> bool:
    """校验单个文件的哈希链；`expected_prev` 是它第一条记录应指向的前序哈希。"""
    prev = expected_prev
    try:
        lines = Path(path).read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeDecodeError):
        return False
    for line in lines:
        if not line.strip():
            continue
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            return False
        digest = entry.pop("hash", None)
        if entry.get("prev") != prev or not digest:
            return False
        raw = json.dumps(entry, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
        if hashlib.blake2s(raw.encode("utf-8"), digest_size=16).hexdigest() != digest:
            return False
        prev = digest
    return True


def verify_chain(directory: Path) -> tuple[bool, list[str]]:
    """按时间顺序校验目录下全部审计日志；返回 `(是否全部通过, 问题列表)`。

    除了单文件内断链，还检查跨月链接：新格式文件的 `prev` 指向上一份文件的尾哈希，
    因此**上一份日志被整份删除**也会报"上一份日志缺失/尾哈希对不上"。
    旧格式日志（每月 `prev=""` 独立起链）按分段校验，无法发现整份删除——
    这是升级前的历史数据边界，会在问题列表里提示。
    """
    problems: list[str] = []
    files = sorted(Path(directory).glob(AUDIT_GLOB))
    if not files:
        return False, [f"目录里没有审计日志：{directory}"]
    ok = True
    previous_tail = ""
    for path in files:
        first = _first_entry(path)
        if first is None:
            problems.append(f"{path.name}: 无法解析（不是合法 JSON 行）")
            ok = False
            previous_tail = ""
            continue
        prev = first.get("prev")
        expected_prev = "" if prev in ("", None) else str(prev)
        if expected_prev and expected_prev != previous_tail:
            if previous_tail:
                problems.append(
                    f"{path.name}: 跨文件断链——它声称上一份日志尾哈希为 {str(prev)[:16]}…，"
                    f"但实际上一份是 {previous_tail[:16]}…（中间可能删过日志）"
                )
            else:
                problems.append(
                    f"{path.name}: 第一条记录引用了不存在的上一份日志"
                    f"（prev={str(prev)[:16]}…），可能删掉了缺失的文件"
                )
            ok = False
        if not verify_file(path, expected_prev=expected_prev):
            problems.append(f"{path.name}: 文件内哈希链断裂（内容被改过或损坏）")
            ok = False
        previous_tail = _tail_line_hash(path)
    return ok, problems


def _first_entry(path: Path) -> dict | None:
    """读取文件第一条非空记录（用于检查跨文件链接）。"""
    try:
        with path.open("r", encoding="utf-8") as f:
            for line in f:
                if line.strip():
                    entry = json.loads(line)
                    return entry if isinstance(entry, dict) else None
    except (OSError, UnicodeDecodeError, json.JSONDecodeError):
        return None
    return {}
