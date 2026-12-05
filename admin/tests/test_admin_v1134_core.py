"""v1.13.4 admin 核心层回归（P1-1 判分口径、A-P2-2/3/4/6/7/8、admin P3）。

全部落在 `app.core`（Qt-free），逐条对应 `round1/admin.md` 与
`round2/admin-infra.md` 的复现结论。跨语言一致性用**真实 exam-builder** 对照；
本机没有 Rust 产物时该组用例跳过（CI 的 python job 不编译 Rust）。
"""

from __future__ import annotations

import json
import os
import subprocess
import time
from pathlib import Path

import pytest
from pydantic import ValidationError

from app.core import audit as audit_mod
from app.core import state as state_mod
from app.core.audit import AuditLog, verify_chain, verify_file
from app.core.bank_import import load_paths
from app.core.csvsafe import sanitize_cell
from app.core.difficulty import check_difficulty_range, feasible_average
from app.core.grading import Policy, grade_sheet
from app.core.models import U64_MAX, ExamBank, Question, Section, SectionPart, Session, SessionExam
from app.core.receipt import sha256_file
from app.core.state import ProjectState
from app.core.timeparse import MAX_UNIX, TimeParseError, parse_rfc3339

ROOT = Path(__file__).resolve().parents[2]


def _bank(exam_id: str = "math", qids: list[str] | None = None) -> ExamBank:
    ids = qids or ["q1", "q2"]
    return ExamBank(
        exam_id=exam_id,
        title=exam_id,
        pick=len(ids),
        questions=[
            Question(id=qid, type="single", stem=f"题 {qid}", options=["A", "B"]) for qid in ids
        ],
    )


def _session(sid: int = 1, students: list[int] | None = None, file: str = "math.json") -> Session:
    return Session(
        session_id=sid,
        start="2026-12-20T09:00:00+08:00",
        end="2026-12-20T11:00:00+08:00",
        students=students or [1],
        exams=[SessionExam(file=file)],
    )


# ---------------------------------------------------------------- P3-1 时间解析


def test_parse_rfc3339_rejects_pre_1970_like_rust() -> None:
    """Rust `parse_rfc3339` 对 utc<0 返回 None；Python 以前接受 1969（P3-1）。"""
    assert parse_rfc3339("1970-01-01T00:00:00Z") == 0
    with pytest.raises(TimeParseError):
        parse_rfc3339("1969-12-31T23:59:59Z")


def test_parse_rfc3339_rejects_out_of_range_year() -> None:
    """Rust 限制 1..=9999；Python 以前会把 99999 年算成一个巨大时间戳。"""
    with pytest.raises(TimeParseError):
        parse_rfc3339("99999-01-01T00:00:00Z")


def test_session_rejects_pre_1970_window() -> None:
    with pytest.raises(ValidationError):
        Session(
            session_id=1,
            start="1969-12-31T23:00:00+08:00",
            end="1970-01-01T01:00:00+08:00",
            students=[1],
            exams=[SessionExam(file="math.json")],
        )


# ---------------------------------------------------------------- P3-2 空白字段


def test_whitespace_only_section_fields_rejected() -> None:
    """Rust `trim().is_empty()` 拒绝纯空白；Python 以前只查 min_length（P3-2）。"""
    for kwargs in (
        {"section_id": " ", "title": "大题", "file": "math.json"},
        {"section_id": "s1", "title": "  ", "file": "math.json"},
        {"section_id": "s1", "title": "大题", "file": "\t"},
    ):
        with pytest.raises(ValidationError):
            Section(**kwargs, count=1, difficulty=1)


def test_whitespace_only_part_fields_rejected() -> None:
    with pytest.raises(ValidationError):
        SectionPart(part_id=" ", title="部分", count=1, difficulty=1)
    with pytest.raises(ValidationError):
        SectionPart(part_id="p1", title=" ", count=1, difficulty=1)


def test_validate_reports_whitespace_section() -> None:
    st = ProjectState()
    st.banks["math"] = _bank()
    st.students = [1]
    # 绕过 pydantic 构造后直接改内存，模拟旧工程/手工编辑
    sec = Section(section_id="s1", title="大题", file="math.json", count=1, difficulty=1)
    sec.title = " "
    st.sessions = [
        Session(
            session_id=1,
            start="2026-12-20T09:00:00+08:00",
            end="2026-12-20T11:00:00+08:00",
            students=[1],
            exams=[],
            sections=[sec],
        )
    ]
    problems = st.validate()
    assert any("不能只包含空白" in p for p in problems), problems


