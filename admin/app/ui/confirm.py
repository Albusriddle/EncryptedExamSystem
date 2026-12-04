"""危险操作确认（统一入口）。

## 为什么必须统一、且默认按钮必须是「否」

Qt 的 `QMessageBox.question(parent, title, text, Yes|No)` 在不显式指定
`defaultButton` 时，默认按钮是**第一颗**（Yes）：对话框一弹出，直接按回车
就执行删除/覆盖/丢弃。教师习惯"回车确认"，而在收卷、删场次、覆盖题库这些
不可撤销的操作上，一次误回车就是数据事故（AGENTS §7.6 只要求二次确认，
这里进一步统一"默认否"）。

所有删除/覆盖/丢弃/升级类确认 MUST 走 `confirm_danger()`；"打开/继续"
这类普通确认可以用 Qt 默认。测试见 `tests/test_confirm.py`：
- 参数守卫：`defaultButton` 必须是 No；
- offscreen 真实 QMessageBox：回车选中的按钮必须是 No。
"""

from __future__ import annotations

from PySide6.QtWidgets import QMessageBox, QWidget


def confirm_danger(parent: QWidget | None, title: str, text: str) -> bool:
    """危险方向二次确认；默认按钮「否」。返回 True 表示用户选择了「是」。"""
    return (
        QMessageBox.question(
            parent,
            title,
            text,
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
            QMessageBox.StandardButton.No,
        )
        == QMessageBox.StandardButton.Yes
    )
