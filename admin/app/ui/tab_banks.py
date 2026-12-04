"""题库 Tab：导入/移除 JSON 题库，查看题量与抽题数。"""

from __future__ import annotations

from pathlib import Path

from PySide6.QtCore import Qt, Signal
from PySide6.QtGui import QGuiApplication
from PySide6.QtWidgets import (
    QFileDialog,
    QHBoxLayout,
    QHeaderView,
    QInputDialog,
    QMessageBox,
    QPushButton,
    QTableWidget,
    QTableWidgetItem,
    QVBoxLayout,
    QWidget,
)

from app.core.bank_import import load_paths
from app.core.images import image_size, sanitize_alt, to_data_uri
from app.core.state import ProjectState
from app.ui.confirm import confirm_danger
from app.ui.import_dialog import ImportConfirmDialog
from app.ui.widgets import fit_button_text


class BanksTab(QWidget):
    changed = Signal()

    def __init__(self, state: ProjectState) -> None:
        super().__init__()
        self.state = state
        self._build_ui()
        self.refresh()

    def _build_ui(self) -> None:
        lay = QVBoxLayout(self)

        bar = QHBoxLayout()
        self.btn_add = QPushButton("导入题库")
        self.btn_add.clicked.connect(self.import_banks)
        self.btn_remove = QPushButton("移除选中")
        self.btn_remove.clicked.connect(self.remove_selected)
        self.btn_image = QPushButton("插入图片")
        self.btn_image.setToolTip("选一张 PNG/JPEG，自动转成可粘进题干的 ![…](data:image/…) 片段")
        self.btn_image.clicked.connect(self.insert_image)
        bar.addWidget(self.btn_add)
        bar.addWidget(self.btn_remove)
        bar.addWidget(self.btn_image)
        for btn in (self.btn_add, self.btn_remove, self.btn_image):
            fit_button_text(btn)
        bar.addStretch(1)
        lay.addLayout(bar)

        self.table = QTableWidget(0, 4)
        self.table.setHorizontalHeaderLabels(["exam_id", "标题", "题量", "抽题数"])
        self.table.horizontalHeader().setSectionResizeMode(1, QHeaderView.ResizeMode.Stretch)
        self.table.setSelectionBehavior(QTableWidget.SelectionBehavior.SelectRows)
        self.table.setEditTriggers(QTableWidget.EditTrigger.NoEditTriggers)
        self.table.doubleClicked.connect(self.preview_selected)
        lay.addWidget(self.table)

    # ---------------------------------------------------------------- 动作

    def import_banks(self) -> None:
        """导入题库：支持本程序格式，也支持外部的 questions/answers 成对文件。"""
        paths, _ = QFileDialog.getOpenFileNames(
            self,
            "选择题库文件（可多选；外部题库请同时选中 .questions 与 .answers）",
            "",
            "JSON (*.json)",
        )
        if not paths:
            return

        try:
            loaded, errors, warns = load_paths([Path(p) for p in paths])
        except Exception as e:  # noqa: BLE001 - 兜底：畸形外部题库不能在槽里抛 traceback
            # 逐文件错误已由 load_paths 汇总；这里只兜住实现层漏网异常。
            QMessageBox.critical(
                self,
                "导入失败",
                f"读取题库时发生意外错误：\n{type(e).__name__}: {e}\n\n"
                "请检查文件是否为合法 JSON，或先用单个文件逐个导入定位问题。",
            )
            return

        # 导入前确认：允许改题库 ID 与显示名称（文件名往往是 choice/fill 这种通用词）
        if loaded:
            dlg = ImportConfirmDialog(loaded, self)
            if dlg.exec() != dlg.DialogCode.Accepted:
                return

        incoming = [x.bank for x in loaded]

        # 题干里的内嵌图片：打包前先把问题挑出来（尺寸/体积/坏数据）。
        # 图片多时逐张解码要几秒，用等待光标并处理一次事件，避免看起来像卡死。
        from app.core.images import check_bank_images

        QGuiApplication.setOverrideCursor(Qt.CursorShape.WaitCursor)
        try:
            QGuiApplication.processEvents()
            for item in loaded:
                for problem in check_bank_images(item.bank):
                    warns.append(f"{item.bank.title}（{item.bank.exam_id}）：{problem}")
        finally:
            QGuiApplication.restoreOverrideCursor()

        # 冲突确认：同一 exam_id 已存在时**不能静默覆盖**。
        conflicts = self.state.conflicting_bank_ids(incoming)
        overwrite = False
        if conflicts:
            shown = "\n".join(f"· {c}" for c in conflicts[:10])
            more = f"\n… 共 {len(conflicts)} 个" if len(conflicts) > 10 else ""
            overwrite = confirm_danger(
                self,
                "题库已存在",
                f"以下 exam_id 已存在（或本批内重复）：\n\n{shown}{more}\n\n"
                "继续会覆盖已有题库（场次正在引用的题库内容会被替换）。\n"
                "确定覆盖吗？",
            )

        before = set(self.state.banks)
        added, replaced, skipped = self.state.merge_banks(incoming, overwrite=overwrite)
        # 只为真正写入的题库更新路径；跳过的题库必须保留旧路径。
        accepted: dict[str, Path] = {}
        for item in loaded:
            eid = item.bank.exam_id
            if overwrite or (eid not in before and eid not in accepted):
                accepted[eid] = item.source
        for eid, source in accepted.items():
            if eid in self.state.banks:
                self.state.bank_paths[eid] = str(source.resolve())
        ok = added + replaced

        self.refresh()
        if ok or skipped:
            self.changed.emit()

        detail = f"新增 {added} 个"
        if replaced:
            detail += f"，覆盖 {replaced} 个"
        if skipped:
            detail += f"，跳过 {skipped} 个（已存在）"

        if errors:
            QMessageBox.warning(
                self,
                f"导入完成：成功 {ok} 个，失败 {len(errors)} 个",
                "\n\n".join(errors),
            )
        elif warns:
            # 有提示（例如外部题库缺 judge 判分材料）：仍算成功，但要说清楚
            QMessageBox.information(
                self,
                "导入完成（有提示）",
                detail + "。\n\n" + "\n".join(warns[:10]),
            )
        else:
            QMessageBox.information(self, "导入完成", detail + "。")

    def insert_image(self) -> None:
        """把一张图片转成题干片段并复制到剪贴板。

        教师没有题干编辑器（题库是 JSON 文件），所以这里不直接改文件，
        只生成 `![说明](data:image/png;base64,…)` 让教师粘到自己的题库里。
        """
        from app.core.images import MAX_BYTES, MAX_SIDE

        path, _ = QFileDialog.getOpenFileName(
            self, "选择图片（PNG/JPEG）", "", "图片 (*.png *.jpg *.jpeg)"
        )
        if not path:
            return
        try:
            data = Path(path).read_bytes()
        except OSError as e:
            QMessageBox.critical(self, "读取失败", str(e))
            return

        if len(data) > MAX_BYTES:
            QMessageBox.warning(
                self,
                "图片过大",
                f"这张图 {len(data) / 1024:.0f} KB，超过建议上限 {MAX_BYTES // 1000} KB。\n"
                "请先缩小到 1200px 宽以内（照片建议存成 JPEG）再试。",
            )
            return

        mime = "image/png" if path.lower().endswith(".png") else "image/jpeg"
        size = image_size(data, mime)
        if size is None:
            QMessageBox.critical(self, "无法识别", "这不是有效的 PNG/JPEG 文件。")
            return
        if size[0] > MAX_SIDE or size[1] > MAX_SIDE:
            QMessageBox.warning(
                self,
                "尺寸过大",
                f"这张图 {size[0]}×{size[1]}，超过建议上限 {MAX_SIDE}px。\n请先缩小再试。",
            )
            return

        alt, ok = QInputDialog.getText(self, "图片说明", "给这张图写一句说明（可留空）")
        alt = sanitize_alt(alt) if ok else ""
        snippet = f"![{alt}]({to_data_uri(data, mime)})"

        QGuiApplication.clipboard().setText(snippet)
        QMessageBox.information(
            self,
            "已复制到剪贴板",
            f"图片 {size[0]}×{size[1]}，{len(data) / 1024:.0f} KB。\n\n"
            "片段已复制，粘到题库 JSON 的 stem 字段里即可（必须独占一行）。",
        )

    def remove_selected(self) -> None:
        rows = sorted({i.row() for i in self.table.selectedIndexes()}, reverse=True)
        if not rows:
            QMessageBox.information(self, "提示", "请先选中要移除的题库。")
            return
        names = [self.table.item(r, 0).text() for r in rows]
        if not confirm_danger(
            self,
            "确认移除",
            "将移除以下题库，并从所有场次中摘除其引用：\n\n" + "\n".join(names),
        ):
            return
        for n in names:
            self.state.remove_bank(n)
        self.refresh()
        self.changed.emit()

    def preview_selected(self) -> None:
        rows = sorted({i.row() for i in self.table.selectedIndexes()})
        if not rows:
            return
        exam_id = self.table.item(rows[0], 0).text()
        bank = self.state.banks.get(exam_id)
        if bank is None:
            return
        lines = [f"{bank.title}（{exam_id}）共 {len(bank.questions)} 题", ""]
        for q in bank.questions[:10]:
            lines.extend(_format_stem(q.stem, prefix=f"[{q.qtype}] "))
            # 按正文形态展示：模板/代码题若只打 options，预览里看起来像空题
            if q.body.kind == "options":
                for opt in q.body.options:
                    # 选项也可能多行、带代码块：按块格式化（围栏显示成 | 代码行）
                    lines.extend(_format_stem(opt.text, prefix=f"    {opt.key}. "))
            elif q.body.kind == "template":
                lines.append(f"    （{q.body.blank_count} 处空白）")
                lines.extend(f"    | {ln}" for ln in (q.body.template or "").splitlines())
            elif q.body.kind == "code":
                lines.append(f"    （{q.body.blank_count} 处错误）")
                lines.extend(f"    {i + 1:>3}| {ln}" for i, ln in enumerate(q.body.code))
            else:
                for i, opt in enumerate(q.options):
                    lines.append(f"    {chr(ord('A') + i)}. {opt}")
            lines.extend(_format_samples(q))
            lines.append("")
        if len(bank.questions) > 10:
            lines.append(f"…还有 {len(bank.questions) - 10} 题")
        QMessageBox.information(self, "题库预览", "\n".join(lines))

    # ---------------------------------------------------------------- 刷新

    def refresh(self) -> None:
        self.table.setRowCount(0)
        for exam_id, bank in sorted(self.state.banks.items()):
            r = self.table.rowCount()
            self.table.insertRow(r)
            for c, val in enumerate(
                [exam_id, bank.title, str(len(bank.questions)), str(bank.pick)]
            ):
                item = QTableWidgetItem(val)
                if c == 2 or c == 3:
                    item.setTextAlignment(Qt.AlignmentFlag.AlignCenter)
                self.table.setItem(r, c, item)