# ---------------------------------------------------------------- P2-4 / P2-3 校验对齐


def test_legacy_options_over_26_rejected() -> None:
    """原生 JSON 的 30 个 legacy options：Python 以前放行、builder 拒绝（P2-4）。"""
    raw = json.dumps(
        {
            "exam_id": "big",
            "title": "big",
            "pick": 1,
            "questions": [
                {"id": "q1", "type": "single", "stem": "s", "options": [str(i) for i in range(30)]}
            ],
        }
    )
    with pytest.raises(ValidationError, match="26"):
        ExamBank.model_validate_json(raw)
    # 26 个仍合法
    ok = ExamBank(
        exam_id="ok",
        title="ok",
        pick=1,
        questions=[Question(id="q", type="single", stem="s", options=[str(i) for i in range(26)])],
    )
    assert len(ok.questions[0].options) == 26


def test_same_session_cross_bank_duplicate_qid_reported() -> None:
    """同一场次两库都有 q1 → 必须报（与 Rust validate_session_item_ids 对齐）。"""
    st = ProjectState()
    st.banks["a"] = _bank("a", ["q1", "q2"])
    st.banks["b"] = _bank("b", ["q1", "q3"])
    st.students = [1]
    st.sessions = [
        Session(
            session_id=1,
            start="2026-12-20T09:00:00+08:00",
            end="2026-12-20T11:00:00+08:00",
            students=[1],
            exams=[SessionExam(file="a.json"), SessionExam(file="b.json")],
        )
    ]
    problems = st.validate()
    assert any("重复题目 ID：q1" in p for p in problems), problems


def test_different_sessions_may_share_qid() -> None:
    """跨场次同 qid 是合法设计留白（A-P1-1 判分要按场次解析）。"""
    st = ProjectState()
    st.banks["a"] = _bank("a", ["q1"])
    st.banks["b"] = _bank("b", ["q1"])
    st.students = [1]
    st.sessions = [
        _session(1, [1], "a.json"),
        Session(
            session_id=2,
            start="2026-12-20T12:00:00+08:00",
            end="2026-12-20T14:00:00+08:00",
            students=[1],
            exams=[SessionExam(file="b.json")],
        ),
    ]
    assert not any("重复题目 ID" in p for p in st.validate())


def test_manifest_normalizes_legacy_bank_reference() -> None:
    """旧工程 `file="demo/math.json"` 写清单时归一成 `math.json`。

    builder 现在要求清单里的 path 相对 `--banks` 且可 canonicalize
    （S-P2-3 防路径穿越）；管理端打包把题库平铺成 `<exam_id>.json`，
    不归一化的话旧工程会"检查配置通过、打包报找不到文件"。
    状态本身必须保持不变（只改清单副本）。
    """
    st = ProjectState(salt="00" * 16, students=[1])
    st.banks["math"] = _bank("math")
    st.sessions = [_session(1, [1], "demo/math.json")]
    manifest = st.build_manifest()
    assert manifest.sessions[0].exams[0].file == "math.json"
    assert st.sessions[0].exams[0].file == "demo/math.json", "不能就地改写状态"


def test_manifest_normalizes_section_reference() -> None:
    st = ProjectState(salt="00" * 16, students=[1])
    st.banks["math"] = _bank("math")
    st.sessions = [
        Session(
            session_id=1,
            start="2026-12-20T09:00:00+08:00",
            end="2026-12-20T11:00:00+08:00",
            students=[1],
            exams=[],
            sections=[
                Section(section_id="s1", title="大题", file="demo/math.json", count=1, difficulty=1)
            ],
        )
    ]
    manifest = st.build_manifest()
    assert manifest.sessions[0].sections[0].file == "math.json"


# ---------------------------------------------------------------- P2-7 难度 DP 上限


