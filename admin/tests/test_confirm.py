"""危险确认统一入口：默认按钮必须是「否」（A-P2-1）。

两层守护：
1. 调用参数：`confirm_danger()` 必须把 `defaultButton` 显式设为 No；
2. 真实 Qt 语义：offscreen 下创建同样参数的 QMessageBox，发送回车，
   选中的按钮必须是 No（键鼠默认焦点都落在 No）。

背景：Qt 的 `QMessageBox.question(parent, title, text, Yes|No)` 不指定
defaultButton 时默认按钮是第一颗（Yes），对话框一弹出按回车就执行删除/覆盖。
R32 实测 7 处危险确认存在该行为，教师手册 §11 却承诺「默认否」。
"""

from __future__ import annotations

import pytest

pytest.importorskip("PySide6")

from PySide6.QtCore import Qt  # noqa: E402
from PySide6.QtTest import QTest  # noqa: E402
from PySide6.QtWidgets import QApplication, QMessageBox  # noqa: E402

from app.ui.confirm import confirm_danger  # noqa: E402


@pytest.fixture(scope="module")
def qapp():
    app = QApplication.instance() or QApplication([])
    yield app


def test_confirm_danger_passes_default_no(qapp, monkeypatch) -> None:
    captured: dict = {}

    def fake_question(parent, title, text, buttons, default):  # noqa: ANN001
        captured.update(title=title, text=text, buttons=buttons, default=default)
        return QMessageBox.StandardButton.No

    monkeypatch.setattr(QMessageBox, "question", staticmethod(fake_question))
    assert confirm_danger(None, "删除场次", "确定删除？") is False
    assert captured["default"] == QMessageBox.StandardButton.No
    assert captured["buttons"] == (QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No)


def test_confirm_danger_returns_true_only_on_yes(qapp, monkeypatch) -> None:
    monkeypatch.setattr(
        QMessageBox,
        "question",
        staticmethod(lambda *a, **k: QMessageBox.StandardButton.Yes),
    )
    assert confirm_danger(None, "覆盖题库", "确定覆盖？") is True


def test_offscreen_enter_selects_no(qapp) -> None:
    """默认按钮为 No 时，直接按回车必须选中「否」（与 audit 实测结论一致）。"""
    box = QMessageBox()
    box.setWindowTitle("删除场次")
    box.setText("确定删除？")
    box.setStandardButtons(QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No)
    box.setDefaultButton(QMessageBox.StandardButton.No)
    box.show()
    QApplication.processEvents()

    default_btn = box.defaultButton()
    assert default_btn is not None, "defaultButton 必须显式设置"
    assert default_btn.text().replace("&", "") == "No"

    QTest.keyClick(box, Qt.Key.Key_Return)
    QApplication.processEvents()
    clicked = box.clickedButton()
    assert clicked is not None and clicked is box.button(QMessageBox.StandardButton.No), (
        f"回车选中了 {clicked.text() if clicked else None}，危险操作会误执行"
    )
    box.close()


def test_offscreen_without_default_enters_yes(qapp) -> None:
    """对照实验：不设 defaultButton 时回车=是——说明这个测试确实能抓住回归。"""
    box = QMessageBox()
    box.setWindowTitle("删除场次")
    box.setText("确定删除？")
    box.setStandardButtons(QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No)
    box.show()
    QApplication.processEvents()
    QTest.keyClick(box, Qt.Key.Key_Return)
    QApplication.processEvents()
    clicked = box.clickedButton()
    assert clicked is box.button(QMessageBox.StandardButton.Yes), (
        "Qt 行为变化：未指定默认按钮时不再是 Yes；本测试的前提需要复核"
    )
    box.close()


def test_delete_class_goes_through_confirm_danger(qapp, monkeypatch) -> None:
    """`StudentsTab.delete_class` 必须走统一确认入口，默认「否」（A-P2-1）。

    这是 v1.13.4 清单里唯一漏网的删除确认：裸 `QMessageBox.question(3 参)` 的
    默认按钮是「是」，教师习惯性回车就会删掉班级（不可撤销）。
    """
    from app.core.state import ProjectState
    from app.ui import tab_students as students_mod

    st = ProjectState(students=[1, 2])
    st.add_class("一班")
    tab = students_mod.StudentsTab(st)
    try:
        calls: list[tuple[str, str]] = []

        def refuse(parent, title, text):  # noqa: ANN001
            calls.append((str(title), str(text)))
            return False

        monkeypatch.setattr(students_mod, "confirm_danger", refuse)
        tab.current = "一班"
        tab.delete_class()
        assert calls, "delete_class 没有调用 confirm_danger（危险确认漏网）"
        assert "删除班级" in calls[0][0]
        assert st.class_by_name("一班") is not None, "选「否」后班级必须保留"

        monkeypatch.setattr(students_mod, "confirm_danger", lambda *a, **k: True)
        tab.delete_class()
        assert st.class_by_name("一班") is None, "选「是」后必须真的删除"
    finally:
        tab.deleteLater()
