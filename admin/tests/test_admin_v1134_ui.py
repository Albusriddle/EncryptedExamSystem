"""v1.13.4 admin 界面层回归（P1-1 判分、A-P2-1/2/5/6、UX/admin P3）。

Qt 用例一律 `importorskip("PySide6")` + offscreen（AGENTS §3）。
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

pytest.importorskip("PySide6")

from PySide6.QtGui import QAction  # noqa: E402
from PySide6.QtWidgets import (  # noqa: E402
    QApplication,
    QFileDialog,
    QInputDialog,
    QLabel,
    QMessageBox,
)

from app.core.models import ExamBank, Question, Session, SessionExam  # noqa: E402
from app.core.receipt import build_receipt, fingerprint  # noqa: E402
from app.core.state import ProjectState  # noqa: E402
from app.ui import tab_answers as answers_mod  # noqa: E402
from app.ui.main_window import MainWindow  # noqa: E402
from app.ui.tab_answers import AnswersTab  # noqa: E402
from app.ui.tab_build import BuildTab  # noqa: E402
from app.ui.tab_sessions import SessionsTab, elide_title  # noqa: E402
from app.ui.tab_students import StudentsTab  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]


@pytest.fixture(scope="module")
def qapp():
    app = QApplication.instance() or QApplication(sys.argv)
    yield app


@pytest.fixture(autouse=True)
def mute_dialogs(monkeypatch):
    """默认静音全部弹窗，避免测试阻塞；需要断言的用例再单独 patch 记录。"""
    for name in ("information", "warning", "critical", "question"):
        monkeypatch.setattr(QMessageBox, name, staticmethod(lambda *a, **k: None))


def _bank(exam_id: str, answer: str = "A", title: str | None = None) -> ExamBank:
    return ExamBank(
        exam_id=exam_id,
        title=title or exam_id,
        pick=1,
        questions=[
            Question(
                id="q1",
                type="single",
                stem=f"{exam_id} 的题",
                options=["A", "B"],
                answer={"kind": "single", "answer": answer},
            )
        ],
    )


def _session(sid: int, file: str, students: list[int] | None = None) -> Session:
    return Session(
        session_id=sid,
        start=f"2026-12-2{sid}T09:00:00+08:00",
        end=f"2026-12-2{sid}T11:00:00+08:00",
        students=students or [sid],
        exams=[SessionExam(file=file)],
    )


def _sheet(sid: int, student: int, answer: str, **extra) -> dict:
    data = {
        "student_id": student,
        "session_id": sid,
        "qids": ["q1"],
        "answers": [answer],
        "submitted": True,
    }
    data.update(extra)
    return data


# ---------------------------------------------------------------- P1-1 判分按场次


def _cross_session_tab(tmp_path: Path) -> AnswersTab:
    st = ProjectState(salt="00" * 16, students=[1, 2])
    st.banks["a"] = _bank("a", answer="A")
    st.banks["b"] = _bank("b", answer="B")
    st.sessions = [_session(1, "a.json", [1]), _session(2, "b.json", [2])]
    tab = AnswersTab(st)
    f1 = tmp_path / "answers-1-1.eea"
    f2 = tmp_path / "answers-2-2.eea"
    tab.files = [f1, f2]
    tab.results = {
        str(f1): {"ok": True, "binding": True, "sheet": _sheet(1, 1, "A")},
        str(f2): {"ok": True, "binding": True, "sheet": _sheet(2, 2, "B")},
    }
    return tab


def test_ui_grading_uses_card_session_bank(qapp, tmp_path) -> None:
    """两场次同 qid：界面判分必须各自判对（旧实现 session1 会被判 wrong）。"""
    tab = _cross_session_tab(tmp_path)
    try:
        tab._grade()
        by_key = {(r.student_id, r.session_id): r for r in tab.grade_rows}
        assert by_key[(1, 1)].status == "correct" and by_key[(1, 1)].expected == "A"
        assert by_key[(2, 2)].status == "correct" and by_key[(2, 2)].expected == "B"
    finally:
        tab.deleteLater()


def test_ui_bank_map_is_session_keyed(qapp, tmp_path) -> None:
    tab = _cross_session_tab(tmp_path)
    try:
        bank = tab._bank_by_qid()
        assert bank[(1, "q1")].stem == "a 的题"
        assert bank[(2, "q1")].stem == "b 的题"
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- A-P2-6 极值时间


def test_ui_extreme_submitted_unix_does_not_crash(qapp, tmp_path) -> None:
    tab = AnswersTab(ProjectState())
    try:
        f = tmp_path / "a.eea"
        tab._append([f])
        tab._on_one(str(f), {"ok": True, "sheet": _sheet(1, 1, "A", submitted_unix=2**63)})
        assert tab.table.item(0, 6).text() == "交卷时间异常"
        assert "交卷时间异常" in (tab.table.item(0, 8).text() + tab.table.item(0, 7).toolTip())
    finally:
        tab.deleteLater()


def test_ui_extreme_submitted_unix_in_export(qapp, tmp_path, monkeypatch) -> None:
    tab = AnswersTab(ProjectState())
    try:
        f = tmp_path / "a.eea"
        tab._append([f])
        tab._on_one(
            str(f),
            {"ok": True, "sheet": _sheet(1, 1, "=1+1", submitted_unix=2**64 - 1)},
        )
        out = tmp_path / "明细.csv"
        monkeypatch.setattr(
            QFileDialog, "getSaveFileName", staticmethod(lambda *a, **k: (str(out), ""))
        )
        tab._export_csv()  # 不能抛异常
        text = out.read_text(encoding="utf-8-sig")
        assert "交卷时间异常" not in text  # 异常时间不写入
        assert "'=1+1" in text, "学生作答必须做公式注入转义"
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- A-P2-1/P3-14 收卷页


def test_package_label_is_required(qapp) -> None:
    tab = AnswersTab(ProjectState())
    try:
        labels = [w.text() for w in tab.findChildren(QLabel)]
        assert any("学生端包（必选" in text for text in labels), labels
        assert not any("学生端包（可选" in text for text in labels), labels
        assert "必须指定本次考试的学生端 exe" in "".join(labels)
    finally:
        tab.deleteLater()


def test_master_hex_is_validated(qapp, tmp_path, monkeypatch) -> None:
    """64 个非 hex 字符以前也能"通过"（P3-14）。"""
    warned: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "warning", staticmethod(lambda parent, title, text: warned.append(str(text)))
    )
    tab = AnswersTab(ProjectState())
    try:
        tab._append([tmp_path / "a.eea"])
        tab.master.setText("z" * 64)
        pkg = tmp_path / "StudentClient.exe"
        pkg.write_bytes(b"MZ")
        tab.pkg.setText(str(pkg))
        tab._start()
        assert warned and "十六进制" in warned[0]
        assert tab.worker is None, "主密钥非法时不能启动校验"
    finally:
        tab.deleteLater()


def test_cancel_verify_button_wired(qapp, tmp_path, monkeypatch) -> None:
    class FakeWorker:
        class _Sig:
            def connect(self, *_a, **_k) -> None:
                pass

        def __init__(self, *_a, **_k) -> None:
            self.one_done = self._Sig()
            self.all_done = self._Sig()
            self.cancelled = False

        def isRunning(self) -> bool:  # noqa: N802
            return True

        def start(self) -> None:
            pass

        def cancel(self) -> None:
            self.cancelled = True

    monkeypatch.setattr(answers_mod, "VerifyWorker", FakeWorker)
    tab = AnswersTab(ProjectState())
    try:
        tab._append([tmp_path / "a.eea"])
        tab.master.setText("11" * 32)
        pkg = tmp_path / "StudentClient.exe"
        pkg.write_bytes(b"MZ")
        tab.pkg.setText(str(pkg))
        assert not tab.btn_verify_cancel.isEnabled()
        tab._start()
        assert tab.btn_verify_cancel.isEnabled(), "校验中必须有取消入口（UX-8）"
        tab._cancel_verify()
        assert tab.worker.cancelled
    finally:
        tab.worker = None
        tab.deleteLater()


def test_unbound_cards_are_counted(qapp, tmp_path, monkeypatch) -> None:
    """builder 对绑定失败返回 ok=false+binding=false，旧条件恒为 0（P3-13）。"""
    tab = _cross_session_tab(tmp_path)
    shown: list[str] = []
    monkeypatch.setattr(
        QMessageBox,
        "information",
        staticmethod(lambda parent, title, text: shown.append(str(text))),
    )
    try:
        bad = tmp_path / "bad.eea"
        tab.files.append(bad)
        tab.results[str(bad)] = {
            "ok": False,
            "binding": False,
            "message": "绑定校验失败",
            "sheet": _sheet(1, 99, "A"),
        }
        tab._precheck()
        assert shown and "与所选包不匹配：1 张" in shown[-1], shown
        tab._grade()
        assert "1 张卡与所选包不匹配" in tab.grade_summary.text()
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- A-P2-5 收据跨机验签


def _receipt_fixture(tmp_path: Path, signing_key):
    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"answer-sheet")
    return build_receipt(
        [(sheet, {"student_id": 1, "session_id": 1, "submitted": True})],
        signer=signing_key,
    )


def test_ui_cross_machine_receipt_verify(qapp, tmp_path, monkeypatch) -> None:
    """本机有 B 私钥、教师输入 A 指纹：必须按"对方签发"验证，不能报 wrong_key。"""
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    key_a = Ed25519PrivateKey.generate()
    key_b = Ed25519PrivateKey.generate()
    data = _receipt_fixture(tmp_path, key_a)
    rpath = tmp_path / "receipt.json"
    rpath.write_text(json.dumps(data), encoding="utf-8")

    import app.core.receipt as receipt_mod

    monkeypatch.setattr(receipt_mod, "load_key", lambda *a, **k: key_b)
    monkeypatch.setattr(
        QFileDialog, "getOpenFileName", staticmethod(lambda *a, **k: (str(rpath), ""))
    )
    monkeypatch.setattr(
        QInputDialog, "getText", staticmethod(lambda *a, **k: (fingerprint(signer=key_a), True))
    )
    infos: list[str] = []
    criticals: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "information", staticmethod(lambda p, t, text: infos.append(str(text)))
    )
    monkeypatch.setattr(
        QMessageBox, "critical", staticmethod(lambda p, t, text: criticals.append(str(text)))
    )

    tab = AnswersTab(ProjectState())
    try:
        tab._verify_receipt()
        assert not criticals, criticals
        assert infos and "签名有效" in infos[0], infos
        assert "跨机验证" in infos[0]
    finally:
        tab.deleteLater()


def test_ui_receipt_reason_is_chinese(qapp, tmp_path, monkeypatch) -> None:
    """验签失败原因必须是中文可行动文案，不能只显示英文枚举（UX-10）。"""
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    key = Ed25519PrivateKey.generate()
    data = _receipt_fixture(tmp_path, key)
    data["sheets"][0]["student_id"] = 99  # 改内容 → bad_signature
    rpath = tmp_path / "receipt.json"
    rpath.write_text(json.dumps(data), encoding="utf-8")

    import app.core.receipt as receipt_mod

    monkeypatch.setattr(receipt_mod, "load_key", lambda *a, **k: key)
    monkeypatch.setattr(
        QFileDialog, "getOpenFileName", staticmethod(lambda *a, **k: (str(rpath), ""))
    )
    monkeypatch.setattr(
        QInputDialog, "getText", staticmethod(lambda *a, **k: (fingerprint(signer=key), True))
    )
    criticals: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "critical", staticmethod(lambda p, t, text: criticals.append(str(text)))
    )
    tab = AnswersTab(ProjectState())
    try:
        tab._verify_receipt()
        assert criticals and "签名无效" in criticals[0], criticals
        assert "bad_signature" in criticals[0], "保留原因代码便于排障"
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- A-P2-2 .bak 恢复


def test_main_window_offers_backup_restore(qapp, tmp_path, monkeypatch) -> None:
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "localappdata"))

    valid = ProjectState(students=[1])
    proj = tmp_path / "p.eesproj"
    valid.save(proj)
    bak = tmp_path / "p.eesproj.bak"
    proj.replace(bak)
    proj.write_text("{broken", encoding="utf-8")  # 主文件损坏，备份可读

    asked: list[str] = []
    monkeypatch.setattr(
        QMessageBox,
        "question",
        staticmethod(
            lambda p, t, text, *a, **k: asked.append(str(t)) or QMessageBox.StandardButton.Yes
        ),
    )
    win = MainWindow()
    try:
        assert win._load_project(proj) is True
        assert asked and "从备份恢复" in asked[0]
        assert win.project_path == bak, "应从 .bak 打开备份内容"
        assert win.state.students == [1]
        # 工具栏必须有显式恢复入口
        actions = [a.text() for a in win.findChildren(QAction)]
        assert any("从备份恢复工程" in text for text in actions), actions
    finally:
        win.deleteLater()


# ---------------------------------------------------------------- P3-17 名单来源标记


def _state_two_sessions() -> ProjectState:
    st = ProjectState(salt="00" * 16, students=[1, 2])
    st.sessions = [_session(1, "a.json", [1, 2]), _session(2, "a.json", [1, 2])]
    return st


def test_apply_global_only_syncs_marked_all(qapp, monkeypatch) -> None:
    """标记为 custom 的场次即使内容与全局名单相同也不能被改写（P3-17）。"""
    st = _state_two_sessions()
    st.set_session_roster_mode(1, "all")
    st.set_session_roster_mode(2, "custom")
    tab = StudentsTab(st)
    try:
        tab.edit.setPlainText("1\n2\n3")
        tab.apply_to_state()
        by_id = {s.session_id: s.students for s in st.sessions}
        assert by_id[1] == [1, 2, 3], "all 场次应同步"
        assert by_id[2] == [1, 2], "custom 场次不能被静默改写"
    finally:
        tab.deleteLater()


def test_apply_global_legacy_fallback_warns(qapp, monkeypatch) -> None:
    """旧工程没有来源标记：按旧行为同步，但必须在结果里明示（不能静默）。"""
    st = _state_two_sessions()  # 没有任何 marker
    shown: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "information", staticmethod(lambda p, t, text: shown.append(str(text)))
    )
    tab = StudentsTab(st)
    try:
        tab.edit.setPlainText("1\n2\n3")
        tab.apply_to_state()
        assert st.sessions[0].students == [1, 2, 3]
        assert shown and "旧工程" in shown[-1], shown
    finally:
        tab.deleteLater()


def test_clear_roster_requires_confirmation_and_syncs(qapp, monkeypatch) -> None:
    st = _state_two_sessions()
    st.set_session_roster_mode(1, "all")
    st.set_session_roster_mode(2, "all")
    monkeypatch.setattr(
        QMessageBox, "question", staticmethod(lambda *a, **k: QMessageBox.StandardButton.Yes)
    )
    tab = StudentsTab(st)
    try:
        tab.edit.setPlainText("")
        tab.apply_to_state()
        assert st.students == []
        assert st.sessions[0].students == []
    finally:
        tab.deleteLater()


def test_clear_roster_can_be_cancelled(qapp, monkeypatch) -> None:
    st = _state_two_sessions()
    monkeypatch.setattr(
        QMessageBox, "question", staticmethod(lambda *a, **k: QMessageBox.StandardButton.No)
    )
    tab = StudentsTab(st)
    try:
        tab.edit.setPlainText("")
        tab.apply_to_state()
        assert st.students == [1, 2]
    finally:
        tab.deleteLater()


def test_students_tab_programmatic_load_is_not_dirty(qapp) -> None:
    """回填表单不能把页面标成"已修改"，否则切换列表项会被无端拦下。"""
    st = ProjectState(salt="00" * 16, students=[1, 2])
    tab = StudentsTab(st)
    try:
        assert tab._form_dirty is False
        st.add_class("一班", "C1")
        tab.refresh()
        assert tab._form_dirty is False, "refresh 回填后不应是脏状态"
        idx = next(i for i in range(tab.list.count()) if "一班" in tab.list.item(i).text())
        tab.list.setCurrentRow(idx)
        assert tab.current == "一班", "切换列表项不能被脏标记拦下"
        tab.edit.setPlainText("1\n2\n3")
        tab.apply_to_state()
        assert st.class_by_name("一班").students == [1, 2, 3]
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- 场次 UI（UX-3/5/6）


def test_long_bank_title_is_elided(qapp) -> None:
    long_title = "很长的题库标题" * 20
    st = ProjectState(salt="00" * 16, students=[1])
    st.banks["long"] = _bank("long", title=long_title)
    tab = SessionsTab(st)
    try:
        tab.refresh_choices()
        cb = next(r.cb for r in tab.checks if r.exam_id == "long")
        assert len(cb.text()) <= 30, cb.text()
        assert long_title in cb.toolTip(), "完整标题必须放在 tooltip"
        assert cb.maximumWidth() < 700, "长标题不能把行撑出可视区"
    finally:
        tab.deleteLater()


def test_fullwidth_comma_roster_saves(qapp, monkeypatch) -> None:
    """中文输入法下的「1，2」必须和半角一样处理（UX-5）。"""
    st = ProjectState(salt="00" * 16, students=[1, 2])
    st.banks["math"] = _bank("math")
    tab = SessionsTab(st)
    try:
        tab.new_session()
        tab.combo_roster.setCurrentIndex(tab.combo_roster.findData("custom"))
        tab.edit_roster.setText("1，2")
        tab.save_session()
        assert st.sessions[0].students == [1, 2]
        assert st.session_roster_modes[st.sessions[0].session_id] == "custom"
    finally:
        tab.deleteLater()


def test_switching_session_with_dirty_form_asks(qapp, monkeypatch) -> None:
    """切换场次会覆盖表单：有未保存修改必须先确认（UX-6）。"""
    st = ProjectState(salt="00" * 16, students=[1])
    st.banks["math"] = _bank("math")
    st.sessions = [_session(1, "math.json", [1]), _session(2, "math.json", [1])]
    tab = SessionsTab(st)
    try:
        tab._on_select(tab.list.item(0), None)
        assert tab._current is not None and tab._current.session_id == 1
        # 制造未保存修改：结束时间往后挪一小时（dateTimeChanged 会置脏）
        tab.dt_end.setDateTime(tab.dt_end.dateTime().addSecs(3600))

        asked: list[str] = []
        monkeypatch.setattr(
            QMessageBox,
            "question",
            staticmethod(
                lambda p, t, text, *a, **k: asked.append(str(t)) or QMessageBox.StandardButton.No
            ),
        )
        tab._on_select(tab.list.item(1), tab.list.item(0))
        assert asked, "有未保存修改时必须确认"
        assert tab._current.session_id == 1, "拒绝后不能切换场次"

        monkeypatch.setattr(
            QMessageBox,
            "question",
            staticmethod(lambda *a, **k: QMessageBox.StandardButton.Yes),
        )
        tab._on_select(tab.list.item(1), tab.list.item(0))
        assert tab._current.session_id == 2
    finally:
        tab.deleteLater()


def test_elide_title_keeps_short_titles() -> None:
    assert elide_title("数学") == "数学"
    assert elide_title("x" * 100).endswith("…")
    assert len(elide_title("x" * 100)) == 30


def test_sessions_tab_programmatic_load_is_not_dirty(qapp, monkeypatch) -> None:
    """构造/回填场次表单不能置脏，否则第一次新建场次会被确认框拦下。"""
    st = ProjectState(salt="00" * 16, students=[1])
    st.banks["math"] = _bank("math")
    tab = SessionsTab(st)
    try:
        assert tab._form_dirty is False, "初始化回填不应是脏状态"
        asked: list[str] = []
        monkeypatch.setattr(
            QMessageBox,
            "question",
            staticmethod(lambda *a, **k: asked.append("q") or QMessageBox.StandardButton.No),
        )
        tab.new_session()
        assert not asked, "刚打开页面时新建场次不应弹确认框"
        assert len(st.sessions) == 1
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- UX-9 / UX-11


def test_web_roster_uses_scheduled_students(qapp) -> None:
    """网页监考名单优先用各场次名单的并集，而不是可能含无关学生的全局名单。"""
    st = ProjectState(salt="00" * 16, students=[1, 2, 3, 4])
    st.banks["math"] = _bank("math")
    st.sessions = [_session(1, "math.json", [1, 2]), _session(2, "math.json", [2, 3])]
    tab = BuildTab(st)
    try:
        assert tab._web_roster() == [1, 2, 3]
    finally:
        tab.deleteLater()


def test_export_mentions_skipped_cards(qapp, tmp_path, monkeypatch) -> None:
    tab = _cross_session_tab(tmp_path)
    try:
        bad = tmp_path / "bad.eea"
        tab.files.append(bad)
        tab.results[str(bad)] = {"ok": False, "message": "坏卡"}
        out = tmp_path / "明细.csv"
        monkeypatch.setattr(
            QFileDialog, "getSaveFileName", staticmethod(lambda *a, **k: (str(out), ""))
        )
        infos: list[str] = []
        monkeypatch.setattr(
            QMessageBox, "information", staticmethod(lambda p, t, text: infos.append(str(text)))
        )
        tab._export_csv()
        assert infos and "1 张校验失败/未校验的卡未导出" in infos[-1], infos
    finally:
        tab.deleteLater()


# ---------------------------------------------------------------- UX-7/8 长任务与失败提示


def test_keygen_cancel_is_wired(qapp) -> None:
    """生成主密钥期间必须能取消（旧实现 cancel() 实现了却没接线，UX-8）。"""
    st = ProjectState(salt="00" * 16, students=[1])
    tab = BuildTab(st)

    class FakeKeygen:
        def __init__(self) -> None:
            self.cancelled = False

        def isRunning(self) -> bool:  # noqa: N802
            return True

        def cancel(self) -> None:
            self.cancelled = True

    try:
        fake = FakeKeygen()
        tab._keygen = fake
        assert tab.btn_gen_cancel.isVisible() is False, "不生成时取消按钮应隐藏"
        tab.cancel_keygen()
        assert fake.cancelled
        assert "取消" in tab.copy_hint.text()
    finally:
        tab.deleteLater()


def test_build_failure_shows_last_output(qapp) -> None:
    """打包失败提示要带最后几行输出，不能只说"退出码 1"（UX-7）。"""

    st = ProjectState(salt="00" * 16, students=[1])
    tab = BuildTab(st)
    criticals: list[str] = []
    try:
        import PySide6.QtWidgets as qw

        monkeypatch_ctx = pytest.MonkeyPatch()
        monkeypatch_ctx.setattr(
            qw.QMessageBox,
            "critical",
            staticmethod(lambda p, t, text: criticals.append(str(text))),
        )
        try:
            tab._on_done(False, "打包程序退出码 1\n\n最后输出：\n格式错误: 清单缺少 salt")
        finally:
            monkeypatch_ctx.undo()
        assert criticals and "清单缺少 salt" in criticals[0], criticals
    finally:
        tab.deleteLater()


def test_problems_dialog_is_scrollable(qapp, monkeypatch) -> None:
    """问题很多时用「摘要 + 可滚动详细信息」，不把全部文本塞进 QMessageBox（UX-7）。"""

    captured: dict = {}

    def fake_exec(self):  # noqa: ANN001
        captured["informative"] = self.informativeText()
        captured["detailed"] = self.detailedText()
        return 0

    monkeypatch.setattr(QMessageBox, "exec", fake_exec)
    st = ProjectState(salt="00" * 16, students=[1])
    tab = BuildTab(st)
    try:
        problems = [f"问题 {i}" for i in range(20)]
        tab._show_problems("配置有问题", "以下 20 个问题会阻止打包：", problems)
        assert captured["detailed"].count("问题") == 20
        assert "另有 12 条" in captured["informative"], captured["informative"]
    finally:
        tab.deleteLater()


def test_audit_dialog_verifies_whole_chain(qapp, tmp_path, monkeypatch) -> None:
    """审计对话框校验整个目录（含跨月链接），而不是只看最近一份（P3-6）。"""
    from app.core.audit import AuditLog

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "localappdata"))
    log = AuditLog(tmp_path / "audit")
    log.append("open_project", path="a")
    captured: dict = {}

    def fake_exec(self):  # noqa: ANN001
        captured["informative"] = self.informativeText()
        return 0

    monkeypatch.setattr(QMessageBox, "exec", fake_exec)
    win = MainWindow()
    try:
        monkeypatch.setattr(win, "_audit_dir", lambda: log.directory)
        win.show_audit()
        assert "通过" in captured["informative"], captured
        # 改坏日志后必须报不通过
        text = log.path.read_text(encoding="utf-8").replace('"a"', '"b"')
        log.path.write_text(text, encoding="utf-8")
        win.show_audit()
        assert "断链" in captured["informative"], captured
    finally:
        win.deleteLater()


def test_attendance_export_is_atomic_and_escaped(qapp, tmp_path, monkeypatch) -> None:
    """缺考名单 CSV：原子写 + 公式注入转义（P3-7/P3-8）。"""
    from app.core.attendance import AttendanceResult, AttendanceRow, SessionAttendance
    from app.ui.attendance_dialog import AttendanceDialog

    result = AttendanceResult(
        sessions=[
            SessionAttendance(
                session_id=1,
                rows=[AttendanceRow(1, 2, "一班", "unlisted", "=cmd|'/C calc'!A0")],
            )
        ]
    )
    dlg = AttendanceDialog(None, [], [], [])
    try:
        dlg.result = result
        out = tmp_path / "缺考.csv"
        monkeypatch.setattr(
            QFileDialog, "getSaveFileName", staticmethod(lambda *a, **k: (str(out), ""))
        )
        dlg._export()
        text = out.read_text(encoding="utf-8-sig")
        assert "'=cmd" in text, text
        assert not list(tmp_path.glob("*.tmp"))
    finally:
        dlg.deleteLater()


def test_dump_ui_missing_argument_is_actionable() -> None:
    env = dict(os.environ)
    env["QT_QPA_PLATFORM"] = "offscreen"
    proc = subprocess.run(
        [sys.executable, "-m", "app", "--dump-ui"],
        cwd=str(ROOT / "admin"),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        timeout=60,
    )
    assert proc.returncode == 2, (proc.returncode, proc.stdout, proc.stderr)
    assert "--dump-ui 需要一个输出目录" in proc.stderr, proc.stderr
    assert "IndexError" not in proc.stderr


# ---------------------------------------------------------------- r3 收口（A-P3）


def test_audit_dialog_states_anchor_boundary(qapp, tmp_path, monkeypatch) -> None:
    """审计对话框要如实说明"最新一份被删能否发现"（A-P3-1 的文案口径）。

    旧文案写死"通过（含跨月链接）"，暗示删除都能发现；实际最新一份没有后继文件，
    没有锚点时发现不了。现在有锚点/无锚点分别给出不同结论。
    """
    from app.core.audit import ANCHOR_NAME, AuditLog

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "localappdata"))
    directory = tmp_path / "audit"
    log = AuditLog(directory)
    log.append("open_project", path="a")
    (directory / ANCHOR_NAME).unlink()
    captured: dict = {}

    def fake_exec(self):  # noqa: ANN001
        captured["informative"] = self.informativeText()
        return 0

    monkeypatch.setattr(QMessageBox, "exec", fake_exec)
    win = MainWindow()
    try:
        monkeypatch.setattr(win, "_audit_dir", lambda: directory)
        win.show_audit()
        assert "没有审计锚点" in captured["informative"], captured

        # 下次写审计记录会自动建立锚点，此时必须能承诺覆盖"最新一份被删/清空"。
        AuditLog(directory).append("save_project", path="a")
        win.show_audit()
        assert "审计锚点" in captured["informative"], captured
        assert "被删/清空也会被发现" in captured["informative"], captured
    finally:
        win.deleteLater()


def test_open_project_warns_about_ignored_bank_keys(qapp, tmp_path, monkeypatch) -> None:
    """打开带非法题库键的旧工程：能打开，但要如实提示"忽略了什么"（P3 小项 2）。"""
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "localappdata"))
    proj = tmp_path / "old.eesproj"
    proj.write_text(
        json.dumps(
            {
                "version": 2,
                "salt": "00" * 16,
                "students": [1],
                "bank_paths": {"第一章 选择题": "x.json"},
                "sessions": [],
            },
            ensure_ascii=False,
        ),
        encoding="utf-8",
    )
    warnings: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "warning", staticmethod(lambda p, t, text: warnings.append(str(text)))
    )
    win = MainWindow()
    try:
        assert win._load_project(proj) is True, "非法题库键不能把整份工程锁死"
        assert warnings, "跳过了非法题库键却不告诉老师"
        assert "已忽略" in warnings[0] and "第一章 选择题" in warnings[0], warnings
        assert win.state.bank_paths == {}
    finally:
        win.deleteLater()


def test_export_csv_write_failure_is_actionable(qapp, tmp_path, monkeypatch) -> None:
    """明细 CSV 写盘失败要弹"发生了什么 + 怎么办"，不能从 Qt 槽里抛出去（A-P3-3）。"""
    tab = _cross_session_tab(tmp_path)
    out = tmp_path / "明细.csv"
    monkeypatch.setattr(
        QFileDialog, "getSaveFileName", staticmethod(lambda *a, **k: (str(out), ""))
    )

    def boom(*_a, **_k):
        raise OSError(13, "Permission denied")

    monkeypatch.setattr(answers_mod, "_write_csv_atomic", boom)
    criticals: list[tuple[str, str]] = []
    monkeypatch.setattr(
        QMessageBox,
        "critical",
        staticmethod(lambda p, t, text: criticals.append((str(t), str(text)))),
    )
    try:
        tab._export_csv()
    finally:
        tab.deleteLater()
    assert criticals, "写盘失败必须给出提示"
    assert criticals[0][0] == "导出失败", criticals
    assert "Excel" in criticals[0][1], "提示要说明常见原因（文件被 Excel 占用等）"
    assert not out.exists()


def test_no_session_degraded_bank_lookup_matches_grading(qapp, tmp_path, monkeypatch) -> None:
    """工程里没有场次时，判分预检/CSV 导出必须和判分本身用同一份扁平回退（A-P3-4）。

    旧实现：`_bank_by_qid()` 在"无场次"时退化成扁平 `qid -> Question`，但
    `_preflight`/`_export_csv` 只查 `(session_id, qid)`——判分能跑通，预检却把所有
    题号报成"本场次题库里找不到"、CSV 的"学生自报语言"也全部为空，把老师引向
    一个不存在的问题（换错工程）。
    """
    from app.core.models import ExamBank, Question

    st = ProjectState(salt="00" * 16)
    st.banks["m"] = ExamBank(
        exam_id="m",
        title="数学",
        pick=1,
        questions=[
            Question(id="q1", type="code", stem="写个函数", code_language="python", score=5)
        ],
    )
    tab = AnswersTab(st)
    f = tmp_path / "a.eea"
    tab.files = [f]
    tab.results = {
        str(f): {
            "ok": True,
            "sheet": {
                "student_id": 1,
                "session_id": 1,
                "qids": ["q1"],
                "answers": ["print(1)"],
                "submitted": True,
                "chosen_code_languages": {"q1": "cobol"},
            },
        }
    }
    shown: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "information", staticmethod(lambda p, t, text: shown.append(str(text)))
    )
    out = tmp_path / "明细.csv"
    monkeypatch.setattr(
        QFileDialog, "getSaveFileName", staticmethod(lambda *a, **k: (str(out), ""))
    )
    try:
        tab._precheck()
        text = shown[-1]
        assert "找不到的题号" not in text, text
        assert "数据齐全" in text, text

        tab._export_csv()
        content = out.read_text(encoding="utf-8-sig")
        assert "cobol（超出允许：python）" in content, (
            "无场次退化模式下 CSV 也必须能解析到题目（否则语言列全空）"
        )
    finally:
        tab.deleteLater()


def test_backup_receipt_key_masks_password_and_confirms(qapp, tmp_path, monkeypatch) -> None:
    """备份收据私钥的口令必须密码回显 + 二次确认（A-P3-5）。"""
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from PySide6.QtWidgets import QLineEdit

    import app.core.receipt as receipt_mod

    key = Ed25519PrivateKey.generate()
    monkeypatch.setattr(receipt_mod, "load_or_create_key", lambda *a, **k: key)
    out = tmp_path / "receipt-key.pem"
    entered = ["backup-pass", "backup-pass"]
    prompts: list[tuple[str, str, tuple]] = []

    def fake_get_text(parent, title, label, *args, **kwargs):  # noqa: ANN001
        prompts.append((str(title), str(label), args))
        return entered[len(prompts) - 1], True

    monkeypatch.setattr(QInputDialog, "getText", staticmethod(fake_get_text))
    monkeypatch.setattr(
        QFileDialog, "getSaveFileName", staticmethod(lambda *a, **k: (str(out), ""))
    )
    infos: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "information", staticmethod(lambda p, t, text: infos.append(str(text)))
    )
    tab = AnswersTab(ProjectState())
    try:
        tab._backup_receipt_key()
    finally:
        tab.deleteLater()

    assert len(prompts) == 2, "设置口令后必须再输入一次确认"
    for _title, _label, args in prompts:
        assert args and args[0] == QLineEdit.EchoMode.Password, "口令输入框必须密码回显"
    assert out.is_file()
    loaded = receipt_mod.load_key(out, "backup-pass")
    assert receipt_mod.fingerprint(signer=loaded) == receipt_mod.fingerprint(signer=key)
    assert infos and "已导出" in infos[0], infos


def test_backup_receipt_key_rejects_mismatched_confirmation(qapp, tmp_path, monkeypatch) -> None:
    """两次口令不一致时不能导出备份（否则备份出来的私钥永远打不开）。"""
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    import app.core.receipt as receipt_mod

    key = Ed25519PrivateKey.generate()
    monkeypatch.setattr(receipt_mod, "load_or_create_key", lambda *a, **k: key)
    out = tmp_path / "receipt-key.pem"
    entered = iter(["backup-pass-1", "backup-pass-2"])
    monkeypatch.setattr(
        QInputDialog, "getText", staticmethod(lambda *a, **k: (next(entered), True))
    )
    monkeypatch.setattr(
        QFileDialog, "getSaveFileName", staticmethod(lambda *a, **k: (str(out), ""))
    )
    warnings: list[str] = []
    monkeypatch.setattr(
        QMessageBox, "warning", staticmethod(lambda p, t, text: warnings.append(str(text)))
    )
    tab = AnswersTab(ProjectState())
    try:
        tab._backup_receipt_key()
    finally:
        tab.deleteLater()
    assert warnings and "不一致" in warnings[0], warnings
    assert not out.exists(), "口令不一致时不能写出备份文件"
