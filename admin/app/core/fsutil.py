"""通用文件写入工具（**零第三方依赖**）：原子写 + 权限收紧。

## 为什么单独放一个模块，而不是留在 `secure.py`

`atomic_write` / `restrict_permissions` 是"把文件安全地写到磁盘"的一般能力，
被 CSV 导出、判分导出、监考名单、PIN 表这些**与加密无关**的界面路径使用。
v1.13.4 把文件写入统一到 `secure.py`（那里强依赖 `argon2` + `cryptography`）之后，
打包漏带 `cryptography` 时这些导出路径会在 `import` 阶段抛 `ImportError`——
其中监考名单的写入发生在"启动网页考试服务"的槽里，异常直接从槽里抛出，
服务就起不来了。本项目明确允许"本机缺加密依赖 → 明文降级"（见
`state.save` 的 `ModuleNotFoundError` 分支），所以通用写盘不能绑死加密依赖。

`secure.py` 仍然从本模块 re-export 这两个名字（`from app.core.fsutil import ...`），
因此旧的 `secure.atomic_write` 调用点/测试不受影响。
"""

from __future__ import annotations

import itertools
import os
from pathlib import Path

#: 临时文件名序号：同一目标的并发写（例如后台签发收据与「导出私钥」撞同一路径）
#: 必须各写各的临时文件，否则先 replace 的那个会把对方半截内容顶上目标位置。
_TMP_SEQ = itertools.count(1)


def atomic_write(path: Path, data: bytes, mode: int | None = None) -> None:
    """原子写：先写唯一临时文件，flush + fsync 后再 `os.replace`。

    为什么不能直接 `path.write_bytes(data)`：`.eekey` 是主密钥的**唯一备份**、
    `receipt-key.pem` 是收据签名私钥。直接覆盖写时断电/崩溃会留下半截文件，
    而错误要到「恢复主密钥 / 签发收据」时才暴露——那时已经没有可恢复的源。
    先写临时文件再替换，最坏结果是「还是旧文件」，而不是「文件坏了」。

    `mode` 非空时用 `os.open` 按该权限**创建**临时文件（私钥用 0600）：
    先按 umask 创建再 chmod 会留下一个几毫秒的「别人可读」窗口。

    失败时清理临时文件并原样抛出：调用方（管理端界面）要把异常显示给老师。
    """
    tmp = path.with_name(f"{path.name}.{os.getpid()}.{next(_TMP_SEQ)}.tmp")
    try:
        if mode is None:
            with open(tmp, "wb") as f:
                f.write(data)
                f.flush()
                os.fsync(f.fileno())
        else:
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode)
            with os.fdopen(fd, "wb") as f:
                f.write(data)
                f.flush()
                os.fsync(f.fileno())
        os.replace(tmp, path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def restrict_permissions(path: Path) -> str | None:
    """把文件权限收到「仅当前用户」（0600）；成功返回 None，失败返回警告文案。

    为什么返回警告而不是静默 `except OSError: pass`：Windows 上 `chmod` 只切
    「只读」位、并不会设置 ACL（文件本来就在用户私有的 `%LOCALAPPDATA%` 下，
    失败不致命），但**静默吞掉**会让「权限没收紧」这件事永远没人知道；
    收据私钥、PIN 表这类敏感文件必须让调用方有机会提示老师。
    """
    try:
        path.chmod(0o600)
    except OSError as e:
        return f"无法把 {path} 的权限收紧到 0600：{e}"
    return None
