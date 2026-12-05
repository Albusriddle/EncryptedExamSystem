"""答题卡 Tab：批量解密、校验学生交上来的 .eea 文件。

数据来源是学生端在学生机器上写的加密答题卡。解密需要主密钥，所以这一页
要求教师粘贴主密钥——与打包页相同的红线：**只经环境变量传给子进程**，
不落盘、不出现在进程列表里。
"""

from __future__ import annotations

import csv
import json
import os
import shutil
import subprocess
import tempfile
from datetime import datetime
from pathlib import Path

from PySide6.QtCore import Qt, QThread, Signal
from PySide6.QtGui import QCursor
from PySide6.QtWidgets import (
    QAbstractItemView,
    QCheckBox,
    QFileDialog,
    QGroupBox,
    QHBoxLayout,
    QHeaderView,
    QInputDialog,
    QLabel,
    QLineEdit,
    QMenu,
    QMessageBox,
    QPushButton,
    QTableWidget,
    QTableWidgetItem,
    QToolTip,
    QVBoxLayout,
    QWidget,
)

from app.core.csvsafe import sanitize_row
from app.core.grading import (
    TYPE_LABELS,
    TYPE_ORDER,
    Policy,
    grade_sheet,
    is_graded,
    score_table,
    summarize,
)
from app.core.paths import package_file_filter
from app.core.state import ProjectState, match_bank_exam_id
from app.core.subproc import no_window_kwargs
from app.core.timeparse import (
    TimeParseError,
    format_unix_local_zoned,
    validate_unix_seconds,
)
from app.ui.tab_build import builder_exe
from app.ui.widgets import fit_button_text, make_checkbox

COLUMNS = ["文件", "学号", "场次", "题数", "已答", "未答", "交卷时间", "状态", "说明"]

GRADE_COLUMNS = [
    "学号",
    "场次",
    "题号",
    "题型",
    "状态",
    "学生作答",
    "标准答案",
    "得分",
    "满分",
    "人工调整",
]


def collect_eea(paths: list[Path]) -> list[Path]:
    """展开拖进来的路径：目录取其下所有 .eea，文件只收 .eea。"""
    out: list[Path] = []
    for p in paths:
        if p.is_dir():
            out.extend(sorted(p.glob("*.eea")))
        elif p.suffix.lower() == ".eea":
            out.append(p)
    return out


def master_error(text: str) -> str | None:
    """主密钥输入校验；返回可行动的错误文案，None 表示合法。

    旧实现只查 `len == 64`：64 个非十六进制字符也能"通过"，直到子进程报错。
    打包页早已做完整 hex 校验，两页口径应一致（P3-14）。
    """
    value = (text or "").strip()
    if len(value) != 64:
        return "主密钥应为 64 位十六进制。"
    if any(c not in "0123456789abcdefABCDEF" for c in value):
        return "主密钥应为 64 位十六进制（只能包含 0-9、a-f）。"
    return None


def submitted_text(value) -> tuple[str, bool]:
    """把答题卡里不可信的 `submitted_unix` 转成展示文本。

    返回 `(文本, 是否异常)`。`2**63` / `2**64-1` 这类极值会让
    `datetime.fromtimestamp` 抛 OverflowError/OSError；旧实现没有 try/except，
    Qt 槽里的异常会把收卷页弹成"程序遇到错误"、CSV 导出中断（P2-6）。
    """
    if value in (None, ""):
        return "未交卷", False
    try:
        unix = validate_unix_seconds(value)
        return format_unix_local_zoned(unix), False
    except TimeParseError:
        return "交卷时间异常", True


def _write_csv_atomic(path: Path, header: list, rows: list) -> None:
    """原子写 CSV：断电/磁盘满不会留下半截成绩表；单元格做公式注入转义。"""
    import io

    from app.core.fsutil import atomic_write

    buf = io.StringIO()
    writer = csv.writer(buf)
    writer.writerow(sanitize_row(header))
    for row in rows:
        writer.writerow(sanitize_row(row))
    atomic_write(Path(path), buf.getvalue().encode("utf-8-sig"))


def write_export_bundle(
    base: Path,
    csv_files: list[tuple[str, list, list]],
    extra_files: dict[str, bytes] | None = None,
) -> list[Path]:
    """把一组导出文件"全有或全无"地落到目标目录，返回写出的路径。

    为什么不能逐个直接写目标目录：判分导出一次写 5 个 CSV + 说明.txt，磁盘满/
    目录只读/某个 CSV 正被 Excel 占用时，旧实现会在目录里留下 1–4 个 CSV 却没有
    说明.txt，老师无法判断这次导出是否完整（A-P3-3）。
    这里先写进目标目录内的临时子目录（同卷，`os.replace` 才是原子的），全部成功
    后再逐个移动；任何一步失败都清掉临时目录与已移动文件，目标目录保持原样。
    """
    from app.core.fsutil import atomic_write

    # 临时目录必须建在目标目录里：跨卷 rename 不是原子操作。
    staging = Path(tempfile.mkdtemp(prefix=".ees-export-", dir=base))
    names = [name for name, _header, _rows in csv_files]
    extra = extra_files or {}
    names += list(extra)
    moved: list[Path] = []
    try:
        for name, header, rows in csv_files:
            _write_csv_atomic(staging / name, header, rows)
        for name, payload in extra.items():
            atomic_write(staging / name, payload)
        for name in names:
            target = base / name
            os.replace(staging / name, target)
            moved.append(target)
    except BaseException:
        for path in moved:
            # 回滚已移动的文件；清理失败不能掩盖真正的写盘异常。
            try:
                path.unlink(missing_ok=True)
            except OSError:
                pass
        raise
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    return moved


def run_tool(cmd: list[str], env: dict[str, str]) -> tuple[str, str, int]:
    """调用外部工具并按 **UTF-8** 解码输出。

    为什么必须单独抽出来、且显式指定 encoding：
    `subprocess.run(..., text=True)` 在中文 Windows 上会用 GBK 解码子进程输出，
    而 `exam-builder` 输出的是 UTF-8。解码发生在读取线程里，失败时异常不会抛给
    调用方，只会得到空字符串——界面上表现为"无输出"，把真实原因彻底吞掉
    （v0.3.1 实测：教师输入正确 master 也解不开，实际是解码失败）。
    """
    cp = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        timeout=120,
        **no_window_kwargs(),
    )
    return cp.stdout or "", cp.stderr or "", cp.returncode


class VerifyWorker(QThread):
    """逐个调用 `exam-builder verify-answer-sheet --json`。"""

    one_done = Signal(str, dict)
    all_done = Signal()

    def __init__(self, files: list[Path], master: str, package: Path | None) -> None:
        super().__init__()
        self.files = files
        self.master = master
        self.package = package
        self._stop = False
        self._proc: subprocess.Popen[str] | None = None

    def cancel(self) -> None:
        self._stop = True
        if self._proc is not None and self._proc.poll() is None:
            self._proc.terminate()

    def run(self) -> None:  # noqa: D102 - QThread 约定
        try:
            for f in self.files:
                if self._stop:
                    break
                # 用完整路径而不是文件名：不同机器会产出同名文件
                # （同一学号同一场次），按名字索引会互相覆盖。
                self.one_done.emit(str(f), self._verify_one(f))
            self.all_done.emit()
        finally:
            # master 不长期留在 worker 内
            self.master = ""

    def _verify_one(self, path: Path) -> dict:
        cmd = [str(builder_exe()), "verify-answer-sheet", str(path), "--json"]
        if self.package is not None:
            cmd += ["--package", str(self.package)]
        env = dict(os.environ)
        env["EXAM_MASTER"] = self.master
        try:
            self._proc = subprocess.Popen(
                cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                env=env,
                **no_window_kwargs(),
            )
            try:
                out, err = self._proc.communicate(timeout=120)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                out, err = self._proc.communicate()
                return {"ok": False, "message": "校验工具超时（120 秒），已终止"}
            code = self._proc.returncode
        except Exception as e:  # noqa: BLE001 - 子进程任何异常都要变成一行结果
            return {"ok": False, "message": f"调用校验工具失败：{e}"}
        finally:
            self._proc = None
        line = out.strip().splitlines()
        payload = {}
        if line:
            try:
                payload = json.loads(line[-1])
            except json.JSONDecodeError:
                payload = {"ok": False, "message": (out or err).strip()[:200]}
        if not payload:
            detail = (err or out or "").strip()
            if not detail:
                detail = (
                    f"校验工具没有任何输出（退出码 {code}）——可能被杀毒软件拦截，或程序文件损坏"
                )
            payload = {"ok": False, "message": detail[:200]}
        return payload