def _format_samples(question) -> list[str]:
    """把题目级 samples 渲染成预览里的纯文本块（与桌面/网页学生端结构一致）。"""

    out: list[str] = []
    for idx, sample in enumerate(getattr(question, "samples", []) or [], 1):
        for label, text in (("输入", sample.input), ("输出", sample.output)):
            out.append(f"    示例 {idx} {label}：")
            body = (text or "").splitlines() or [""]
            out.extend(f"    | {line}" for line in body)
    return out


def _format_stem(stem: str, prefix: str = "") -> list[str]:
    """把题干按 Markdown 子集拆成便于阅读的纯文本预览。

    与学生端保持一致（见 docs/题库JSON规范.md）：
    - 围栏里的内容用 "| " 前缀显示成代码块；
    - 行内代码保留反引号（教师能看出这是代码）；
    - 加粗去掉 ** 标记；
    - 图片（data URI）显示成 [图片 说明]，绝不把几百 KB 的 base64 打进预览框。
    """
    import re

    # ![alt](data:image/...) → [图片 alt]
    stem = re.sub(r"!\[([^\]]*)\]\(data:image/[^)]*\)", r"[图片 \1]", stem)
    stem = stem.replace("**", "")

    out: list[str] = []
    in_code = False
    started = False
    for line in stem.replace("\r\n", "\n").replace("\r", "\n").split("\n"):
        if line.lstrip().startswith("```"):
            in_code = not in_code
            continue
        if in_code:
            out.append(f"    | {line}")
        elif not started:
            out.append(f"{prefix}{line}")
            started = True
        else:
            out.append(f"    {line}")
    return out or [prefix.rstrip()]
