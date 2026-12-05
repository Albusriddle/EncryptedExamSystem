from __future__ import annotations

import json
from pathlib import Path

import pytest

from app.core.models import ExamBank, KdfParams, Question, Session, SessionExam
from app.core.state import ProjectState


def _bank(exam_id: str = "math", n: int = 10, pick: int = 3) -> ExamBank:
    return ExamBank(
        exam_id=exam_id,
        title=f"{exam_id} 科目",
        pick=pick,
        questions=[
            Question(id=f"q{i}", type="single", stem=f"题{i}", options=["A", "B"]) for i in range(n)
        ],
    )


def _session(sid: int = 1, students: list[int] | None = None, file: str = "math.json") -> Session:
    return Session(
        session_id=sid,
        start="2026-12-20T09:00:00+08:00",
        end="2026-12-20T11:00:00+08:00",
        students=students or [2021001],
        exams=[SessionExam(file=file)],
    )


def _state() -> ProjectState:
    st = ProjectState()
    st.add_bank(_bank(), "/tmp/math.json")
    st.students = [2021001]
    st.sessions = [_session()]
    return st


# ---------------------------------------------------------------- 基础


def test_salt_is_generated_16_bytes() -> None:
    st = ProjectState()
    assert len(bytes.fromhex(st.salt)) == 16


def test_add_and_remove_bank() -> None:
    st = ProjectState()
    st.add_bank(_bank())
    assert "math" in st.banks
    st.remove_bank("math")
    assert not st.banks


def test_remove_bank_also_prunes_sessions() -> None:
    """删题库后，场次里对它的引用必须一并清掉，否则会留下悬空引用。"""
    st = _state()
    st.remove_bank("math")
    assert st.sessions[0].exams == []


def test_next_session_id() -> None:
    st = ProjectState()
    assert st.next_session_id() == 1
    st.sessions = [_session(1), _session(5)]
    assert st.next_session_id() == 6


def test_upsert_session_replaces() -> None:
    st = _state()
    s = _session()
    s.students = [9999]
    st.upsert_session(s)
    assert len(st.sessions) == 1
    assert st.sessions[0].students == [9999]


# ---------------------------------------------------------------- 校验


def test_valid_state_has_no_problems() -> None:
    assert _state().validate() == []


def test_empty_state_reports_everything_missing() -> None:
    problems = ProjectState().validate()
    text = " | ".join(problems)
    assert "题库" in text
    assert "学生" in text
    assert "场次" in text


def test_missing_bank_reference_is_reported() -> None:
    st = _state()
    st.sessions = [_session(file="nope.json")]
    problems = st.validate()
    assert any("不存在的题库" in p for p in problems)


def test_student_overlap_is_reported() -> None:
    """同一学生跨重叠场次必须报——与 Rust 端 check_student_overlap 对齐。"""
    st = _state()
    st.sessions = [
        _session(1, [2021001]),
        Session(
            session_id=2,
            start="2026-12-20T10:00:00+08:00",  # 与场次 1 重叠
            end="2026-12-20T12:00:00+08:00",
            students=[2021001],  # 同一学生
            exams=[SessionExam(file="math.json")],
        ),
    ]
    problems = st.validate()
    assert any("时间重叠" in p and "同时在两场" in p for p in problems)


def test_overlap_without_shared_students_is_ok() -> None:
    """重叠但学生无交集是合法分班，不应报错。"""
    st = _state()
    st.sessions = [
        _session(1, [2021001]),
        Session(
            session_id=2,
            start="2026-12-20T10:00:00+08:00",
            end="2026-12-20T12:00:00+08:00",
            students=[2022002],
            exams=[SessionExam(file="math.json")],
        ),
    ]
    problems = st.validate()
    assert not any("时间重叠" in p for p in problems)


def test_duplicate_student_in_session_reported() -> None:
    st = _state()
    # 绕过 Session 的 validator 直接构造，模拟从 project.json 加载到脏数据
    st.sessions[0].students = [1, 1]
    problems = st.validate()
    assert any("重复" in p for p in problems)


# ---------------------------------------------------------------- 存取


def test_save_never_writes_master(tmp_path: Path) -> None:
    """project.json 绝不能含 master。"""
    st = _state()
    p = tmp_path / "proj.json"
    st.save(p)
    text = p.read_text(encoding="utf-8")
    data = json.loads(text)
    assert "master" not in text.lower()
    assert "master" not in data


def test_save_and_load_roundtrip(tmp_path: Path) -> None:
    bank_file = tmp_path / "math.json"
    bank_file.write_text(_bank().model_dump_json(by_alias=True), encoding="utf-8")

    st = ProjectState()
    st.add_bank(_bank(), str(bank_file))
    st.students = [2021001, 2021002]
    st.sessions = [_session(1, [2021001])]
    proj = tmp_path / "proj.json"
    st.save(proj)

    loaded = ProjectState.load(proj)
    assert loaded.salt == st.salt
    assert loaded.students == st.students
    assert len(loaded.sessions) == 1
    assert "math" in loaded.banks  # 题库被重新读取