class ReviewWorker(QThread):
    """后台运行 exam-builder review-paper，避免阻塞 GUI。"""

    done = Signal(str)
    failed = Signal(str)

    def __init__(self, cmd: list[str], env: dict[str, str]) -> None:
        super().__init__()
        self.cmd = cmd
        self.env = env
        self._proc: subprocess.Popen[str] | None = None

    def cancel(self) -> None:
        if self._proc is not None and self._proc.poll() is None:
            self._proc.terminate()

    def run(self) -> None:
        try:
            self._proc = subprocess.Popen(
                self.cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                env=self.env,
                **no_window_kwargs(),
            )
            try:
                out, err = self._proc.communicate(timeout=120)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.communicate()
                self.failed.emit("review-paper 超时（120 秒），已终止")
                return
            code = self._proc.returncode
        except Exception as e:  # noqa: BLE001
            self.failed.emit(f"调用 review-paper 失败：{e}")
            return
        finally:
            self._proc = None
            self.env = {}
        if code != 0:
            self.failed.emit((err or out).strip()[:1000] or f"退出码 {code}")
            return
        self.done.emit(out)


def _language_note(chosen: str, question) -> str:
    """把“学生自报语言”整理成给老师看的一列。

    - 学生没选 → 空；
    - 老师未限制语言 → 原样显示；
    - 在允许集合内 → 原样显示；
    - 不在允许集合内 → 标注“超出允许”，提示老师人工留意（不参与判分）。
    """
    if not chosen:
        return ""
    allowed: list[str] = []
    if question is not None:
        allowed = list(getattr(question, "code_languages", []) or [])
        single = getattr(question, "code_language", None)
        if not allowed and single:
            allowed = [single]
    if not allowed or chosen in allowed:
        return chosen
    return f"{chosen}（超出允许：{'/'.join(allowed)}）"