def test_difficulty_dp_does_not_freeze_large_bank() -> None:
    """2×2000 题 + 难度区间 + 抽全部：validate 必须远快于旧实现（P2-7）。"""
    st = ProjectState()
    for name in ("a", "b"):
        st.banks[name] = ExamBank(
            exam_id=name,
            title=name,
            pick=2000,
            questions=[
                Question(
                    id=f"{name}-{i}",
                    type="single",
                    stem="s",
                    options=["A", "B"],
                    difficulty=(i % 5) + 1,
                )
                for i in range(2000)
            ],
        )
    st.students = [1]
    st.sessions = [
        Session(
            session_id=1,
            start="2026-12-20T09:00:00+08:00",
            end="2026-12-20T11:00:00+08:00",
            students=[1],
            exams=[
                SessionExam(file="a.json", pick=2000, difficulty_min=1, difficulty_max=5),
                SessionExam(file="b.json", pick=2000, difficulty_min=1, difficulty_max=5),
            ],
        )
    ]
    start = time.perf_counter()
    problems = st.validate()
    elapsed = time.perf_counter() - start
    assert elapsed < 2.0, f"validate 仍会冻结 UI：{elapsed:.2f}s"
    assert not any("可达平均难度" in p for p in problems), problems


def test_oversized_difficulty_falls_back_with_explicit_hint() -> None:
    """规模超限时用滑动窗口近似判定，并在文案里明确"近似"（P2-7）。"""
    bank = ExamBank(
        exam_id="big",
        title="big",
        pick=3000,
        questions=[
            Question(
                id=f"q{i}",
                type="single",
                stem="s",
                options=["A", "B"],
                difficulty=1,
            )
            for i in range(3000)
        ],
    )
    problems = check_difficulty_range(bank, 3000, 5, 5)
    assert problems and "滑动窗口近似" in problems[0], problems


def test_feasible_average_still_exact_for_small_input() -> None:
    """快速窗口路径不能改变小规模精确结论。"""
    assert feasible_average([1, 3], 1, 1, 1) is True
    assert feasible_average([1, 3], 1, 2, 2) is False
    assert feasible_average([1, 2, 3, 4], 2, 1, 4) is True


# ---------------------------------------------------------------- P2-8 外部题库畸形数据


def _write_pair(tmp_path: Path, payload: dict, answers: dict) -> list[Path]:
    q = tmp_path / "choice.questions.json"
    a = tmp_path / "choice.answers.json"
    q.write_text(json.dumps(payload), encoding="utf-8")
    a.write_text(json.dumps(answers), encoding="utf-8")
    return [q, a]


def test_bank_import_count_not_int_is_per_file_error(tmp_path: Path) -> None:
    paths = _write_pair(
        tmp_path,
        {
            "format_version": 2,
            "type": "choice",
            "role": "questions",
            "count": "abc",
            "questions": [
                {
                    "id": "CH-001",
                    "stem": "s",
                    "content": {"kind": "options", "options": {"A": "1", "B": "2"}},
                }
            ],
        },
        {
            "format_version": 2,
            "type": "choice",
            "role": "answers",
            "count": 1,
            "answers": [{"id": "CH-001", "verdict": {"kind": "single", "answer": "A"}}],
        },
    )
    loaded, errors, _warn = load_paths(paths)  # 不能抛异常
    assert loaded == []
    assert errors and "count" in errors[0] and "choice.questions.json" in errors[0]


def test_bank_import_non_object_question_is_per_file_error(tmp_path: Path) -> None:
    paths = _write_pair(
        tmp_path,
        {
            "format_version": 2,
            "type": "choice",
            "role": "questions",
            "count": 1,
            "questions": ["oops"],
        },
        {
            "format_version": 2,
            "type": "choice",
            "role": "answers",
            "count": 1,
            "answers": [{"id": "CH-001", "verdict": {"kind": "single", "answer": "A"}}],
        },
    )
    _loaded, errors, _warn = load_paths(paths)
    assert errors and "不是对象" in errors[0], errors


def test_bank_import_bad_blank_count_is_per_file_error(tmp_path: Path) -> None:
    paths = _write_pair(
        tmp_path,
        {
            "format_version": 2,
            "type": "fill_blank",
            "role": "questions",
            "count": 1,
            "questions": [
                {
                    "id": "CH-001",
                    "stem": "s",
                    "content": {"kind": "template", "template": "____①____", "blank_count": "x"},
                }
            ],
        },
        {
            "format_version": 2,
            "type": "fill_blank",
            "role": "answers",
            "count": 1,
            "answers": [{"id": "CH-001", "verdict": {"kind": "blanks", "answer": ["a"]}}],
        },
    )
    _loaded, errors, _warn = load_paths(paths)
    assert errors and "blank_count" in errors[0], errors