def test_load_tolerates_missing_bank_file(tmp_path: Path) -> None:
    """题库源文件被删了也要能打开工程，只是题库为空、由 UI 提示重导入。"""
    st = ProjectState()
    st.add_bank(_bank(), str(tmp_path / "gone.json"))
    proj = tmp_path / "proj.json"
    st.save(proj)

    loaded = ProjectState.load(proj)
    assert loaded.banks == {}
    assert "math" in loaded.bank_paths  # 路径记录保留


def test_kdf_default_is_strong() -> None:
    k = KdfParams()
    assert k.m_cost >= 65536
    assert k.t_cost >= 3


# ---------------------------------------------------------------- 草稿场次


def test_new_draft_session_is_valid_draft() -> None:
    """新建场次必须是"可用草稿"：有编号、时间窗合法、学生取全局名单。"""
    st = ProjectState()
    st.students = [2021001, 2021002]
    s = st.new_draft_session()

    assert s.session_id == 1
    assert s.students == [2021001, 2021002]
    assert s.exams == []  # 还没选科目
    from app.core.timeparse import parse_rfc3339

    assert parse_rfc3339(s.start) < parse_rfc3339(s.end), "默认时间窗必须合法"


def test_new_draft_session_ids_increase() -> None:
    st = ProjectState()
    st.sessions = [st.new_draft_session()]
    assert st.new_draft_session().session_id == 2


def test_validate_reports_session_without_exams() -> None:
    st = ProjectState()
    st.add_bank(_bank())
    st.students = [2021001]
    st.sessions = [st.new_draft_session()]
    problems = st.validate()
    assert any("还没有选择任何考试科目" in p for p in problems)


def test_validate_reports_empty_roster() -> None:
    st = _state()
    st.sessions[0].students = []
    problems = st.validate()
    assert any("学号名单为空" in p for p in problems)


# ---------------------------------------------------------------- 班级（第十四轮之后）


def test_classes_roundtrip(tmp_path) -> None:
    from app.core.models import StudentClass
    from app.core.state import ProjectState

    st = ProjectState(salt="00" * 16, students=[1, 2, 3])
    st.classes = [StudentClass(name="一班", code="C1", students=[1, 2])]
    p = tmp_path / "proj.json"
    st.save(p)

    back = ProjectState.load(p)
    assert [c.name for c in back.classes] == ["一班"]
    assert back.classes[0].students == [1, 2]
    assert back.classes[0].code == "C1"


def test_old_project_without_classes_loads(tmp_path) -> None:
    """老工程没有 classes 字段，必须能正常打开。"""
    import json

    from app.core.state import ProjectState

    p = tmp_path / "old.json"
    p.write_text(
        json.dumps({"version": 1, "salt": "00" * 16, "students": [1], "sessions": []}),
        encoding="utf-8",
    )
    st = ProjectState.load(p)
    assert st.students == [1]
    assert st.classes == []


def test_class_members_must_be_in_global_list() -> None:
    from app.core.models import StudentClass
    from app.core.state import ProjectState

    st = ProjectState(students=[1])
    st.classes = [StudentClass(name="一班", students=[1, 999])]
    problems = st.validate()
    assert any("不在学生名单" in x for x in problems), problems


def test_set_students_prunes_class_members() -> None:
    from app.core.models import StudentClass
    from app.core.state import ProjectState

    st = ProjectState(students=[1, 2, 3])
    st.classes = [StudentClass(name="一班", students=[1, 2, 3])]
    st.set_students([1, 3])
    assert st.classes[0].students == [1, 3], "删掉的学号必须同步从班级里移除"


def test_project_version_is_2_and_rejects_newer(tmp_path) -> None:
    import json

    from app.core.state import PROJECT_VERSION, ProjectState

    st = ProjectState(salt="00" * 16, students=[1])
    p = tmp_path / "p.json"
    st.save(p)
    assert json.loads(p.read_text(encoding="utf-8"))["version"] == PROJECT_VERSION

    p.write_text(json.dumps({"version": PROJECT_VERSION + 1, "salt": "00" * 16}), encoding="utf-8")
    with pytest.raises(ValueError, match="比本程序支持"):
        ProjectState.load(p)


