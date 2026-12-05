"""测试会话的收尾保护。

## 为什么需要这个

CI 上（`QT_QPA_PLATFORM=offscreen`）出现过这种现象：

    ............................................... [100%]
    119 passed in 0.80s
    ##[error]Process completed with exit code 139

139 = 128 + 11（SIGSEGV）。也就是说**所有测试都跑完了**，崩溃发生在
解释器退出阶段——PySide6 销毁 QApplication / Qt 平台插件时的已知问题，
与被测代码无关。

`os._exit` 会跳过 Python 与 Qt 的 teardown，从而绕开这个崩溃；
退出码仍取自 pytest 的 `exitstatus`，所以**真实失败照常是失败**。

只在 offscreen（CI 无头环境）下启用；本地开发不受影响。
"""

from __future__ import annotations

import os
import sys

import pytest


def pytest_sessionfinish(session: pytest.Session, exitstatus: int) -> None:
    if os.environ.get("QT_QPA_PLATFORM") != "offscreen":
        return
    # `--collect-only` 不创建任何 Qt 对象，没有 teardown 崩溃要绕；而 os._exit 会
    # 抢在终端报告器写「N tests collected」之前退出 —— 发布预检里的
    # 「收集数 == 基线」meta 断言就是因此读不到输出（Linux CI 实踩，Windows 不走这条分支）。
    if getattr(session.config.option, "collectonly", False):
        return
    # Windows 上跳过：PySide6 的 teardown 在 Windows 是正常的，而 os._exit 会在
    # ExitProcess 的 DLL detach 阶段触发 access violation（CI 实测：全部测试通过，
    # 收尾时 "Windows fatal exception: access violation" → 退出码 1）。
    if sys.platform == "win32":
        return
    sys.stdout.flush()
    sys.stderr.flush()
    # 只有全过才跳过 teardown；有失败时必须让 pytest 把失败摘要/用例名打印出来，
    # 否则 CI 只看到「failures=1」却不知道是哪个用例（Qt 退出崩溃本来就是非 0，
    # 不会把真实失败洗成通过；run-admin-tests.sh 继续按 JUnit 判定）。
    if exitstatus == 0:
        os._exit(0)