def test_bank_import_native_bad_json_is_per_file_error(tmp_path: Path) -> None:
    bad = tmp_path / "bad.json"
    bad.write_text("{not json", encoding="utf-8")
    _loaded, errors, _warn = load_paths([bad])
    assert errors and "UTF-8 JSON" in errors[0]


# ---------------------------------------------------------------- 收卷判分（P1-1 核心）


def test_grade_sheet_uses_session_specific_bank() -> None:
    """两场次同 qid：真 `grade_sheet` 必须按卡场次取标准答案（A-P1-1）。"""
    q_a = Question(
        id="q1",
        type="single",
        stem="A 卷题",
        options=["A", "B"],
        answer={"kind": "single", "answer": "A"},
    )
    q_b = Question(
        id="q1",
        type="single",
        stem="B 卷题",
        options=["A", "B"],
        answer={"kind": "single", "answer": "B"},
    )
    bank = {(1, "q1"): q_a, (2, "q1"): q_b}
    policy = Policy()
    sheet_a = {"student_id": 1, "session_id": 1, "qids": ["q1"], "answers": ["A"]}
    sheet_b = {"student_id": 2, "session_id": 2, "qids": ["q1"], "answers": ["B"]}
    ra = grade_sheet(bank, sheet_a, policy)
    rb = grade_sheet(bank, sheet_b, policy)
    assert (ra[0].status, ra[0].expected) == ("correct", "A")
    assert (rb[0].status, rb[0].expected) == ("correct", "B")
    # 旧行为（全局 qid 字典）会把 session1 判成 wrong
    legacy = {"q1": q_b}
    assert grade_sheet(legacy, sheet_a, policy)[0].status == "wrong"


def test_grade_sheet_unknown_session_marks_unknown() -> None:
    """答题卡场次不在工程里时不能猜标准答案，必须标 unknown。"""
    bank = {
        (1, "q1"): Question(
            id="q1", type="single", stem="s", answer={"kind": "single", "answer": "A"}
        )
    }
    sheet = {"student_id": 9, "session_id": 99, "qids": ["q1"], "answers": ["A"]}
    assert grade_sheet(bank, sheet, Policy())[0].status == "unknown"


# ---------------------------------------------------------------- P3-8 CSV 公式注入


@pytest.mark.parametrize("dangerous", ["=1+1", "+1", "-1", "@SUM(A1)", "\t=cmd"])
def test_csv_sanitize_escapes_formula_prefix(dangerous: str) -> None:
    assert sanitize_cell(dangerous) == "'" + dangerous


@pytest.mark.parametrize("safe", ["普通答案", "x = 1", "", 42, None])
def test_csv_sanitize_keeps_normal_cells(safe) -> None:
    assert sanitize_cell(safe) == safe


def test_csv_sanitize_row_is_used_by_export_writers() -> None:
    """整行安全化 helper 不能是死代码：导出写入器必须走它（P3 小项 4）。

    旧实现只有 `sanitize_cell`，`sanitize_row` 全仓无调用——"以为走了统一入口"
    的误解比重复代码更危险。这里同时验证行为与接线（写入器源码里使用 sanitize_row）。
    """
    import inspect

    from app.core.csvsafe import sanitize_row
    from app.ui.attendance_dialog import AttendanceDialog
    from app.ui.tab_answers import _write_csv_atomic

    assert sanitize_row(["=1+1", "正常", 3]) == ["'=1+1", "正常", 3]
    assert "sanitize_row" in inspect.getsource(_write_csv_atomic)
    assert "sanitize_row" in inspect.getsource(AttendanceDialog._export)


# ---------------------------------------------------------------- P3-12 大文件哈希流式


def test_sha256_file_matches_hashlib(tmp_path: Path) -> None:
    import hashlib

    p = tmp_path / "big.bin"
    p.write_bytes(b"x" * (3 * 1024 * 1024 + 7))
    assert sha256_file(p) == hashlib.sha256(p.read_bytes()).hexdigest()
    # 分块大小可调，结果不变
    assert sha256_file(p, chunk_size=1024) == sha256_file(p)


# ---------------------------------------------------------------- A-P2-6 交卷时间范围


