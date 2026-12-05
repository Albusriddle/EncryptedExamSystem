"""交互回归：滚轮不改值、勾选框可点范围受限、危险切换要确认。"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest
from PySide6.QtCore import QDate, QDateTime, QPoint, QPointF, Qt, QTime
from PySide6.QtGui import QWheelEvent
from PySide6.QtWidgets import QApplication, QCheckBox, QTabWidget, QWidget

ROOT = Path(__file__).resolve().parents[2]


@pytest.fixture(scope="module")
def qapp():
    app = QApplication.instance() or QApplication(sys.argv)
    yield app


@pytest.fixture
def state_with_banks():
    from app.core.models import ExamBank
    from app.core.state import ProjectState

    st = ProjectState()
    for name in ("math", "english"):
        path = ROOT / "banks" / "demo" / f"{name}.json"
        st.add_bank(ExamBank.model_validate_json(path.read_text(encoding="utf-8")), str(path))
    st.students = [202108010217]
    return st


def _wheel(widget: QWidget, delta: int = -120) -> QWheelEvent:
    pos = QPointF(widget.rect().center())
    event = QWheelEvent(
        pos,
        widget.mapToGlobal(QPoint(int(pos.x()), int(pos.y()))),
        QPoint(0, 0),
        QPoint(0, delta),
        Qt.MouseButton.NoButton,
        Qt.KeyboardModifier.NoModifier,
        Qt.ScrollPhase.NoScrollPhase,
        False,
    )
    QApplication.sendEvent(widget, event)
    return event


def test_no_wheel_spin_keeps_value(qapp) -> None:
    from app.ui.widgets import NoWheelSpinBox

    spin = NoWheelSpinBox()
    spin.setRange(0, 100)
    spin.setValue(50)
    event = _wheel(spin)
    assert spin.value() == 50, "滚轮不应改变数字框的值"
    assert event.isAccepted() is False, "必须 ignore，事件才能冒泡给滚动区"


def test_no_wheel_combo_keeps_index(qapp) -> None:
    from app.ui.widgets import NoWheelComboBox

    combo = NoWheelComboBox()
    combo.addItems(["a", "b", "c"])
    combo.setCurrentIndex(1)
    _wheel(combo)
    assert combo.currentIndex() == 1, "滚轮不应切换下拉项"


def test_no_wheel_datetime_keeps_value(qapp) -> None:
    from app.ui.widgets import NoWheelDateTimeEdit

    edit = NoWheelDateTimeEdit()
    edit.setDateTime(QDateTime(QDate(2026, 11, 18), QTime(9, 0)))
    before = edit.dateTime()
    _wheel(edit)
    assert edit.dateTime() == before, "滚轮不应改日期/时间（默认会整年跳）"


def test_no_wheel_tabbar_keeps_page(qapp) -> None:
    from app.ui.widgets import NoWheelTabBar

    tabs = QTabWidget()
    tabs.setTabBar(NoWheelTabBar())
    tabs.addTab(QWidget(), "A")
    tabs.addTab(QWidget(), "B")
    tabs.addTab(QWidget(), "C")
    tabs.setCurrentIndex(1)
    _wheel(tabs.tabBar())
    assert tabs.currentIndex() == 1, "滚轮停在页签上不应切页"


def test_make_checkbox_limits_hit_area(qapp) -> None:
    from app.ui.widgets import CompactCheckBox, make_checkbox

    plain = QCheckBox("按大题模式")
    box = make_checkbox("按大题模式")
    assert isinstance(box, CompactCheckBox)
    assert box.maximumWidth() == box.sizeHint().width()
    assert box.maximumWidth() <= plain.sizeHint().width() + 4


def test_make_checkbox_refits_after_font_change(qapp) -> None:
    """字体变大后必须重算宽度，否则文字会被截断。"""
    from PySide6.QtGui import QFont

    from app.ui.widgets import make_checkbox

    box = make_checkbox("按大题模式")
    before = box.maximumWidth()
    font = QFont(box.font())
    font.setPointSize(font.pointSize() + 6)
    box.setFont(font)
    QApplication.processEvents()
    assert box.maximumWidth() > before, "字体变大后最大宽度应随之增加"


def test_all_tabs_use_no_wheel_controls(qapp, state_with_banks) -> None:
    """守护测试：界面里不允许出现裸的 QComboBox/QSpinBox/QDateTimeEdit。

    v1.3.2 漏掉了「按大题模式」里的题库下拉（8 空格缩进没被批量替换命中），
    所以这里直接遍历控件树断言类型，避免以后再漏。
    """
    from PySide6.QtWidgets import QCheckBox, QComboBox, QDateTimeEdit, QSpinBox

    from app.ui.tab_answers import AnswersTab
    from app.ui.tab_banks import BanksTab
    from app.ui.tab_build import BuildTab
    from app.ui.tab_sessions import SessionsTab
    from app.ui.tab_students import StudentsTab
    from app.ui.widgets import (
        CompactCheckBox,
        NoWheelComboBox,
        NoWheelDateTimeEdit,
        NoWheelSpinBox,
    )

    tabs = [
        BanksTab(state_with_banks),
        StudentsTab(state_with_banks),
        SessionsTab(state_with_banks),
        BuildTab(state_with_banks),
        AnswersTab(state_with_banks),
    ]
    try:
        for tab in tabs:
            for widget in tab.findChildren(QComboBox):
                assert isinstance(widget, NoWheelComboBox), f"{type(tab).__name__} 有裸下拉框"
            for widget in tab.findChildren(QSpinBox):
                assert isinstance(widget, NoWheelSpinBox), f"{type(tab).__name__} 有裸数字框"
            for widget in tab.findChildren(QDateTimeEdit):
                assert isinstance(widget, NoWheelDateTimeEdit), f"{type(tab).__name__} 有裸时间框"
            # 勾选框同理：裸 QCheckBox 在 Windows 11 样式下整行可点，
            # 点说明文字就会切换状态（AGENTS §7.6）。全部必须走 make_checkbox()。
            for widget in tab.findChildren(QCheckBox):
                assert isinstance(widget, CompactCheckBox), f"{type(tab).__name__} 有裸勾选框"
    finally:
        for tab in tabs:
            tab.deleteLater()


def test_main_window_tabbar_ignores_wheel(qapp, monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "localappdata"))
    from app.ui.main_window import MainWindow
    from app.ui.widgets import NoWheelTabBar

    win = MainWindow()
    try:
        assert isinstance(win.tabs.tabBar(), NoWheelTabBar)
        win.tabs.setCurrentIndex(2)
        _wheel(win.tabs.tabBar())
        assert win.tabs.currentIndex() == 2, "滚轮停在页签上不应切页"
    finally:
        win.deleteLater()


def test_build_tab_has_capture_guard_toggle(qapp, state_with_banks) -> None:
    """v1.11「考试内容防外带」：打包页必须有截屏防护开关，且默认勾选。

    模型/Manifest 层单测在 `test_capture_guard.py`；这里只守“界面真的接上了”。
    """
    from app.ui.tab_build import BuildTab
    from app.ui.widgets import CompactCheckBox

    tab = BuildTab(state_with_banks)
    try:
        assert isinstance(tab.chk_capture_guard, CompactCheckBox)
        assert tab.chk_capture_guard.isChecked() is True
        assert "截屏" in tab.chk_capture_guard.text()
    finally:
        tab.deleteLater()


def test_encrypt_toggle_needs_confirmation(qapp, state_with_banks, monkeypatch, tmp_path) -> None:
    from PySide6.QtWidgets import QMessageBox

    from app.ui import app_settings
    from app.ui.tab_build import BuildTab

    class FakeSettings:
        def __init__(self) -> None:
            self.data = {app_settings.PROJECT_ENCRYPT: True}

        def value(self, key, default=None, type=None):  # noqa: A002
            return self.data.get(key, default)

        def setValue(self, key, value) -> None:  # noqa: N802
            self.data[key] = value

    fake = FakeSettings()
    monkeypatch.setattr(app_settings, "settings", lambda: fake)
    monkeypatch.setattr(
        QMessageBox, "question", staticmethod(lambda *a, **k: QMessageBox.StandardButton.No)
    )

    tab = BuildTab(state_with_banks)
    try:
        assert tab.chk_encrypt.isChecked() is True
        tab.chk_encrypt.click()  # 用户点击取消勾选
        assert tab.chk_encrypt.isChecked() is True, "确认框选“否”后必须保持勾选"
        assert fake.data[app_settings.PROJECT_ENCRYPT] is True, "不能把关闭状态的加密写进设置"
    finally:
        tab.deleteLater()


def test_encrypt_toggle_applies_after_confirmation(qapp, state_with_banks, monkeypatch) -> None:
    from PySide6.QtWidgets import QMessageBox

    from app.ui import app_settings
    from app.ui.tab_build import BuildTab

    class FakeSettings:
        def __init__(self) -> None:
            self.data = {app_settings.PROJECT_ENCRYPT: True}

        def value(self, key, default=None, type=None):  # noqa: A002
            return self.data.get(key, default)

        def setValue(self, key, value) -> None:  # noqa: N802
            self.data[key] = value

    fake = FakeSettings()
    monkeypatch.setattr(app_settings, "settings", lambda: fake)
    monkeypatch.setattr(
        QMessageBox, "question", staticmethod(lambda *a, **k: QMessageBox.StandardButton.Yes)
    )

    tab = BuildTab(state_with_banks)
    try:
        tab.chk_encrypt.click()
        assert tab.chk_encrypt.isChecked() is False
        assert fake.data[app_settings.PROJECT_ENCRYPT] is False
    finally:
        tab.deleteLater()


def test_sections_toggle_needs_confirmation(qapp, state_with_banks, monkeypatch) -> None:
    from PySide6.QtWidgets import QMessageBox

    from app.ui.tab_sessions import SessionsTab

    monkeypatch.setattr(
        QMessageBox, "question", staticmethod(lambda *a, **k: QMessageBox.StandardButton.No)
    )
    tab = SessionsTab(state_with_banks)
    try:
        tab.chk_sections.setChecked(True)  # 程序化打开：不弹确认
        assert tab.section_rows, "打开后应自动建一行"
        tab.chk_sections.click()  # 用户点击关闭
        assert tab.chk_sections.isChecked() is True, "确认框选“否”后必须保持打开"
    finally:
        tab.deleteLater()


def test_no_bare_value_widgets_in_any_ui_module() -> None:
    """静态兜底：整个 app/ui 都不允许出现裸的可调值控件与勾选框。

    动态控件树测试只覆盖五个 Tab；对话框（缺考、导入、欢迎、网页考试）以后加控件时
    未必有实例化测试，这里用 AST 扫描补上这一层。

    覆盖写法：
    - ``= QComboBox()``
    - ``addWidget(QSpinBox())``
    - ``QtWidgets.QDateTimeEdit()``
    - ``QCheckBox()`` / ``QRadioButton()``（AGENTS §7.6：勾选框 MUST 走
      ``make_checkbox()``；那样返回的是 ``CompactCheckBox``，不会命中这里的 ``QCheckBox(``
      调用，所以本规则不会误伤合规写法）
    """
    import ast

    ui_dir = ROOT / "admin" / "app" / "ui"
    banned = {"QComboBox", "QSpinBox", "QDateTimeEdit", "QCheckBox", "QRadioButton"}
    offenders: list[str] = []

    def _call_name(node: ast.Call) -> str | None:
        func = node.func
        if isinstance(func, ast.Name):
            return func.id
        if isinstance(func, ast.Attribute):
            return func.attr
        return None

    for path in sorted(ui_dir.glob("*.py")):
        if path.name == "widgets.py":
            continue
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
        for node in ast.walk(tree):
            if isinstance(node, ast.Call):
                name = _call_name(node)
                if name in banned:
                    offenders.append(f"{path.name}:{node.lineno} {name}()")
    assert not offenders, "发现裸的可调值控件：\n" + "\n".join(offenders)


def test_all_qmessagebox_question_calls_pass_default_button() -> None:
    """静态兜底：整个 `admin/app` 里 `QMessageBox.question` 必须显式传 defaultButton。

    为什么这一层必须存在：Qt 的 4 参 `question(parent, title, text, buttons)` 默认
    把**第一颗**按钮（Yes|No 里的 Yes）设为默认，教师习惯性回车就会执行删除/覆盖。
    v1.13.4 把危险确认统一到 `confirm_danger()`（默认 No），但 `StudentsTab.delete_class`
    漏网，且 `tests/test_confirm.py` 只测了 `confirm_danger` 自身、没有任何测试约束
    调用点——这正是漏网能一直绿灯的原因（A-P2-1）。本扫描覆盖 `app/**`（含 core）。

    合规写法：5 个位置参数（parent, title, text, buttons, defaultButton）或显式
    ``defaultButton=...`` 关键字。
    """
    import ast

    app_dir = ROOT / "admin" / "app"
    offenders: list[str] = []

    def _is_qmessagebox_question(node: ast.Call) -> bool:
        func = node.func
        if not isinstance(func, ast.Attribute) or func.attr != "question":
            return False
        owner = func.value
        if isinstance(owner, ast.Name):
            return owner.id == "QMessageBox"
        # QtWidgets.QMessageBox.question(...)
        return isinstance(owner, ast.Attribute) and owner.attr == "QMessageBox"

    for path in sorted(app_dir.rglob("*.py")):
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
        for node in ast.walk(tree):
            if not isinstance(node, ast.Call) or not _is_qmessagebox_question(node):
                continue
            has_default_kw = any(kw.arg == "defaultButton" for kw in node.keywords)
            if has_default_kw or len(node.args) >= 5:
                continue
            offenders.append(
                f"{path.relative_to(ROOT).as_posix()}:{node.lineno}（位置参数 {len(node.args)} 个）"
            )
    assert not offenders, (
        "发现没有显式 defaultButton 的 QMessageBox.question：\n"
        + "\n".join(offenders)
        + "\n危险方向请改用 app.ui.confirm.confirm_danger()；普通确认也要显式 "
        "defaultButton=QMessageBox.StandardButton.No。"
    )