class AnswersTab(QWidget):
    """答题卡列表 + 校验 + 自动判分 + 导出。"""

    def __init__(self, state: ProjectState, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self.state = state
        self.files: list[Path] = []
        self.results: dict[str, dict] = {}
        self.worker: VerifyWorker | None = None
        self._review_worker: ReviewWorker | None = None
        #: 判分明细（ItemResult），跨学生展平
        self.grade_rows: list = []

        lay = QVBoxLayout(self)
        self.setAcceptDrops(True)

        tip = QLabel(
            "把学生交上来的 answers-<学号>-<场次>-<指纹8位>.eea 拖进来（或点【添加文件】）。\n"
            "校验需要主密钥；必须指定本次考试的学生端 exe，才能核对答题卡是否绑定本包原卷"
            "（不证明答题卡作者身份）。"
        )
        tip.setWordWrap(True)
        lay.addWidget(tip)

        row = QHBoxLayout()
        row.addWidget(QLabel("主密钥"))
        self.master = QLineEdit()
        self.master.setEchoMode(QLineEdit.EchoMode.Password)
        self.master.setPlaceholderText("64 位十六进制；只经环境变量传给校验进程")
        row.addWidget(self.master, 1)
        self.btn_eye = QPushButton("显示")
        self.btn_eye.setCheckable(True)
        self.btn_eye.setFixedWidth(56)
        self.btn_eye.toggled.connect(
            lambda on: self.master.setEchoMode(
                QLineEdit.EchoMode.Normal if on else QLineEdit.EchoMode.Password
            )
        )
        row.addWidget(self.btn_eye)

        row.addWidget(QLabel("学生端包（必选，用于绑定校验）"))
        self.pkg = QLineEdit()
        self.pkg.setPlaceholderText("本次考试用的学生端 exe")
        row.addWidget(self.pkg, 1)
        btn_pkg = QPushButton("选择")
        btn_pkg.clicked.connect(self._pick_package)
        row.addWidget(btn_pkg)
        lay.addLayout(row)

        btns = QHBoxLayout()
        self.btn_add = QPushButton("添加文件")
        self.btn_add.clicked.connect(self._add_files)
        btns.addWidget(self.btn_add)
        self.btn_dir = QPushButton("添加文件夹")
        self.btn_dir.clicked.connect(self._add_dir)
        btns.addWidget(self.btn_dir)
        self.btn_clear = QPushButton("清空列表")
        self.btn_clear.clicked.connect(self._clear)
        btns.addWidget(self.btn_clear)
        btns.addStretch(1)
        self.btn_verify = QPushButton("开始校验")
        self.btn_verify.clicked.connect(self._start)
        btns.addWidget(self.btn_verify)
        # 校验是逐个文件起子进程；以前没有取消入口，只能等或关窗口（UX-8）。
        self.btn_verify_cancel = QPushButton("取消校验")
        self.btn_verify_cancel.setEnabled(False)
        self.btn_verify_cancel.clicked.connect(self._cancel_verify)
        btns.addWidget(self.btn_verify_cancel)
        self.btn_absent = QPushButton("缺考名单")
        self.btn_absent.setEnabled(False)
        self.btn_absent.clicked.connect(self._show_attendance)
        btns.addWidget(self.btn_absent)
        btns.addStretch(1)
        lay.addLayout(btns)

        # 第二行放“收据/导出”类长按钮，避免被压缩成“签发答题卡收据...”
        btns2 = QHBoxLayout()
        self.btn_receipt = QPushButton("签发答题卡收据")
        self.btn_receipt.setToolTip("用教师私钥对当前答题卡文件哈希签名，防止收卷后被改")
        self.btn_receipt.setEnabled(False)
        self.btn_receipt.clicked.connect(self._issue_receipt)
        self.btn_verify_receipt = QPushButton("验证收据")
        self.btn_verify_receipt.clicked.connect(self._verify_receipt)
        self.btn_receipt_key = QPushButton("备份收据私钥")
        self.btn_receipt_key.setToolTip(
            "把 receipt-key.pem 导出到安全位置（换机/重装后验证旧收据用）"
        )
        self.btn_receipt_key.clicked.connect(self._backup_receipt_key)
        # 收据是可选审计凭证，不放在主流程；收进“审计”菜单。
        self.btn_audit = QPushButton("审计")
        audit_menu = QMenu(self.btn_audit)
        audit_menu.addAction("签发答题卡收据", self._issue_receipt)
        audit_menu.addAction("验证收据", self._verify_receipt)
        audit_menu.addAction("备份收据私钥", self._backup_receipt_key)
        audit_menu.addAction("恢复收据私钥", self._restore_receipt_key)
        audit_menu.addAction("考后查看原卷", self._review_paper)
        self.btn_audit.setMenu(audit_menu)
        btns2.addWidget(self.btn_audit)
        self.btn_csv = QPushButton("导出原始作答 CSV")
        self.btn_csv.setToolTip("只导出学生原始作答，不含分数；判分请用下方「导出判分结果…」")
        self.btn_csv.clicked.connect(self._export_csv)
        self.btn_csv.setEnabled(False)
        btns2.addWidget(self.btn_csv)
        btns2.addStretch(1)
        for btn in (
            self.btn_add,
            self.btn_dir,
            self.btn_clear,
            self.btn_verify,
            self.btn_verify_cancel,
            self.btn_absent,
            self.btn_receipt,
            self.btn_verify_receipt,
            self.btn_receipt_key,
            self.btn_audit,
            self.btn_csv,
            btn_pkg,
        ):
            fit_button_text(btn)
        lay.addLayout(btns2)

        self.table = QTableWidget(0, len(COLUMNS))
        self.table.setHorizontalHeaderLabels(COLUMNS)
        self.table.setEditTriggers(QAbstractItemView.EditTrigger.NoEditTriggers)
        self.table.setSelectionBehavior(QAbstractItemView.SelectionBehavior.SelectRows)
        header = self.table.horizontalHeader()
        header.setSectionResizeMode(QHeaderView.ResizeMode.ResizeToContents)
        header.setStretchLastSection(True)
        lay.addWidget(self.table, 1)

        self.status = QLabel("尚未校验")
        lay.addWidget(self.status)

        # ---------------------------------------------------------------- 判分
        box = QGroupBox("自动判分")
        bl = QVBoxLayout(box)

        type_row = QHBoxLayout()
        type_row.addWidget(QLabel("自动判分题型："))
        self.chk_types: dict[str, QCheckBox] = {}
        for key, label in (
            ("single", "单选题"),
            ("multiple", "多选题"),
            ("judge", "判断题"),
            ("fill", "填空题"),
            ("fix", "改错题"),
        ):
            cb = make_checkbox(label)
            cb.setChecked(key in ("single", "multiple", "judge"))
            self.chk_types[key] = cb
            type_row.addWidget(cb)
        type_row.addStretch(1)
        bl.addLayout(type_row)

        rule_row = QHBoxLayout()
        self.chk_case = make_checkbox("忽略大小写")
        self.chk_case.setChecked(True)
        self.chk_space = make_checkbox("忽略空白字符")
        self.chk_space.setChecked(True)
        self.chk_partial = make_checkbox("填空/改错按项给分")
        self.chk_partial.setToolTip("默认整题全对才给分；勾上后按答对的空/行比例给分")
        rule_row.addWidget(QLabel("匹配规则："))
        rule_row.addWidget(self.chk_case)
        rule_row.addWidget(self.chk_space)
        rule_row.addWidget(self.chk_partial)
        rule_row.addStretch(1)
        bl.addLayout(rule_row)

        gbtn = QHBoxLayout()
        self.btn_precheck = QPushButton("预检")
        self.btn_precheck.clicked.connect(self._precheck)
        self.btn_grade = QPushButton("生成成绩")
        self.btn_grade.clicked.connect(self._grade)
        self.btn_grade_csv = QPushButton("导出判分结果")
        self.btn_grade_csv.clicked.connect(self._export_grading)
        self.btn_grade_csv.setEnabled(False)
        gbtn.addWidget(self.btn_precheck)
        gbtn.addWidget(self.btn_grade)
        gbtn.addWidget(self.btn_grade_csv)
        gbtn.addStretch(1)
        for btn in (self.btn_precheck, self.btn_grade, self.btn_grade_csv):
            fit_button_text(btn)
        bl.addLayout(gbtn)

        self.grade_table = QTableWidget(0, len(GRADE_COLUMNS))
        self.grade_table.setHorizontalHeaderLabels(GRADE_COLUMNS)
        self.grade_table.setEditTriggers(
            QAbstractItemView.EditTrigger.DoubleClicked
            | QAbstractItemView.EditTrigger.SelectedClicked
            | QAbstractItemView.EditTrigger.EditKeyPressed
        )
        self.grade_table.setSelectionBehavior(QTableWidget.SelectionBehavior.SelectRows)
        gh = self.grade_table.horizontalHeader()
        gh.setSectionResizeMode(QHeaderView.ResizeMode.ResizeToContents)
        gh.setStretchLastSection(True)
        self.grade_table.itemChanged.connect(self._on_score_edited)
        bl.addWidget(self.grade_table, 1)

        self.grade_summary = QLabel("尚未判分")
        bl.addWidget(self.grade_summary)
        lay.addWidget(box, 1)

        # 结果只对"当时那把主密钥 + 那个包"有效；改了输入还留着"通过"等于给错误背书
        self.master.textChanged.connect(self._invalidate)
        self.pkg.textChanged.connect(self._invalidate)

    # ---------------------------------------------------------------- 拖放

    def dragEnterEvent(self, event) -> None:  # noqa: N802 - Qt 约定
        if self._busy():
            event.ignore()
            return
        if event.mimeData().hasUrls() and any(
            u.toLocalFile().lower().endswith(".eea") for u in event.mimeData().urls()
        ):
            event.acceptProposedAction()

    def dropEvent(self, event) -> None:  # noqa: N802 - Qt 约定
        if self._busy():
            event.ignore()
            return
        files = collect_eea([Path(u.toLocalFile()) for u in event.mimeData().urls()])
        if files:
            self._append(files)
            event.acceptProposedAction()

    def _reset_grading(self) -> None:
        """输入变了，旧成绩必须一起作废——否则会导出与当前输入不符的分数。"""
        self.grade_rows = []
        self.grade_table.blockSignals(True)
        self.grade_table.setRowCount(0)
        self.grade_table.blockSignals(False)
        self.grade_summary.setText("尚未判分")
        self.btn_grade_csv.setEnabled(False)

    def _invalidate(self) -> None:
        """主密钥/包变了，之前的结果全部作废。"""
        if self._busy():
            # 校验进行中输入本该是禁用的；这里是双保险，防止内部改动绕过
            return
        self._reset_grading()
        if not self.results:
            return
        self.results.clear()
        self.btn_csv.setEnabled(False)
        self.btn_absent.setEnabled(False)
        self._refill()
        self.status.setText("输入已变更，请重新校验")

    # ---------------------------------------------------------------- 文件

    def _pick_package(self) -> None:
        path, _ = QFileDialog.getOpenFileName(self, "选择学生端包", "", package_file_filter())
        if path:
            self.pkg.setText(path)

    def _add_files(self) -> None:
        paths, _ = QFileDialog.getOpenFileNames(
            self, "选择答题卡", "", "答题卡 (*.eea);;所有文件 (*)"
        )
        self._append([Path(p) for p in paths])

    def _add_dir(self) -> None:
        d = QFileDialog.getExistingDirectory(self, "选择包含答题卡的文件夹")
        if d:
            self._append(sorted(Path(d).glob("*.eea")))

    def _busy(self) -> bool:
        """校验进行中：列表必须冻结，否则结果会和表格错位。"""
        return self.worker is not None and self.worker.isRunning()

    def _append(self, paths: list[Path]) -> None:
        if self._busy():
            return
        for p in paths:
            if p not in self.files:
                self.files.append(p)
        # 列表变了，上一次的校验结果不再可信——清掉，避免导出时混进旧文件
        self.results.clear()
        self.btn_csv.setEnabled(False)
        self._refill()

    def _clear(self) -> None:
        if self._busy():
            return
        self.files.clear()
        self.results.clear()
        self._reset_grading()
        self._refill()
        self.btn_csv.setEnabled(False)
        self.btn_absent.setEnabled(False)
        self.status.setText("尚未校验")

    def _refill(self) -> None:
        self.table.setRowCount(len(self.files))
        for row, path in enumerate(self.files):
            self.table.setItem(row, 0, QTableWidgetItem(path.name))
            for col in range(1, len(COLUMNS)):
                self._set(row, col, "")
        self.status.setText(f"共 {len(self.files)} 个文件，尚未校验")

    def _set(self, row: int, col: int, text: str, color: str | None = None) -> None:
        item = QTableWidgetItem(text)
        if color:
            from PySide6.QtGui import QColor

            item.setForeground(QColor(color))
        self.table.setItem(row, col, item)

    # ---------------------------------------------------------------- 校验

    def _start(self) -> None:
        if self._busy():
            return
        self._reset_grading()
        self.btn_absent.setEnabled(False)
        if not self.files:
            QMessageBox.information(self, "提示", "请先添加答题卡文件。")
            return
        master = self.master.text().strip()
        err = master_error(master)
        if err:
            QMessageBox.warning(self, "主密钥不对", err)
            return
        pkg_text = self.pkg.text().strip()
        if not pkg_text:
            QMessageBox.warning(
                self,
                "必须选择学生端包",
                "校验必须指定本次考试的学生端 exe，才能核对答题卡是否绑定本包原卷。\n"
                "请在「学生端包」一栏选择本次打包输出的 exe。",
            )
            return
        pkg = Path(pkg_text)
        if not pkg.is_file():
            QMessageBox.warning(self, "找不到包", f"学生端包不存在：{pkg}")
            return

        self.results.clear()
        self._set_editing_enabled(False)
        self.btn_verify.setEnabled(False)
        self.btn_verify_cancel.setEnabled(True)
        self.status.setText("校验中…")
        self.worker = VerifyWorker(self.files, master, pkg)
        self.worker.one_done.connect(self._on_one)
        self.worker.all_done.connect(self._on_all)
        self.worker.start()

    def _cancel_verify(self) -> None:
        """请求取消校验：终止当前子进程，其余文件不再继续。"""
        if self.worker is not None and self.worker.isRunning():
            self.worker.cancel()
            self.status.setText("正在取消校验…")
            self.btn_verify_cancel.setEnabled(False)

    def _on_one(self, key: str, result: dict) -> None:
        try:
            self._apply_one_result(key, result)
        except Exception as e:  # noqa: BLE001 - Qt 槽异常会变成全局 excepthook 弹窗
            # 答题卡是不可信输入：任何解析异常都不能把整页炸掉（P2-6）。
            row = next((i for i, p in enumerate(self.files) if str(p) == key), None)
            if row is not None:
                self._set(row, 7, "✗ 结果解析失败", "#c0392b")
                self._set(row, 8, f"{type(e).__name__}: {e}"[:120])
            self.status.setText("有一张答题卡的结果解析失败，其余继续")

    def _apply_one_result(self, key: str, result: dict) -> None:
        self.results[key] = result
        row = next((i for i, p in enumerate(self.files) if str(p) == key), None)
        if row is None:
            return
        sheet = result.get("sheet") or {}
        ok = bool(result.get("ok"))
        binding = result.get("binding")
        # 状态必须分别表达「校验成功/失败」与「是否绑定所选包」。
        # builder 对"绑定失败"返回 ok=false + binding=false，因此不能只在 ok 时看 binding。
        if binding is False:
            status = "✗ 与所选包不匹配"
        elif ok:
            status = "✓ 通过（已绑定）" if binding else "✓ 通过（未校验绑定）"
        else:
            status = "✗ 失败"
        note = ""
        if not sheet:
            for col in range(1, 7):
                self._set(row, col, "—")
        else:
            total = len(sheet.get("qids") or [])
            answered = sum(1 for a in (sheet.get("answers") or []) if a is not None)
            self._set(row, 1, str(sheet.get("student_id", "—")))
            self._set(row, 2, str(sheet.get("session_id", "—")))
            self._set(row, 3, str(total))
            self._set(row, 4, str(answered))
            self._set(row, 5, str(total - answered))
            text, bad_time = submitted_text(sheet.get("submitted_unix"))
            self._set(row, 6, text)
            if bad_time:
                note = "交卷时间异常（未采用该时间）"
        self._set(row, 7, status, None if ok else "#c0392b")
        message = "" if ok else str(result.get("message", ""))
        self._set(row, 8, (message or note)[:120])
        tooltip = message or note
        if tooltip:
            self.table.item(row, 7).setToolTip(tooltip)

    def _set_editing_enabled(self, on: bool) -> None:
        # 主密钥/包也算"编辑态"：校验中改它们会触发 _invalidate，把结果清空
        for w in (
            self.btn_add,
            self.btn_dir,
            self.btn_clear,
            self.master,
            self.pkg,
            self.btn_eye,
        ):
            w.setEnabled(on)

    def shutdown(self) -> None:
        if self.worker is not None and self.worker.isRunning():
            self.worker.cancel()
            if not self.worker.wait(5000):
                # subprocess.run 本身不可中断；兜底终止线程，避免 Qt abort。
                self.worker.terminate()
                self.worker.wait(1000)
        if self._review_worker is not None and self._review_worker.isRunning():
            self._review_worker.cancel()
            if not self._review_worker.wait(2000):
                self._review_worker.terminate()
                self._review_worker.wait(1000)

    def _on_all(self) -> None:
        self._set_editing_enabled(True)
        self.btn_verify.setEnabled(True)
        self.btn_verify_cancel.setEnabled(False)
        ok = sum(1 for r in self.results.values() if r.get("ok"))
        self.status.setText(f"校验完成：{ok} 通过 / {len(self.results) - ok} 失败")
        self.btn_csv.setEnabled(ok > 0)
        self.btn_absent.setEnabled(bool(self.results))
        self.btn_receipt.setEnabled(ok > 0)

    def _issue_receipt(self) -> None:
        from app.core.receipt import build_receipt, fingerprint, load_or_create_key

        files = []
        for path in self.files:
            r = self.results.get(str(path)) or {}
            if r.get("ok") and r.get("sheet"):
                files.append((path, r["sheet"]))
        if not files:
            QMessageBox.information(self, "没有可签发的答题卡", "请先完成校验。")
            return
        tag = datetime.now().strftime("%Y%m%d-%H%M%S")
        path, _ = QFileDialog.getSaveFileName(
            self, "保存答题卡收据", f"答题卡收据-{tag}.json", "收据 (*.json)"
        )
        if not path:
            return
        try:
            key = load_or_create_key()
            pkg_text = self.pkg.text().strip()
            if pkg_text and not Path(pkg_text).is_file():
                QMessageBox.warning(self, "找不到包", f"学生端包不存在：{pkg_text}")
                return
            data = build_receipt(files, package=pkg_text, signer=key)
            # 原子写：收据是收卷审计凭证，半截 JSON 等于凭证作废。
            from app.core.fsutil import atomic_write

            atomic_write(
                Path(path),
                json.dumps(data, ensure_ascii=False, indent=2).encode("utf-8"),
            )
            self._audit(
                "receipt_issued",
                path=path,
                count=len(files),
                fingerprint=data.get("key_fingerprint", ""),
            )
        except Exception as e:  # noqa: BLE001
            QMessageBox.critical(self, "签发失败", str(e))
            return
        QMessageBox.information(
            self,
            "已签发",
            f"收据已保存：\n{path}\n\n"
            f"签名密钥指纹：{fingerprint(key)}\n"
            "请同时备份私钥（appdata 下 receipt-key.pem）。",
        )

    def _review_paper(self) -> None:
        """教师电脑上查看某学生原卷；不经过学生端时间门禁。"""
        pkg_text = self.pkg.text().strip()
        master = self.master.text().strip()
        if not pkg_text or not Path(pkg_text).is_file():
            QMessageBox.warning(self, "缺少学生端包", "请先选择学生端 exe。")
            return
        err = master_error(master)
        if err:
            QMessageBox.warning(self, "缺少主密钥", f"请先输入教师主密钥。\n\n{err}")
            return
        student, ok = QInputDialog.getText(self, "考后查看原卷", "学号：")
        if not ok or not student.strip().isdigit():
            return
        session, ok = QInputDialog.getText(self, "考后查看原卷", "场次编号：")
        if not ok or not session.strip().isdigit():
            return
        out, _ = QFileDialog.getSaveFileName(
            self,
            "保存原卷 JSON",
            f"原卷-学号{student.strip()}-场次{session.strip()}.json",
            "JSON (*.json)",
        )
        if not out:
            return
        if self._review_worker is not None and self._review_worker.isRunning():
            QMessageBox.information(self, "正在生成", "上一次原卷导出还未完成。")
            return
        cmd = [
            str(builder_exe()),
            "review-paper",
            "--package",
            pkg_text,
            "--student",
            student.strip(),
            "--session",
            session.strip(),
        ]
        env = dict(os.environ)
        env["EXAM_MASTER"] = master
        self.status.setText("正在生成原卷…")
        self._review_worker = ReviewWorker(cmd, env)
        self._review_worker.done.connect(lambda stdout: self._on_review_done(stdout, Path(out)))
        self._review_worker.failed.connect(self._on_review_failed)
        self._review_worker.start()

    def _on_review_done(self, stdout: str, out: Path) -> None:
        try:
            from app.core.fsutil import atomic_write

            atomic_write(out, stdout.encode("utf-8"))
        except Exception as e:  # noqa: BLE001 - Qt 槽里抛出会变成全局"程序遇到错误"
            self.status.setText("原卷导出失败")
            QMessageBox.critical(
                self,
                "查看原卷失败",
                f"写入 {out} 失败（{type(e).__name__}: {e}）。\n"
                "常见原因：文件正被占用、目录只读/已被移除、磁盘已满。\n"
                "请换个目录或关闭占用该文件的程序后重试。",
            )
            return
        self.status.setText("原卷已导出")
        QMessageBox.information(self, "原卷已导出", f"已保存：\n{out}")

    def _on_review_failed(self, message: str) -> None:
        self.status.setText("原卷导出失败")
        QMessageBox.critical(self, "查看原卷失败", message)

    def _backup_receipt_key(self) -> None:
        from app.core.receipt import export_key, fingerprint, load_or_create_key

        try:
            key = load_or_create_key()
        except Exception as e:  # noqa: BLE001
            QMessageBox.critical(self, "无法读取收据私钥", str(e))
            return
        pw, ok = QInputDialog.getText(
            self,
            "备份口令",
            "设置备份口令（至少 8 位，留空=不加密）：",
            QLineEdit.EchoMode.Password,
        )
        if not ok:
            return
        pw = pw.strip()
        if pw and len(pw) < 8:
            QMessageBox.warning(self, "口令太短", "备份口令至少 8 位。")
            return
        if pw:
            # 与工程保存/打包页的口令流程一致：避免手滑打错一个字符，备份出来的
            # 私钥以后再也打不开（收据私钥是审计链路的根，丢了只能重新签发）。
            pw2, ok2 = QInputDialog.getText(
                self,
                "备份口令",
                "再次输入备份口令：",
                QLineEdit.EchoMode.Password,
            )
            if not ok2:
                return
            if pw2.strip() != pw:
                QMessageBox.warning(self, "口令不一致", "两次输入的口令不一致，未导出备份。")
                return
        path, _ = QFileDialog.getSaveFileName(
            self, "备份收据私钥", f"receipt-key-{fingerprint(signer=key)}.pem", "PEM (*.pem)"
        )
        if not path:
            return
        try:
            export_key(Path(path), key, pw or None)
        except Exception as e:  # noqa: BLE001
            QMessageBox.critical(self, "备份失败", str(e))
            return
        QMessageBox.information(
            self, "已备份", f"收据私钥已导出：\n{path}\n\n指纹：{fingerprint(signer=key)}"
        )

    def _restore_receipt_key(self) -> None:
        from app.core.receipt import export_key, fingerprint, key_path, load_key

        src, _ = QFileDialog.getOpenFileName(self, "恢复收据私钥", "", "PEM (*.pem)")
        if not src:
            return
        pw, ok = QInputDialog.getText(
            self, "恢复口令", "备份口令（未加密则留空）：", QLineEdit.EchoMode.Password
        )
        if not ok:
            return
        try:
            key = load_key(Path(src), pw or None)
        except Exception as e:  # noqa: BLE001
            QMessageBox.critical(self, "恢复失败", f"{src}\n\n{e}")
            return
        try:
            # 统一写回本机可用的未加密 PEM；否则后续 load_key() 没有口令会失败
            export_key(key_path(), key, None)
        except (OSError, ImportError) as e:
            QMessageBox.critical(
                self,
                "恢复失败",
                f"无法写入本机收据私钥位置（{type(e).__name__}: {e}）。\n"
                "请检查用户数据目录是否可写/磁盘是否已满后重试。",
            )
            return
        QMessageBox.information(
            self, "已恢复", f"收据私钥已恢复。\n指纹：{fingerprint(signer=key)}"
        )

    def _verify_receipt(self) -> None:
        from app.core.receipt import (
            VERIFY_MISSING,
            fingerprint,
            load_key,
            reason_text,
            verification_mode,
            verify_files,
            verify_package,
            verify_receipt_detailed,
        )

        path, _ = QFileDialog.getOpenFileName(self, "验证收据", "", "收据 (*.json)")
        if not path:
            return
        try:
            data = json.loads(Path(path).read_text(encoding="utf-8"))
        except Exception as e:  # noqa: BLE001
            QMessageBox.critical(self, "无法读取收据", f"{path}\n\n{e}")
            return

        local_key = None
        local_fp = ""
        try:
            local_key = load_key()
            local_fp = fingerprint(signer=local_key)
        except Exception:  # noqa: BLE001 - 加密/损坏/丢失都退化为手输指纹
            local_key = None
            local_fp = ""
        entered, ok_input = QInputDialog.getText(
            self,
            "核对签发人指纹",
            f"本机收据密钥指纹：{local_fp or '（无）'}\n"
            "请输入收据签发人的 16 位指纹（留空=使用本机指纹；\n"
            "换机/他人签发的收据请填对方指纹）：",
        )
        if not ok_input:
            return
        expected = entered.strip() or local_fp
        mode = verification_mode(expected, local_fp)
        if mode == VERIFY_MISSING:
            QMessageBox.critical(
                self,
                "缺少可信指纹",
                "没有本机收据私钥，也没有输入签发人指纹，无法验证。\n请向签发人索取指纹后重试。",
            )
            return
        # 关键：只有"教师确认的就是本机签发人"时才把本机私钥传给核心。
        # 旧实现无条件传本机私钥，于是只要本机签过一次收据，就永远无法验证
        # 别的机器（或重装前）签发的收据——必报 wrong_key（A-P2-5）。
        signer = local_key if mode == "local" else None
        ok, reason = verify_receipt_detailed(data, signer=signer, expected_fingerprint=expected)
        if not ok:
            QMessageBox.critical(
                self,
                "验签失败",
                f"{reason_text(reason)}\n\n（原因代码：{reason}）",
            )
            return
        issues = verify_files(data, base_dir=Path(path).parent, strict=True)
        if issues and any("文件不存在" in x for x in issues):
            d = QFileDialog.getExistingDirectory(self, "选择答题卡所在目录", str(Path(path).parent))
            if d:
                issues = verify_files(data, base_dir=Path(d), strict=True)
        if issues:
            QMessageBox.warning(self, "文件已变化", "\n".join(issues[:10]))
            return
        pkg_issue = ""
        if data.get("package") and data.get("package_sha256"):
            pkg_issue = verify_package(data, Path(str(data["package"])))
        if pkg_issue:
            QMessageBox.warning(self, "考试包不一致", pkg_issue)
            return
        self._audit(
            "receipt_verified",
            path=path,
            count=len(data.get("sheets", [])),
            fingerprint=data.get("key_fingerprint", ""),
        )
        mode_note = "（跨机验证：使用收据内嵌公钥 + 你输入的签发人指纹）" if mode != "local" else ""
        QMessageBox.information(
            self,
            "验证通过",
            f"签名有效，{len(data.get('sheets', []))} 份答题卡哈希一致。\n"
            f"密钥指纹：{data.get('key_fingerprint', '—')}{mode_note}",
        )

    def _show_attendance(self) -> None:
        from app.ui.attendance_dialog import AttendanceDialog

        records = []
        for path in self.files:
            r = self.results.get(str(path)) or {}
            records.append(
                {
                    "file": path.name,
                    "ok": bool(r.get("ok")),
                    "binding": r.get("binding"),
                    "sheet": r.get("sheet"),
                    "message": r.get("message", ""),
                }
            )
        dlg = AttendanceDialog(self, self.state.sessions, records, self.state.classes)
        dlg.exec()

    # ---------------------------------------------------------------- 导出

    def _export_csv(self) -> None:
        rows = []
        bank = self._bank_by_qid()
        skipped = 0
        for path in self.files:
            name = path.name
            result = self.results.get(str(path)) or {}
            sheet = result.get("sheet") or {}
            if not result.get("ok"):
                skipped += 1
                continue
            submitted, bad_time = submitted_text(sheet.get("submitted_unix"))
            if bad_time:
                submitted = ""
            chosen = sheet.get("chosen_code_languages") or {}
            sid = int(sheet.get("session_id") or 0)
            for idx, qid in enumerate(sheet.get("qids") or []):
                answers = sheet.get("answers") or []
                value = answers[idx] if idx < len(answers) else None
                rows.append(
                    {
                        "文件": name,
                        "学号": sheet.get("student_id", ""),
                        "场次": sheet.get("session_id", ""),
                        "题号": idx + 1,
                        "题目ID": qid,
                        "作答": "" if value is None else value,
                        "是否作答": "否" if value is None else "是",
                        "学生自报语言": _language_note(
                            chosen.get(str(qid), ""),
                            self._question(bank, sid, qid),
                        ),
                        "交卷时间": submitted,
                    }
                )
        if not rows:
            QMessageBox.information(self, "提示", "没有可导出的通过项。")
            return
        path, _ = QFileDialog.getSaveFileName(self, "导出 CSV", "答题卡明细.csv", "CSV (*.csv)")
        if not path:
            return
        # utf-8-sig：Excel 直接双击打开不会乱码；原子写 + 公式注入转义。
        try:
            _write_csv_atomic(
                Path(path),
                list(rows[0].keys()),
                [[row[k] for k in rows[0]] for row in rows],
            )
        except Exception as e:  # noqa: BLE001 - Qt 槽异常会变成全局"程序遇到错误"
            QMessageBox.critical(
                self,
                "导出失败",
                f"写入 {path} 失败（{type(e).__name__}: {e}）。\n\n"
                "常见原因：文件正被 Excel 打开、目录只读/已被移除、磁盘已满。\n"
                "请关闭占用该文件的程序或换一个目录后重试。",
            )
            return
        tail = f"\n另有 {skipped} 张校验失败/未校验的卡未导出。" if skipped else ""
        QMessageBox.information(self, "完成", f"已导出 {len(rows)} 行到\n{path}{tail}")

    # ---------------------------------------------------------------- 判分

    def _policy(self) -> Policy:
        enabled = frozenset(k for k, cb in self.chk_types.items() if cb.isChecked())
        return Policy(
            enabled=enabled,
            ignore_case=self.chk_case.isChecked(),
            ignore_space=self.chk_space.isChecked(),
            blank_partial=self.chk_partial.isChecked(),
        )

    def _bank_by_qid(self) -> dict:
        """构建 `(session_id, qid) -> Question` 映射（不再用全局 qid 字典）。

        为什么必须按场次：不同场次可以各用一份题库，两份外部题库都可能从
        `CH-001` 重新编号（`bank_import` 示例就是这种风格）。旧实现把全部题库
        摊成 `qid -> Question`、后者覆盖前者，于是场次 1 的卡会按场次 2 的
        标准答案判分——**分数静默错误且没有告警**（A-P1-1）。

        同一场次内跨库重复 qid 是非法配置（`ProjectState.validate()` 会拦），
        这里取先出现的题库，不让映射抛异常打断判分流程。
        """
        out: dict = {}
        if not self.state.sessions:
            # 工程里没有任何场次定义（例如判分页被单独打开/测试夹具）：
            # 没有"场次→题库"可解析，退化为旧的全库扁平映射。
            for bank in self.state.banks.values():
                for q in bank.questions:
                    out[q.id] = q
            return out
        for s in self.state.sessions:
            seen: dict[str, str] = {}
            refs = [e.file for e in s.exams] + [sec.file for sec in s.sections]
            for ref in refs:
                key = match_bank_exam_id(ref, self.state.banks)
                if key is None:
                    continue
                bank = self.state.banks[key]
                for q in bank.questions:
                    prev = seen.get(q.id)
                    if prev is not None and prev != key:
                        continue
                    seen.setdefault(q.id, key)
                    out.setdefault((int(s.session_id), q.id), q)
        return out

    def _question(self, bank: dict, session_id: int, qid) -> object | None:
        """按 `(场次, qid)` 查题；**只有工程里完全没有场次时**才回退扁平 qid。

        为什么必须加这个统一入口：`_bank_by_qid()` 在"没有任何场次定义"时会退化
        成扁平 `qid -> Question`（例如判分页单独打开/换机后只打开收卷页），
        而 `grade_sheet()` 自带扁平回退、`_preflight`/`_export_csv` 以前只查
        `(sid, qid)` ——同一份退化映射，判分能跑、预检却把所有题号报成"找不到"
        （A-P3-4）。三处必须用同一个查询口径。

        为什么不能无条件回退：有场次时扁平回退会把场次 1 的卡按场次 2 的标准
        答案判分（A-P1-1）——退化只允许发生在"根本没有场次可解析"时。
        """
        q = bank.get((session_id, str(qid)))
        if q is None and not self.state.sessions:
            q = bank.get(str(qid))
        return q

    def _verified_sheets(self) -> list[dict]:
        sheets = []
        for path in self.files:
            result = self.results.get(str(path)) or {}
            if result.get("ok"):
                sheets.append(result.get("sheet") or {})
        return sheets

    @staticmethod
    def _answer_missing(q) -> bool:
        """题库里"没有可用标准答案"的题（含 {"kind":"blanks","answer":[]}）。

        问答题是人工判分，answer 为空是正常状态，不能算"缺答案"。
        """
        if q.qtype in ("essay", "code"):
            return False
        if q.answer in (None, {}, []):
            return True
        if isinstance(q.answer, dict):
            ans = q.answer.get("answer")
            return ans in (None, "", [], {})
        return False

    def _precheck(self) -> None:
        """判分前先把"数据不全"的情况列出来，避免判到一半才发现。"""
        sheets = self._verified_sheets()
        if not sheets:
            QMessageBox.information(self, "提示", "请先完成校验。")
            return
        bank = self._bank_by_qid()
        if not bank:
            QMessageBox.warning(self, "题库为空", "当前工程没有题库，无法判分。请先打开原工程。")
            return

        missing_qids: set[str] = set()
        missing_answer: set[str] = set()
        unsubmitted = 0
        unbound = 0  # builder 对"绑定失败"返回 ok=false + binding=false，不能要求 ok
        unknown_sessions = 0
        known_sessions = {s.session_id for s in self.state.sessions}
        for path in self.files:
            res = self.results.get(str(path)) or {}
            if res.get("binding") is False:
                unbound += 1
        for sheet in sheets:
            if not sheet.get("submitted"):
                unsubmitted += 1
            sid = int(sheet.get("session_id") or 0)
            if self.state.sessions and sid not in known_sessions:
                unknown_sessions += 1
                continue
            for qid in sheet.get("qids") or []:
                q = self._question(bank, sid, qid)
                if q is None:
                    missing_qids.add(str(qid))
                elif self._answer_missing(q):
                    missing_answer.add(str(qid))

        questions = {id(q): q for q in bank.values()}
        manual_count = sum(1 for q in questions.values() if q.qtype in ("essay", "code"))
        lines = [
            f"答题卡：{len(sheets)} 张",
            f"题库题目：{len(questions)} 道（按场次解析）",
        ]
        if manual_count:
            lines.append(
                f"ℹ 问答题/代码简答题：{manual_count} 道（不自动判分，生成成绩后双击得分人工打分）"
            )
        if unsubmitted:
            lines.append(f"⚠ 未交卷：{unsubmitted} 张（仍可判分，汇总里会标出）")
        if unbound:
            lines.append(
                f"⚠ 与所选包不匹配：{unbound} 张"
                "（binding=false，可能来自旧题库/别的包，判分结果需人工复核）"
            )
        if unknown_sessions:
            lines.append(
                f"✗ 场次不在当前工程里的答题卡：{unknown_sessions} 张"
                "（可能换错了工程，这些卡的题目会判为未知）"
            )
        if missing_qids:
            lines.append(f"✗ 本场次题库里找不到的题号：{len(missing_qids)} 个（换错工程了？）")
        if missing_answer:
            lines.append(f"⚠ 没有标准答案的题：{len(missing_answer)} 道（会标成未知）")
        if not missing_qids and not missing_answer and not unknown_sessions:
            lines.append("✓ 数据齐全，可以判分")
        QMessageBox.information(self, "判分预检", "\n".join(lines))

    def _grade(self) -> None:
        sheets = self._verified_sheets()
        if not sheets:
            QMessageBox.information(self, "提示", "请先完成校验。")
            return
        bank = self._bank_by_qid()
        if not bank:
            QMessageBox.warning(self, "题库为空", "当前工程没有题库，无法判分。请先打开原工程。")
            return

        policy = self._policy()
        self.grade_rows = []
        for sheet in sheets:
            # grade_sheet 支持 (session_id, qid) 键；同一场次同 qid 不会被别的场次覆盖。
            self.grade_rows.extend(grade_sheet(bank, sheet, policy))

        self._fill_grade_table()
        self.btn_grade_csv.setEnabled(bool(self.grade_rows))
        self.grade_summary.setText(self._summary_text(policy))

    def _fill_grade_table(self) -> None:
        self.grade_table.blockSignals(True)
        self.grade_table.setRowCount(0)
        for r in self.grade_rows:
            row = self.grade_table.rowCount()
            self.grade_table.insertRow(row)
            values = [
                str(r.student_id),
                str(r.session_id),
                str(r.seq),
                TYPE_LABELS.get(r.qtype, r.qtype or "-"),
                self._status_text(r),
                r.student,
                r.expected,
                ""
                if r.status in ("unjudged", "unknown") and r.manual_score is None
                else str(r.final_score),
                str(r.max_score),
                (
                    ""
                    if r.manual_score is None
                    else f"人工 {r.manual_score}"
                    if r.status in ("unjudged", "unknown")
                    else f"{r.score} → {r.manual_score}"
                ),
            ]
            for col, text in enumerate(values):
                item = QTableWidgetItem(text)
                if col == 7:
                    item.setFlags(item.flags() | Qt.ItemFlag.ItemIsEditable)
                    item.setToolTip("双击可改分（0 ~ 满分）")
                else:
                    item.setFlags(item.flags() & ~Qt.ItemFlag.ItemIsEditable)
                self.grade_table.setItem(row, col, item)
        self.grade_table.blockSignals(False)

    def _audit(self, event: str, **fields) -> None:
        fn = getattr(self.window(), "audit", None)
        if fn is not None:
            fn(event, **fields)

    def _on_score_edited(self, item: QTableWidgetItem) -> None:
        if item.column() != 7:
            return
        row = item.row()
        if row >= len(self.grade_rows):
            return
        result = self.grade_rows[row]
        raw = item.text().strip()
        if raw == "":
            # 清空 = 撤销人工评分（未判题回到"待人工判分"）
            old = result.manual_score
            result.manual_score = None
            result.adjusted_at = ""
            self._audit(
                "manual_score",
                student=result.student_id,
                session=result.session_id,
                qid=result.qid,
                old=old,
                new=None,
            )
            self.grade_table.blockSignals(True)
            item.setText("")
            self.grade_table.blockSignals(False)
            self._refresh_score_row(row)
            self.grade_summary.setText(self._summary_text(self._policy()))
            return
        try:
            value = int(raw)
        except ValueError:
            # 非法输入：恢复原显示，绝不把 "abc" 当成 0 分
            self.grade_table.blockSignals(True)
            item.setText(
                ""
                if result.status in ("unjudged", "unknown") and result.manual_score is None
                else str(result.final_score)
            )
            self.grade_table.blockSignals(False)
            QToolTip.showText(QCursor.pos(), "请输入 0–满分之间的整数")
            return
        value = max(0, min(value, result.max_score))
        if result.status in ("unjudged", "unknown"):
            # 未判题没有"自动分"可言：0 分也是老师明确给的，必须记下来
            result.manual_score = value
        else:
            result.manual_score = value if value != result.score else None
        result.adjusted_at = (
            datetime.now().strftime("%Y-%m-%d %H:%M:%S") if result.manual_score is not None else ""
        )
        self.grade_table.blockSignals(True)
        item.setText(
            ""
            if result.status in ("unjudged", "unknown") and result.manual_score is None
            else str(result.final_score)
        )
        adjust = self.grade_table.item(row, 9)
        if adjust is not None:
            if result.manual_score is None:
                label = ""
            elif result.status in ("unjudged", "unknown"):
                label = f"人工 {result.manual_score}"  # 未判题没有"原分"
            else:
                label = f"{result.score} → {result.manual_score}"
            adjust.setText(label)
        self.grade_table.blockSignals(False)
        self.grade_summary.setText(self._summary_text(self._policy()))

    def _refresh_score_row(self, row: int) -> None:
        r = self.grade_rows[row]
        self.grade_table.blockSignals(True)
        status = self.grade_table.item(row, 4)
        if status is not None:
            status.setText(self._status_text(r))
        adjust = self.grade_table.item(row, 9)
        if adjust is not None:
            if r.manual_score is None:
                label = ""
            elif r.status in ("unjudged", "unknown"):
                label = f"人工 {r.manual_score}"
            else:
                label = f"{r.score} → {r.manual_score}"
            adjust.setText(label)
        self.grade_table.blockSignals(False)

    @staticmethod
    def _status_text(r) -> str:
        if r.manual_score is not None and r.status in ("unjudged", "unknown"):
            return "人工判分"
        if r.status == "unjudged" and r.qtype in ("essay", "code"):
            return "待人工判分"
        return r.status

    def _summary_text(self, policy: Policy) -> str:
        if not self.grade_rows:
            return "尚未判分"
        s = summarize(self.grade_rows)
        unbound = 0
        for path in self.files:
            res = self.results.get(str(path)) or {}
            if res.get("binding") is False:
                unbound += 1
        tail = f"；⚠ {unbound} 张卡与所选包不匹配" if unbound else ""
        if s["unjudged"]:
            return (
                f"已判 {s['judged']} 题，得分 {s['score']} / {s['max_score']}；"
                f"未判 {s['unjudged']} 题（{s['unjudged_max']} 分待判，全卷 {s['all_max']} 分）"
                f"{tail}。口径：{policy.describe()}"
            )
        return (
            f"已判 {s['judged']} 题，得分 {s['score']} / {s['max_score']}{tail}。"
            f"口径：{policy.describe()}"
        )

    def _export_grading(self) -> None:
        if not self.grade_rows:
            QMessageBox.information(self, "提示", "请先生成成绩。")
            return
        out_dir = QFileDialog.getExistingDirectory(self, "选择导出目录")
        if not out_dir:
            return
        policy = self._policy()
        base = Path(out_dir)
        stamp = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
        # 文件名带时间戳：同一目录导出第二场时不会静默覆盖上一场
        tag = datetime.now().strftime("%Y%m%d-%H%M%S")

        judged = [r for r in self.grade_rows if is_graded(r)]
        unjudged = [r for r in self.grade_rows if not is_graded(r)]

        # 先收集、后一次性落盘：任何一步失败都不会在目标目录留下半套文件。
        bundle: list[tuple[str, list, list]] = []

        def write(name: str, header: list[str], rows: list[list]) -> None:
            # 原子写 + 公式注入转义：成绩表是教师直接双击用 Excel 打开的。
            bundle.append((name, header, rows))

        detail_header = [
            "学号",
            "场次",
            "题号",
            "题目ID",
            "题型",
            "状态",
            "学生作答",
            "标准答案",
            "得分",
            "满分",
            "人工调整",
            "调整时间",
        ]
        detail_rows = [
            [
                r.student_id,
                r.session_id,
                r.seq,
                r.qid,
                r.qtype,
                r.status,
                r.student,
                r.expected,
                r.final_score,
                r.max_score,
                (
                    ""
                    if r.manual_score is None
                    else f"人工 {r.manual_score}"
                    if r.status in ("unjudged", "unknown")
                    else f"{r.score} → {r.manual_score}"
                ),
                r.adjusted_at,
            ]
            for r in judged
        ]

        groups: dict[tuple[int, int], list] = {}
        for r in judged:
            groups.setdefault((r.student_id, r.session_id), []).append(r)
        summary_header = ["学号", "场次", "已判题数", "得分", "满分", "得分率"]
        summary_rows = []
        for (sid, sidx), rows in sorted(groups.items()):
            score = sum(x.final_score for x in rows)
            total = sum(x.max_score for x in rows)
            rate = f"{score / total:.1%}" if total else "-"
            summary_rows.append([sid, sidx, len(rows), score, total, rate])

        unjudged_header = [
            "学号",
            "场次",
            "题号",
            "题目ID",
            "题型",
            "学生作答",
            "满分",
            "状态",
            "题干摘要",
        ]
        unjudged_rows = [
            [
                r.student_id,
                r.session_id,
                r.seq,
                r.qid,
                r.qtype,
                r.student,
                r.max_score,
                self._status_text(r),
                r.stem[:80].replace("\n", " "),
            ]
            for r in unjudged
        ]

        all_rows = [row + ["已判"] for row in detail_rows]
        all_rows += [
            [
                r.student_id,
                r.session_id,
                r.seq,
                r.qid,
                r.qtype,
                r.status,
                r.student,
                r.expected,
                r.final_score,
                r.max_score,
                "",
                "未判",
            ]
            for r in unjudged
        ]

        names = {
            "detail": f"已判分-明细-{tag}.csv",
            "summary": f"已判分-汇总-{tag}.csv",
            "unjudged": f"未判分-{tag}.csv",
            "all": f"全量-{tag}.csv",
            "scores": f"考生成绩表-{tag}.csv",
        }
        write(names["detail"], detail_header, detail_rows)
        write(names["summary"], summary_header, summary_rows)
        write(names["unjudged"], unjudged_header, unjudged_rows)
        write(names["all"], detail_header + ["判分状态"], all_rows)

        # 考生成绩表：按学号排序、按题型分项（整卷口径）
        score_rows = score_table(self.grade_rows)
        types = [t for t in TYPE_ORDER if any(t in r.by_type for r in score_rows)]
        score_header = ["学号", "班级", "场次"]
        for t in types:
            score_header += [f"{TYPE_LABELS[t]}得分", f"{TYPE_LABELS[t]}满分"]
        score_header += [
            "总得分",
            "总满分",
            "得分率",
            "已判题数",
            "未判题数",
            "人工调整题数",
            "成绩状态",
        ]

        def classes_of(sid: int) -> str:
            return "、".join(c.name for c in self.state.classes if sid in c.students)

        score_data = []
        for r in score_rows:
            line: list = [r.student_id, classes_of(r.student_id), r.session_id]
            for t in types:
                ts = r.by_type.get(t)
                line += [ts.score if ts else 0, ts.max_score if ts else 0]
            rate = f"{r.total_score / r.total_max:.1%}" if r.total_max else "-"
            line += [
                r.total_score,
                r.total_max,
                rate,
                r.judged,
                r.unjudged,
                r.adjusted,
                "完整" if r.unjudged == 0 else "含未判",
            ]
            score_data.append(line)
        write(f"考生成绩表-{tag}.csv", score_header, score_data)

        note = (
            "保密考试系统 判分结果\n\n"
            f"生成时间：{stamp}\n"
            f"判分口径：{policy.describe()}\n"
            f"已判题：{len(detail_rows)} 行；未判题：{len(unjudged_rows)} 行\n\n"
            "文件：\n"
            f"  {names['detail']}\n  {names['summary']}\n  {names['unjudged']}\n"
            f"  {names['all']}\n  {names['scores']}\n"
            "\n考生成绩表：按学号排序；满分按整卷统计（含未判题），"
            '未判题不计分，状态列会标"含未判"。\n'
        )
        try:
            write_export_bundle(base, bundle, {"说明.txt": note.encode("utf-8-sig")})
        except Exception as e:  # noqa: BLE001 - Qt 槽异常会变成全局"程序遇到错误"
            QMessageBox.critical(
                self,
                "导出失败",
                f"写入导出目录失败（{type(e).__name__}: {e}）。\n\n"
                f"目录：{out_dir}\n"
                "本次导出没有写入任何文件（不会留下半套 CSV）。\n"
                "常见原因：目录只读/已被移除、磁盘已满、文件正被 Excel 占用。\n"
                "请关闭占用文件的程序或换一个目录后重试。",
            )
            return

        skipped = sum(1 for r in self.results.values() if not r.get("ok"))
        tail = f"\n另有 {skipped} 张校验失败/未校验的答题卡未参与判分。" if skipped else ""
        QMessageBox.information(
            self,
            "导出完成",
            f"已写入 5 个 CSV + 说明.txt 到：\n{out_dir}\n\n"
            f"已判分明细 {len(detail_rows)} 行；未判分 {len(unjudged_rows)} 行。{tail}",
        )