def test_broken_class_gives_readable_error(tmp_path) -> None:
    import json

    from app.core.state import ProjectState

    p = tmp_path / "bad.json"
    p.write_text(
        json.dumps(
            {
                "version": 2,
                "salt": "00" * 16,
                "students": [1],
                "classes": [{"name": "x", "students": [-5]}],
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="第 1 个班级"):
        ProjectState.load(p)


def test_validate_reports_difficulty_problems() -> None:
    """「检查配置」必须提前发现难度区间问题，而不是等打包才报。"""
    from app.core.models import ExamBank, Question, Session, SessionExam

    st = ProjectState()
    st.banks["m"] = ExamBank(
        exam_id="m",
        title="数学",
        pick=1,
        questions=[
            Question(id="a", type="single", stem="s", answer="A", difficulty=1),
            Question(id="b", type="single", stem="s", answer="A", difficulty=3),
        ],
    )
    st.bank_paths["m"] = "m.json"
    st.students = [1]
    st.sessions.append(
        Session(
            session_id=1,
            start="2026-12-20T09:00:00+08:00",
            end="2026-12-20T11:00:00+08:00",
            students=[1],
            exams=[SessionExam(file="m.json", pick=1, difficulty_min=2, difficulty_max=2)],
        )
    )
    problems = st.validate()
    assert any("可达平均难度" in p for p in problems), problems


def test_save_fsyncs_temp_file(tmp_path: Path, monkeypatch) -> None:
    """保存工程必须 fsync 临时文件：断电后不能出现「空的新文件」。"""
    from app.core import state as state_mod

    calls: list[int] = []
    real = state_mod.os.fsync

    def record(fd: int) -> None:
        calls.append(fd)
        real(fd)

    monkeypatch.setattr(state_mod.os, "fsync", record)
    p = tmp_path / "proj.json"
    ProjectState(students=[1]).save(p)
    assert calls, "保存时至少要对临时文件 fsync 一次"
    assert ProjectState.load(p).students == [1]


def test_save_keeps_bak_of_previous_version(tmp_path: Path) -> None:
    p = tmp_path / "proj.json"
    st = ProjectState(students=[1])
    st.save(p)
    st.students = [1, 2]
    st.save(p)
    bak = tmp_path / "proj.json.bak"
    assert bak.is_file(), "覆盖前要留一份 .bak"
    assert ProjectState.load(bak).students == [1]
    assert ProjectState.load(p).students == [1, 2]


def test_save_restores_project_when_replace_fails(tmp_path: Path, monkeypatch) -> None:
    """新文件没能顶上去时，旧工程必须放回原位——不能「保存一次就没了」。

    顺序是 `os.replace(path, bak)` → `os.replace(tmp, path)`；第二步失败时如果
    不把 .bak 挪回去，老师的工程文件就凭空消失了（而 .bak 只在同目录、名字也变了）。
    """
    from app.core import state as state_mod

    p = tmp_path / "proj.json"
    ProjectState(students=[1]).save(p)
    real_replace = state_mod.os.replace
    calls = {"n": 0}

    def flaky(src, dst):
        calls["n"] += 1
        if calls["n"] == 2:  # 1: 旧文件→.bak；2: 新文件→目标（这里失败）
            raise OSError(28, "No space left on device")
        return real_replace(src, dst)

    monkeypatch.setattr(state_mod.os, "replace", flaky)
    with pytest.raises(OSError):
        ProjectState(students=[1, 2]).save(p)

    assert p.is_file(), "替换失败后旧工程必须回到原位"
    assert ProjectState.load(p).students == [1], "回到原位的应该是上一版内容"


def test_check_savable_rejects_non_bool_capture_guard(tmp_path: Path) -> None:
    """`save()` 会原样写 capture_guard，而 `load()` 对非 bool 直接拒绝。

    "保存成功、重开打不开"正是 `check_savable()` 要挡的场景；界面之外的赋值
    （脚本/测试夹具）可以绕过类型校验，所以这里补上（P3 小项 5）。
    """
    st = ProjectState(students=[1])
    st.capture_guard = "false"  # type: ignore[assignment]
    problems = st.check_savable()
    assert any("capture_guard" in p for p in problems), problems
    with pytest.raises(ValueError, match="capture_guard"):
        st.save(tmp_path / "bad.eesproj")
    assert not (tmp_path / "bad.eesproj").exists()


def test_check_savable_rejects_wrong_time_types(tmp_path: Path) -> None:
    """time.mode / time.max_skew 类型不对时，重开工程会抛异常，必须在写盘前拦住。"""
    st = ProjectState(students=[1])
    st.time_mode = 123  # type: ignore[assignment]
    st.time_max_skew = "300"  # type: ignore[assignment]
    problems = st.check_savable()
    assert any("time.mode" in p for p in problems), problems
    assert any("max_skew" in p for p in problems), problems
    with pytest.raises(ValueError, match="max_skew"):
        st.save(tmp_path / "bad.eesproj")


def test_load_bank_paths_skips_invalid_key_and_reports(tmp_path: Path) -> None:
    """旧工程里的非法题库键不能把整份工程锁死，但要如实汇报（P3 小项 2）。"""
    import json as _json

    p = tmp_path / "p.eesproj"
    p.write_text(
        _json.dumps(
            {
                "version": 2,
                "salt": "00" * 16,
                "students": [1],
                "bank_paths": {"第一章 选择题": "x.json", "ok-key": "ok.json"},
                "sessions": [],
            }
        ),
        encoding="utf-8",
    )
    st = ProjectState.load(p)
    assert st.bank_paths == {"ok-key": "ok.json"}
    assert st.load_warnings and "第一章 选择题" in st.load_warnings[0]