def test_validate_unix_seconds_rejects_extremes() -> None:
    from app.core.timeparse import validate_unix_seconds

    assert validate_unix_seconds(0) == 0
    assert validate_unix_seconds(MAX_UNIX) == MAX_UNIX
    for bad in (2**63, 2**64 - 1, 9999999999999999, -1, "123", True, 1.5):
        with pytest.raises(TimeParseError):
            validate_unix_seconds(bad)


# ---------------------------------------------------------------- A-P2-2 保存/载入


def test_save_refuses_unloadable_state(tmp_path: Path) -> None:
    """内存里被绕过校验的脏数据不能写盘（旧行为：保存成功、重开失败）。"""
    st = ProjectState()
    st.banks["math"] = _bank()
    st.bank_paths["math"] = str(tmp_path / "math.json")
    st.students = [1]
    st.sessions = [_session()]
    # 模拟 UI 直接赋值：u64 上界之外
    st.sessions[0].students = [U64_MAX + 1]
    target = tmp_path / "proj.json"
    with pytest.raises(ValueError) as exc:
        st.save(target)
    assert "拒绝写入" in str(exc.value)
    assert "u64" in str(exc.value)
    assert not target.exists()


def test_save_refuses_duplicate_students(tmp_path: Path) -> None:
    st = ProjectState(students=[1, 1])
    with pytest.raises(ValueError, match="重复"):
        st.save(tmp_path / "p.json")


