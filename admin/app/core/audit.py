"""工程审计日志：追加写 + 哈希链，改一行就会断链。

## 哈希链能发现什么、不能发现什么

每条记录的 `hash` = blake2s(上一条记录的规范化 JSON)，`prev` 指向上一条的 hash。
单文件内改一行、删中间某个月的文件，都会断链。跨月换文件时新文件的第一条 `prev`
接**上一份文件的尾哈希**（旧版日志每月都从 `prev=""` 重新起链，无法追溯，
`verify_chain` 会把它按独立分段校验）。

**最新一份日志被整份删除/清空**没有后继可校验——只靠"现存文件互相链接"永远发现
不了。所以每次 append 之后还会在目录里维护一个独立锚点 `audit-anchor.json`，
记录"最后写入的日志文件名 + 尾哈希"：

- 最新日志被删 → 锚点指向的文件不存在；
- 最新日志被清空/截掉尾部 → 文件尾哈希与锚点不一致；
- 删掉最新日志后**再**写新记录 → 新文件的 `prev` 从锚点尾哈希接起，
  而不是从"现存最新文件"接起，删除痕迹会继续表现为跨文件断链。

锚点与日志在同一目录：把两者**一起**删除仍然无法发现（无外部可信时间戳时这是
哈希链的固有限制），但"只删最新一份日志"这个最常见场景已经被覆盖。旧版本工程
（没有锚点）仍然只能发现中间月份缺失，界面会如实提示这一边界。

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

from app.core.fsutil import atomic_write

#: 日志文件名模式（按文件名排序即时间顺序：audit-YYYYMM.jsonl）。
AUDIT_GLOB = "audit-*.jsonl"
#: 审计锚点：与日志同目录，记录最后写入的文件名与尾哈希（见模块注释）。
ANCHOR_NAME = "audit-anchor.json"
ANCHOR_VERSION = 1


def audit_anchor_path(directory: Path) -> Path:
    """审计锚点文件路径（存在性本身说明该目录是否受锚点保护）。"""
    return Path(directory) / ANCHOR_NAME


def has_anchor(directory: Path) -> bool:
    """目录里是否有审计锚点（旧版本工程没有；界面据此如实说明校验边界）。"""
    return audit_anchor_path(directory).is_file()


def _read_anchor(directory: Path) -> dict | None:
    try:
        data = json.loads(audit_anchor_path(directory).read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError):
        return None
    return data if isinstance(data, dict) else None


def _anchor_fields(anchor: dict) -> tuple[str, str]:
    last_file = anchor.get("last_file")
    last_tail = anchor.get("last_tail")
    return (
        last_file if isinstance(last_file, str) else "",
        last_tail if isinstance(last_tail, str) else "",
    )


def _anchor_is_broken(anchor: dict, directory: Path) -> bool:
    """锚点记录的"最新日志"是否已经不存在或尾哈希对不上。"""
    last_file, last_tail = _anchor_fields(anchor)
    if not last_file or not last_tail:
        return False
    path = Path(directory) / last_file
    if not path.is_file():
        return True
    return _tail_line_hash(path) != last_tail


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
        # 本月还没有日志（或无记录）：优先用锚点记录的"真实最新尾哈希"接链。
        # 为什么不是先扫现存文件：最新一份日志被整份删除后，现存文件之间仍然自洽；
        # 若新文件接到"现存最新"上，删除痕迹就被彻底抹掉。接到锚点尾哈希上，
        # verify_chain 才能继续报"跨文件断链"。
        anchor = _read_anchor(self.directory)
        if anchor is not None and _anchor_is_broken(anchor, self.directory):
            _, anchored_tail = _anchor_fields(anchor)
            if anchored_tail:
                return anchored_tail
        previous = sorted(self.directory.glob(AUDIT_GLOB))
        for cand in reversed(previous):
            if cand != self.path:
                return _tail_line_hash(cand)
        return ""

    def _write_anchor(self, tail: str) -> None:
        """写入/更新审计锚点。

        失败只可能是目录写不进去（那 append 本身已经失败了）或并发删除；锚点只是
        额外防线，不能反过来让审计事件丢失，所以这里吞掉 OSError——`verify_chain`
        在没有锚点时会如实提示"无法校验最新一份是否被整份删除"。
        """
        payload = {
            "version": ANCHOR_VERSION,
            "last_file": self.path.name,
            "last_tail": tail,
            "updated": datetime.now(UTC).isoformat(timespec="seconds"),
        }
        try:
            atomic_write(
                audit_anchor_path(self.directory),
                (json.dumps(payload, ensure_ascii=False, sort_keys=True) + "\n").encode("utf-8"),
                mode=0o600,
            )
        except OSError:
            pass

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
        # 日志含学号、题号、绝对路径：按 0600 **创建**（与崩溃日志/工程文件同口径），
        # Windows 上 mode 参数被忽略（ACL 由用户私有目录兜底），失败仍能正常写。
        try:
            fd = os.open(self.path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        except OSError:
            fd = -1
        stream = (
            os.fdopen(fd, "a", encoding="utf-8", newline="\n")
            if fd >= 0
            else open(self.path, "a", encoding="utf-8", newline="\n")
        )
        with stream as f:
            f.write(json.dumps(entry, ensure_ascii=False, sort_keys=True) + "\n")
            f.flush()
            # 审计记录必须落盘：断电丢掉的最后一条往往正是追责要用的那条。
            os.fsync(f.fileno())
        self._last = digest
        self._write_anchor(digest)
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

    除了单文件内断链，还检查跨月链接与审计锚点：

    - 中间月份被整份删除 → 后续文件的第一条 `prev` 对不上，报"跨文件断链"；
    - **最新一份**被整份删除/清空 → 没有后继文件，靠 `audit-anchor.json` 记录的
      文件名与尾哈希发现（新版本日志才有锚点；旧工程会在界面提示该边界）。
    """
    problems: list[str] = []
    files = sorted(Path(directory).glob(AUDIT_GLOB))
    anchor = _read_anchor(Path(directory))
    if not files:
        anchored_file, _ = _anchor_fields(anchor or {})
        if anchored_file:
            return False, [
                f"目录里没有审计日志，但审计锚点记录的最新日志是 {anchored_file}——"
                "日志很可能被整份删除。"
            ]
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
    # 锚点校验：补上"最新一份没有后继文件"这个哈希链盲区。
    if anchor is not None:
        anchored_file, anchored_tail = _anchor_fields(anchor)
        if anchored_tail:
            anchored_path = Path(directory) / anchored_file if anchored_file else None
            if anchored_path is None or not anchored_path.is_file():
                problems.append(
                    f"审计锚点记录的最新日志 {anchored_file or '（未记录文件名）'} 不存在"
                    "（可能被整份删除）"
                )
                ok = False
            elif _tail_line_hash(anchored_path) != anchored_tail:
                problems.append(
                    f"{anchored_path.name}: 最新日志尾哈希与审计锚点不一致"
                    "（最后几条记录被删/被改，或文件被整份清空）"
                )
                ok = False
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
