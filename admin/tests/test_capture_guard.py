"""考试内容防外带：包内策略 `capture_guard` 的模型 / 工程 / 打包页开关。

三层守护：
1. `Manifest.capture_guard` 默认 True，旧清单缺字段也必须是 True；
2. `ProjectState` 保存/加载往返，旧工程缺字段 → True；非法类型要拒绝；
3. 打包页勾选框：默认勾选；**取消勾选属降低保护** → 必须二次确认，拒绝则保持勾选，
   且只有确认后才把值写进 state / Manifest。
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

import pytest
from PySide6.QtWidgets import QApplication, QMessageBox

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


def _ready_to_build(state) -> None:
    """给 `build_manifest()` 一个能通过校验的最小场次。"""
    from app.core.models import Session, SessionExam

    state.sessions = [
        Session(
            session_id=1,
            start="2026-10-23T11:00:00+08:00",
            end="2026-10-23T16:00:00+08:00",
            students=[202108010217],
            exams=[SessionExam(file="demo/math.json", pick=2)],
        )
    ]


# ---------------------------------------------------------------- Manifest


def test_manifest_defaults_capture_guard_on() -> None:
    """默认必须是开启：安全优先，不能因为忘了写字段就默认放行截屏。"""
    from app.core.models import Manifest, Session, SessionExam

    m = Manifest(
        salt="00" * 16,
        sessions=[
            Session(
                session_id=1,
                start="2026-10-23T11:00:00+08:00",
                end="2026-10-23T16:00:00+08:00",
                students=[202108010217],
                exams=[SessionExam(file="demo/math.json", pick=2)],
            )
        ],
    )
    assert m.capture_guard is True


def test_manifest_capture_guard_round_trips() -> None:
    """显式关闭也要能原样往返（学校需要远程录屏巡考时才关）。"""
    from app.core.models import Manifest, Session, SessionExam

    m = Manifest(
        salt="00" * 16,
        sessions=[
            Session(
                session_id=1,
                start="2026-10-23T11:00:00+08:00",
                end="2026-10-23T16:00:00+08:00",
                students=[202108010217],
                exams=[SessionExam(file="demo/math.json", pick=2)],
            )
        ],
        capture_guard=False,
    )
    restored = Manifest.model_validate_json(m.model_dump_json())
    assert restored.capture_guard is False


def test_old_manifest_without_capture_guard_defaults_on() -> None:
    """v1.10 及更早的清单没有这个字段——必须按“开启”处理，而不是报错/关闭。"""
    from app.core.models import Manifest

    payload = {
        "version": 2,
        "salt": "00" * 16,
        "sessions": [
            {
                "session_id": 1,
                "start": "2026-10-23T11:00:00+08:00",
                "end": "2026-10-23T16:00:00+08:00",
                "students": [202108010217],
                "exams": [{"file": "demo/math.json", "pick": 2}],
            }
        ],
    }
    m = Manifest.model_validate(payload)
    assert m.capture_guard is True


# ---------------------------------------------------------------- ProjectState


def test_state_capture_guard_survives_save_and_load(state_with_banks, tmp_path: Path) -> None:
    from app.core.state import ProjectState

    state_with_banks.capture_guard = False
    path = tmp_path / "proj.json"
    state_with_banks.save(path)
    restored = ProjectState.load(path)
    assert restored.capture_guard is False


def test_old_project_without_capture_guard_loads_guard_on(state_with_banks, tmp_path: Path) -> None:
    """旧工程（没有字段）打开后必须开启防护，不能把老师手上的旧工程变成“裸奔”。"""
    from app.core.state import ProjectState

    path = tmp_path / "proj.json"
    state_with_banks.save(path)
    data = json.loads(path.read_text(encoding="utf-8"))
    data.pop("capture_guard", None)
    path.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")

    restored = ProjectState.load(path)
    assert restored.capture_guard is True


def test_project_with_non_bool_capture_guard_is_rejected(state_with_banks, tmp_path: Path) -> None:
    """`"false"` / `0` 这类值不能被当成 False 静默接受（安全字段宁严勿松）。"""
    from app.core.state import ProjectState

    path = tmp_path / "proj.json"
    state_with_banks.save(path)
    data = json.loads(path.read_text(encoding="utf-8"))
    data["capture_guard"] = "false"
    path.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")

    with pytest.raises(ValueError, match="capture_guard"):
        ProjectState.load(path)


def test_build_manifest_carries_capture_guard(state_with_banks) -> None:
    """打包清单必须带上教师在界面上选的值（否则开关只是摆设）。"""
    _ready_to_build(state_with_banks)
    assert state_with_banks.build_manifest().capture_guard is True
    state_with_banks.capture_guard = False
    assert state_with_banks.build_manifest().capture_guard is False


# ---------------------------------------------------------------- 打包页开关


def test_capture_guard_checkbox_defaults_checked(qapp, state_with_banks) -> None:
    from app.ui import tab_build

    tab = tab_build.BuildTab(state_with_banks)
    try:
        assert tab.chk_capture_guard.isChecked(), "默认必须勾选（默认开启防护）"
        assert state_with_banks.capture_guard is True
    finally:
        tab.deleteLater()


def test_unchecking_capture_guard_needs_confirmation(qapp, state_with_banks, monkeypatch) -> None:
    """用户点掉勾选 = 降低保护：确认框选“否”时必须保持勾选且 state 不变。"""
    from app.ui import tab_build

    monkeypatch.setattr(
        QMessageBox, "question", staticmethod(lambda *a, **k: QMessageBox.StandardButton.No)
    )
    tab = tab_build.BuildTab(state_with_banks)
    try:
        tab.chk_capture_guard.click()
        assert tab.chk_capture_guard.isChecked() is True, "确认框选“否”后必须保持勾选"
        assert state_with_banks.capture_guard is True, "拒绝关闭时不能把 False 写进 state"
    finally:
        tab.deleteLater()


def test_unchecking_capture_guard_applies_after_confirmation(
    qapp, state_with_banks, monkeypatch
) -> None:
    from app.ui import tab_build

    monkeypatch.setattr(
        QMessageBox, "question", staticmethod(lambda *a, **k: QMessageBox.StandardButton.Yes)
    )
    tab = tab_build.BuildTab(state_with_banks)
    try:
        tab.chk_capture_guard.click()
        assert tab.chk_capture_guard.isChecked() is False
        assert state_with_banks.capture_guard is False
        _ready_to_build(state_with_banks)
        assert state_with_banks.build_manifest().capture_guard is False
    finally:
        tab.deleteLater()


def test_capture_guard_checkbox_uses_compact_widget(qapp, state_with_banks) -> None:
    """AGENTS §7.6：勾选框必须走 `make_checkbox()`（CompactCheckBox），不能是裸 QCheckBox。"""
    from app.ui import tab_build
    from app.ui.widgets import CompactCheckBox

    tab = tab_build.BuildTab(state_with_banks)
    try:
        assert isinstance(tab.chk_capture_guard, CompactCheckBox)
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- 打包成功后的防护状态


def test_guard_status_text_is_actionable() -> None:
    """状态文案必须让老师一眼看出「能不能截屏」，而不是只写「开启/关闭」。"""
    from app.core.buildcmd import guard_status_text

    on = guard_status_text(True)
    off = guard_status_text(False)
    assert "已启用" in on
    assert "v1.11" in on, f"开启时要说清需要 v1.11+ 学生端：{on}"
    assert "已关闭" in off
    assert "截屏" in off, f"关闭时要说清学生可以截屏：{off}"


class _FakeMessageBox:
    """替身：捕获成功框正文，避免 offscreen 下 exec 阻塞。"""

    box = None
    Icon = QMessageBox.Icon
    ButtonRole = QMessageBox.ButtonRole

    def __new__(cls, *args, **kwargs):  # noqa: ANN002, ANN003 - 模仿 Qt 构造
        obj = object.__new__(cls)
        obj.text = ""
        obj.title = ""
        _FakeMessageBox.box = obj
        return obj

    def setWindowTitle(self, title: str) -> None:  # noqa: N802 - 模仿 Qt 命名
        self.title = title

    def setIcon(self, _icon) -> None:  # noqa: ANN001, N802
        pass

    def setText(self, text: str) -> None:  # noqa: N802
        self.text = text

    def setInformativeText(self, _text: str) -> None:  # noqa: ANN001, N802
        pass

    def addButton(self, *args, **kwargs):  # noqa: ANN002, ANN003, N802
        return object()

    def exec(self) -> int:  # noqa: N802
        return 0

    def clickedButton(self):  # noqa: N802, ANN201
        return None


def test_s8_manifest_template_matches_build_manifest(state_with_banks) -> None:
    """S8 集成测试的清单模板必须与管理端 `build_manifest()` 的字段结构一致。

    Rust 侧 `crates/builder/tests/admin_manifest_build.rs` 用内嵌 JSON 走真实
    `exam-builder`；这里解析**同一份模板**，与管理端模型输出逐字段比对：
    管理端加/改字段而 Rust 模板没同步时，本用例变红（跨语言守卫，S8-08）。
    """
    rust_path = ROOT / "crates" / "builder" / "tests" / "admin_manifest_build.rs"
    rust_source = rust_path.read_text(encoding="utf-8")
    template = None
    for match in re.finditer(r'r#"([\s\S]*?)"#', rust_source):
        body = match.group(1)
        if "__CAPTURE_GUARD__" in body:
            template = json.loads(body.replace("__CAPTURE_GUARD__", "true"))
            break
    assert template is not None, f"找不到 S8 清单模板：{rust_path}"

    _ready_to_build(state_with_banks)
    manifest = json.loads(state_with_banks.build_manifest().model_dump_json())

    def shape(value):  # noqa: ANN001, ANN202 - 递归比较字段结构
        if isinstance(value, dict):
            return {key: shape(item) for key, item in value.items()}
        if isinstance(value, list):
            return [shape(item) for item in value]
        return type(value).__name__

    assert shape(template) == shape(manifest), (
        "S8 的 Rust 清单模板与管理端 build_manifest() 字段结构不一致：\n"
        f"模板={json.dumps(template, ensure_ascii=False, indent=2)}\n"
        f"管理端={json.dumps(manifest, ensure_ascii=False, indent=2)}"
    )
    assert manifest["capture_guard"] is True, "默认必须开启截屏防护"


def test_build_success_reports_capture_guard_status(
    qapp, state_with_banks, tmp_path, monkeypatch
) -> None:
    """打包成功框与日志都必须有一行「防护状态」：日志/弹窗说法要一致。"""
    from app.ui import tab_build

    monkeypatch.setattr(tab_build, "QMessageBox", _FakeMessageBox)
    out = tmp_path / "StudentClient.exe"
    out.write_bytes(b"fake-package")

    tab = tab_build.BuildTab(state_with_banks)
    try:
        # 成功路径会用到 start_build() 才设置的暂存字段：直接调 _on_done 时补上。
        tab._pin_temp = None
        state_with_banks.capture_guard = True
        tab._on_done(True, str(out))
        log = tab.log_view.toPlainText()
        assert "截屏防护：已启用" in log, f"日志缺防护状态：{log}"
        assert "v1.11" in log
        assert "截屏防护：已启用" in _FakeMessageBox.box.text, _FakeMessageBox.box.text

        # 关闭分支：文案必须明确说「学生可截屏/录屏」，不能含糊。
        state_with_banks.capture_guard = False
        tab._on_done(True, str(out))
        log = tab.log_view.toPlainText()
        assert "截屏防护：已关闭" in log, f"日志缺关闭状态：{log}"
        assert "截屏" in _FakeMessageBox.box.text
        assert "截屏防护：已关闭" in _FakeMessageBox.box.text
    finally:
        tab.deleteLater()