def test_load_actionable_errors(tmp_path: Path) -> None:
    bad = tmp_path / "bad.eesproj"
    bad.write_text(
        json.dumps({"version": 2, "salt": "00" * 16, "students": "abc"}),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="学生名单格式错误"):
        ProjectState.load(bad)

    corrupt = tmp_path / "corrupt.eesproj"
    corrupt.write_text("{not json", encoding="utf-8")
    (tmp_path / "corrupt.eesproj.bak").write_text("{}", encoding="utf-8")
    with pytest.raises(ValueError, match=".bak"):
        ProjectState.load(corrupt)

    sess = tmp_path / "sess.eesproj"
    sess.write_text(
        json.dumps(
            {
                "version": 2,
                "salt": "00" * 16,
                "students": [1],
                "sessions": [
                    {"session_id": 1, "start": "bad", "end": "bad", "students": [1], "exams": []}
                ],
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="第 1 个场次"):
        ProjectState.load(sess)


def test_load_skips_invalid_bank_key_instead_of_locking_project(tmp_path: Path) -> None:
    """非法 bank_paths key 跳过而不是整份拒绝（P3 小项 2）。

    旧实现任一 key 非法就让整份工程打不开，而界面没有修改入口——旧版本（早于
    exam_id 校验）保存过带空格/中文标点 key 的工程会进入"打不开、也修不了"的
    锁死状态。现在跳过该条并记录可读告警，工程照常打开；真正的路径穿越仍由
    `write_temp_banks` 的 `safe_bank_path` 挡住（见 test_security.py）。
    """
    p = tmp_path / "p.eesproj"
    p.write_text(
        json.dumps(
            {
                "version": 2,
                "salt": "00" * 16,
                "students": [1],
                "bank_paths": {"../../evil": "x.json", "good": "good.json"},
                "sessions": [],
            }
        ),
        encoding="utf-8",
    )
    st = ProjectState.load(p)
    assert "../../evil" not in st.bank_paths
    assert st.bank_paths == {"good": "good.json"}
    assert any("已忽略" in w and "../../evil" in w for w in st.load_warnings), st.load_warnings


def test_save_uses_unique_tmp_and_restricts_permissions(tmp_path: Path, monkeypatch) -> None:
    p = tmp_path / "proj.json"
    seen: list[str] = []
    real_replace = state_mod.os.replace

    def record(src, dst):  # noqa: ANN001
        seen.append(Path(src).name)
        return real_replace(src, dst)

    monkeypatch.setattr(state_mod.os, "replace", record)
    ProjectState(students=[1]).save(p)
    assert seen and all(name.endswith(".tmp") for name in seen), seen
    assert "proj.json.tmp" not in seen, "临时文件名必须带 pid+序号，不能固定"
    assert any(".tmp" in name and str(os.getpid()) in name for name in seen), seen
    assert not list(tmp_path.glob("*.tmp")), "临时文件必须清理"
    if os.name != "nt":
        assert p.stat().st_mode & 0o777 == 0o600


def test_roster_modes_roundtrip(tmp_path: Path) -> None:
    st = ProjectState(students=[1])
    st.sessions = [_session()]
    st.set_session_roster_mode(1, "all")
    p = tmp_path / "p.json"
    st.save(p)
    back = ProjectState.load(p)
    assert back.session_roster_modes == {1: "all"}


# ---------------------------------------------------------------- A-P2-5 验签模式


def test_verification_mode_distinguishes_self_and_foreign() -> None:
    from app.core.receipt import VERIFY_FOREIGN, VERIFY_LOCAL, VERIFY_MISSING, verification_mode

    assert verification_mode("aaaa", "aaaa") == VERIFY_LOCAL
    assert verification_mode("bbbb", "aaaa") == VERIFY_FOREIGN
    assert verification_mode("", "aaaa") == VERIFY_MISSING
    assert verification_mode("bbbb", None) == VERIFY_FOREIGN
    assert verification_mode("", None) == VERIFY_MISSING


def test_verify_receipt_detailed_wrong_key_regression(tmp_path: Path) -> None:
    """核心层语义不能变：显式传了本机私钥、但收据是别人签的 → wrong_key。"""
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    from app.core.receipt import verify_receipt_detailed

    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"sheet")
    key_a = Ed25519PrivateKey.generate()
    key_b = Ed25519PrivateKey.generate()
    from app.core.receipt import build_receipt

    data = build_receipt([(sheet, {"student_id": 1, "session_id": 1})], signer=key_a)
    ok, reason = verify_receipt_detailed(data, signer=key_b)
    assert not ok and reason == "wrong_key"
    # 换机场景：不传本机私钥、用收据内嵌公钥验证 → ok
    ok, reason = verify_receipt_detailed(data)
    assert ok and reason == "ok"


# ---------------------------------------------------------------- P3-6 审计日志


def test_audit_cross_month_chain_and_deletion_detection(tmp_path: Path) -> None:
    log = AuditLog(tmp_path)
    log.append("open_project", path="a.eesproj")
    # 模拟"上个月"的文件：改名后本月的 AuditLog 应把 prev 接到它的尾哈希
    previous = tmp_path / "audit-202501.jsonl"
    log.path.rename(previous)
    log2 = AuditLog(tmp_path)
    log2.append("save_project", path="a.eesproj")
    ok, problems = verify_chain(tmp_path)
    assert ok, problems
    first = json.loads(log2.path.read_text(encoding="utf-8").splitlines()[0])
    assert first["prev"] != "", "跨月第一条必须接上上一份日志的尾哈希"

    # 整份删掉上个月日志 → 跨文件断链必须被发现
    previous.unlink()
    ok, problems = verify_chain(tmp_path)
    assert not ok
    assert any("不存在的上一份日志" in p for p in problems), problems


def test_audit_append_fsyncs(tmp_path: Path, monkeypatch) -> None:
    calls: list[int] = []
    real = audit_mod.os.fsync

    def record(fd: int) -> None:
        calls.append(fd)
        real(fd)

    monkeypatch.setattr(audit_mod.os, "fsync", record)
    AuditLog(tmp_path).append("save_project", path="x")
    assert calls, "审计记录必须 fsync，断电不能丢最后一条"


def test_verify_file_still_detects_tamper(tmp_path: Path) -> None:
    log = AuditLog(tmp_path)
    log.append("open_project", path="a")
    assert verify_file(log.path)
    text = log.path.read_text(encoding="utf-8").replace('"a"', '"b"')
    log.path.write_text(text, encoding="utf-8")
    assert not verify_file(log.path)


# ---------------------------------------------------------------- 跨语言一致性（真 builder）


def _release_bin(stem: str, *, root: Path | None = None) -> Path:
    """在 target/release 与 target/<triple>/release 里找发布二进制。

    release 工作流用 `cargo build --release --target x86_64-pc-windows-msvc` 构建，
    产物在 `target/<triple>/release/`；只认 `target/release/` 会让这两条跨语言用例在
    **发布链**上静默 skip（v1.13.5 的 tag 工作流因此把 skipped=9 抬到 11 而失败），
    等于"发布前最后一道检查"反而没跑。
    """
    base = root or ROOT
    exe = stem + (".exe" if os.name == "nt" else "")
    candidates = [base / "target" / "release" / exe]
    candidates += sorted((base / "target").glob(f"*/release/{exe}"))
    for cand in candidates:
        if cand.is_file():
            return cand
    pytest.skip(f"本机没有 {stem} 产物（CI 的 python job 不编译 Rust）")


def _builder() -> Path:
    return _release_bin("exam-builder")


def _stub() -> Path:
    return _release_bin("exam-client")


def test_release_bin_finds_triple_target_layout(tmp_path: Path) -> None:
    """发布链用 `--target <triple>` 构建，产物在 target/<triple>/release/。

    v1.13.5 的 tag 工作流在这里把 skipped 从 9 抬到 11 而失败——两条跨语言用例被
    误判成"本机没有产物"。这个用例钉住两种布局都能找到。
    """
    exe_name = "exam-builder" + (".exe" if os.name == "nt" else "")
    triple = tmp_path / "target" / "x86_64-pc-windows-msvc" / "release"
    triple.mkdir(parents=True)
    (triple / exe_name).write_bytes(b"")
    assert _release_bin("exam-builder", root=tmp_path) == triple / exe_name

    plain = tmp_path / "target" / "release"
    plain.mkdir(parents=True)
    (plain / exe_name).write_bytes(b"")
    # 两种布局并存时优先 target/release（与各脚本一致）。
    assert _release_bin("exam-builder", root=tmp_path) == plain / exe_name


def _build_with_manifest(
    tmp_path: Path, banks: dict[str, dict], manifest: dict
) -> subprocess.CompletedProcess:
    banks_dir = tmp_path / "banks"
    banks_dir.mkdir()
    for name, payload in banks.items():
        (banks_dir / f"{name}.json").write_text(
            json.dumps(payload, ensure_ascii=False), encoding="utf-8"
        )
    manifest_path = tmp_path / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False), encoding="utf-8")
    env = dict(os.environ)
    env["EXAM_MASTER"] = "11" * 32
    return subprocess.run(
        [
            str(_builder()),
            "build",
            "--manifest",
            str(manifest_path),
            "--banks",
            str(banks_dir),
            "--stub",
            str(_stub()),
            "--out",
            str(tmp_path / "out.exe"),
            "--allow-weak-kdf",
            "--force",
        ],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        timeout=120,
    )


def _manifest_for(session_files: list[str]) -> dict:
    return {
        "version": 2,
        "salt": "00" * 16,
        "kdf": {"m_cost": 65536, "t_cost": 3, "p_cost": 1},
        "sessions": [
            {
                "session_id": 1,
                "start": "2026-12-20T09:00:00+08:00",
                "end": "2026-12-20T11:00:00+08:00",
                "students": [1],
                "exams": [{"file": f} for f in session_files],
            }
        ],
        "time": {"mode": "off", "url": "", "pubkey": "", "max_skew": 300},
        "student_review": "none",
        "capture_guard": True,
    }


def test_real_builder_rejects_cross_bank_duplicate_qid(tmp_path: Path) -> None:
    """两端对"同场次跨库重复 qid"的判断必须一致（P2-3）。"""
    banks = {
        "a": {
            "exam_id": "a",
            "title": "a",
            "pick": 1,
            "questions": [
                {"id": "q1", "type": "single", "stem": "s", "options": ["A", "B"], "answer": "A"}
            ],
        },
        "b": {
            "exam_id": "b",
            "title": "b",
            "pick": 1,
            "questions": [
                {"id": "q1", "type": "single", "stem": "s", "options": ["A", "B"], "answer": "A"}
            ],
        },
    }
    result = _build_with_manifest(tmp_path, banks, _manifest_for(["a.json", "b.json"]))
    output = result.stdout + result.stderr
    assert result.returncode != 0, output
    assert "重复题目 ID" in output or "重复题目" in output, output


def test_real_builder_rejects_legacy_options_over_26(tmp_path: Path) -> None:
    """两端对"legacy options >26"的判断必须一致（P2-4）。"""
    banks = {
        "big": {
            "exam_id": "big",
            "title": "big",
            "pick": 1,
            "questions": [
                {
                    "id": "q1",
                    "type": "single",
                    "stem": "s",
                    "options": [str(i) for i in range(30)],
                    "answer": "A",
                }
            ],
        }
    }
    result = _build_with_manifest(tmp_path, banks, _manifest_for(["big.json"]))
    output = result.stdout + result.stderr
    assert result.returncode != 0, output
    assert "26" in output, output
