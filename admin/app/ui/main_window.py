"""主窗口：四个 Tab + 工具栏 + 状态栏。

## 分层

`ui/` 只做"收集输入 → 交给 core 校验 → 显示结果"。所有业务规则都在
`core/models.py` 与 `core/state.py`，本目录不重复实现任何校验。

## 数据流

```
用户操作 → Tab 修改 ProjectState →  emits changed → 主窗口刷新状态栏
                                            ↓
                                  打包 Tab 读取同一份 state
```
"""

from __future__ import annotations

import hashlib
import json
from datetime import datetime
from pathlib import Path

from PySide6.QtCore import QTimer, QUrl
from PySide6.QtGui import QAction
from PySide6.QtWidgets import (
    QFileDialog,
    QInputDialog,
    QLabel,
    QLineEdit,
    QMainWindow,
    QMessageBox,
    QSizePolicy,
    QTabWidget,
    QWidget,
)

from app.branding import branding
from app.core.audit import AuditLog, has_anchor, verify_chain
from app.core.bank_import import BankImportError
from app.core.default_banks import new_demo_project
from app.core.models import Manifest
from app.core.state import ProjectLocked, ProjectState
from app.ui.app_settings import (
    LAST_PROJECT,
    PROJECT_DIR,
    PROJECT_ENCRYPT,
    active_projects_dir,
    project_dir_display,
    projects_dir,
    settings,
    settings_path,
)
from app.ui.confirm import confirm_danger
from app.ui.tab_answers import AnswersTab
from app.ui.tab_banks import BanksTab
from app.ui.tab_build import BuildTab
from app.ui.tab_sessions import SessionsTab
from app.ui.tab_students import StudentsTab
from app.ui.widgets import NoWheelTabBar
from app.version import app_version, watermark


class MainWindow(QMainWindow):
    def __init__(self) -> None:
        super().__init__()
        self.state, note = self._new_project_defaults()
        self.project_path: Path | None = None
        #: 是否有未保存的改动。没有它的话，只要导入过题库/建过场次，
        #: 每次新建或打开工程都会问"未保存的修改会丢失"——哪怕刚保存过。
        #: 教师被问烦了就会无脑点"是"，真正该拦的时候反而拦不住。
        self._dirty = False
        self._config_bad = False
        self.project_passphrase: str | None = None

        self.setWindowTitle(self._window_title())
        self.resize(1080, 760)

        self._build_toolbar()
        self._build_tabs()
        self._build_statusbar()
        self._refresh_status()
        self.statusBar().showMessage(note + self._last_project_hint(), 20000)

    @staticmethod
    def _new_project_defaults() -> tuple[ProjectState, str]:
        try:
            state = new_demo_project()
        except (BankImportError, OSError, ValueError) as exc:
            # 资源缺失不能让管理端打不开；保留手动导入的入口并说明补救方法。
            return ProjectState(), f"默认示例题库加载失败：{exc}；请重新安装或使用「导入题库」。"
        return state, f"新工程：已加载 {len(state.banks)} 个示例题库（仅供演示，正式考试请替换）"

    # ---------------------------------------------------------------- 构建

    def _build_toolbar(self) -> None:
        bar = self.addToolBar("主")
        bar.setMovable(False)

        act_new = QAction("新建工程", self)
        act_new.triggered.connect(self.new_project)
        bar.addAction(act_new)

        self.act_last = QAction("打开上次工程", self)
        self.act_last.triggered.connect(self.open_last_project)
        bar.addAction(self.act_last)

        act_open = QAction("打开工程…", self)
        act_open.triggered.connect(self.open_project)
        bar.addAction(act_open)

        act_save = QAction("保存工程…", self)
        act_save.triggered.connect(self.save_project)
        bar.addAction(act_save)

        act_restore = QAction("从备份恢复工程…", self)
        act_restore.setToolTip("打开同目录下的 .bak 备份（工程文件损坏/打不开时使用）")
        act_restore.triggered.connect(self.restore_from_backup)
        bar.addAction(act_restore)

        act_dir = QAction("打开工程目录", self)
        act_dir.setToolTip("自动保存的工程都在这里（含标准答案，勿分发）")
        act_dir.triggered.connect(self.open_projects_dir)
        bar.addAction(act_dir)

        bar.addSeparator()

        act_check = QAction("检查配置", self)
        act_check.setToolTip("一次性列出所有会阻止打包的问题")
        act_check.triggered.connect(self.check_config)
        bar.addAction(act_check)

        act_audit = QAction("审计日志…", self)
        act_audit.setToolTip("查看最近一份审计日志并校验哈希链")
        act_audit.triggered.connect(self.show_audit)
        bar.addAction(act_audit)

        # 水印：紧接在「检查配置」右侧。
        # 用可伸缩的 spacer 把后面的控件推到最右，窗口放大时水印仍在右边。
        spacer = QWidget()
        spacer.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Preferred)
        bar.addWidget(spacer)
        self.watermark_label = QLabel(watermark())
        self.watermark_label.setObjectName("watermark")
        # 直接用版本号，不要从水印字符串里切：
        # `watermark().split()[1]` 依赖 "ABBR vX.Y.Z Powered by N" 这个形状，
        # 品牌缩写一旦带空格就会 IndexError。
        self.watermark_label.setToolTip(f"{branding().display_name()} · 版本 {app_version()}")
        # 显式颜色：palette(mid) 在深色主题下几乎与背景同色，实测看不见。
        self.watermark_label.setStyleSheet("color: #9aa0a6; padding-right: 12px; font-size: 11px;")
        bar.addWidget(self.watermark_label)

        from app.core.desktop import appimage_path

        if appimage_path() is not None:
            # 显式操作才写入 ~/.local/share，不在首次启动时悄悄安装。
            menu = self.menuBar().addMenu("帮助")
            desktop_action = menu.addAction("创建桌面启动器…")
            desktop_action.triggered.connect(self.install_desktop_launcher)

    def install_desktop_launcher(self) -> None:
        from app.core.desktop import install_desktop_entry

        try:
            destination = install_desktop_entry()
        except (OSError, ValueError) as exc:
            QMessageBox.warning(self, "无法创建启动器", str(exc))
            return
        QMessageBox.information(
            self,
            "桌面启动器已创建",
            f"已添加到应用菜单：\n{destination}\n\n"
            "可以从应用菜单启动或固定到任务栏。移动 AppImage 后请重新创建启动器。",
        )

    def _build_tabs(self) -> None:
        self.tabs = QTabWidget()
        # 滚轮停在页签上不应切页（Qt 默认会切）
        self.tabs.setTabBar(NoWheelTabBar())
        self.banks_tab = BanksTab(self.state)
        self.students_tab = StudentsTab(self.state)
        self.sessions_tab = SessionsTab(self.state)
        self.build_tab = BuildTab(self.state)
        self.answers_tab = AnswersTab(self.state)

        # 任何 Tab 改了数据都刷新状态栏与其他 Tab 的联动视图
        for tab in (
            self.banks_tab,
            self.students_tab,
            self.sessions_tab,
            self.build_tab,
        ):
            tab.changed.connect(self._on_changed)

        self.tabs.addTab(self.banks_tab, "题库")
        self.tabs.addTab(self.students_tab, "学生")
        self.tabs.addTab(self.sessions_tab, "场次")
        self.tabs.addTab(self.build_tab, "打包")
        self.build_tab.built.connect(self._on_built)
        self.tabs.addTab(self.answers_tab, "收卷判分")

        self.setCentralWidget(self.tabs)

    def _build_statusbar(self) -> None:
        self.status_label = QLabel()
        self.statusBar().addPermanentWidget(self.status_label)
        self.statusBar().showMessage("就绪")

    # ---------------------------------------------------------------- 刷新

    def _on_changed(self) -> None:
        self._dirty = True
        self._refresh_status()
        # 题库/学生变了，场次 Tab 里的可选项也要跟着变
        self.sessions_tab.refresh_choices()
        self.build_tab.refresh_preview()

    def _refresh_status(self) -> None:
        self.status_label.setText(self.state.summary())
        self._update_window_title()
        if getattr(self, "build_tab", None) is not None:
            self.build_tab.set_current_project(self.project_path)
        if hasattr(self, "act_last"):
            self._refresh_last_action()
        self._schedule_config_check()

    def _update_window_title(self) -> None:
        title = self._window_title()
        if self.project_path:
            title += f" — {self.project_path.name}"
        if self._config_bad:
            title += "  ⚠ 配置有问题"
        self.setWindowTitle(title)

    def _schedule_config_check(self) -> None:
        if not hasattr(self, "_config_timer"):
            self._config_timer = QTimer(self)
            self._config_timer.setSingleShot(True)
            self._config_timer.timeout.connect(self._check_config_now)
        self._config_timer.start(300)

    def _check_config_now(self) -> None:
        bad = bool(self.state.validate())
        if bad != self._config_bad:
            self._config_bad = bad
            self._update_window_title()

    # ---------------------------------------------------------------- 动作

    def new_project(self) -> None:
        if not self._confirm_discard():
            return
        self.state, default_note = self._new_project_defaults()
        self.project_path = None
        self.project_passphrase = None
        self._dirty = False
        self._config_bad = False
        self.project_passphrase: str | None = None
        note = self._ensure_project_dir()
        self._reload_tabs()
        self.statusBar().showMessage(note or default_note, 20000)

    def _ensure_project_dir(self) -> str | None:
        """目录失效（U 盘拔出/共享盘离线）时回退到默认位置。"""
        d = project_dir_display()
        try:
            d.mkdir(parents=True, exist_ok=True)
            probe = d / ".ees-write-test"
            probe.write_text("", encoding="utf-8")
            probe.unlink()
        except OSError:
            settings().remove(PROJECT_DIR)
            return f"原工程目录不可用，已改用默认目录：{projects_dir()}"
        return None

    def open_project(self) -> None:
        path, _ = QFileDialog.getOpenFileName(
            self,
            "打开工程",
            str(project_dir_display()),
            "工程 (*.eesproj *.json *.bak);;全部文件 (*)",
        )
        if not path:
            return
        self._load_project(Path(path))

    def restore_from_backup(self) -> None:
        """从 `.bak` 备份打开工程（工程主文件损坏/打不开时的恢复入口）。"""
        start = project_dir_display()
        if self.project_path is not None:
            start = self.project_path.parent
        path, _ = QFileDialog.getOpenFileName(
            self,
            "从备份恢复工程",
            str(start),
            "工程备份 (*.bak);;全部文件 (*)",
        )
        if path:
            self._load_project(Path(path))

    def _offer_backup_restore(self, path: Path) -> bool:
        """主文件打不开时，如果同目录有 `.bak`，给教师一个一键恢复入口。

        返回是否成功从备份打开了工程（供 `_load_project` 的返回值使用）。
        """
        bak = path.with_name(path.name + ".bak")
        if not bak.is_file():
            return False
        if not confirm_danger(
            self,
            "从备份恢复？",
            f"找到上一份备份：\n{bak}\n\n"
            "是否现在打开这份备份？打开后会以备份内容为准，"
            "请另存为新文件（不会自动覆盖原工程）。",
        ):
            return False
        return self._load_project(bak, confirm_discard=False)

    def _save_project_state(self, path: Path, passphrase: str | None) -> bool:
        """保存工程；加密依赖缺失时由 ProjectState 统一降级明文。"""
        return self.state.save(path, passphrase)

    def save_project(self) -> None:
        start = project_dir_display() / (
            self.project_path.name if self.project_path else "project.eesproj"
        )
        path, selected = QFileDialog.getSaveFileName(
            self,
            "保存工程",
            str(start),
            "工程 (*.eesproj);;JSON (*.json)",
        )
        if not path:
            return
        if not Path(path).suffix:
            # 按老师选的过滤器补扩展名；默认（工程）补 .eesproj
            path += ".json" if "JSON" in (selected or "") else ".eesproj"
        out = self.build_tab.edit_out.text().strip() if getattr(self, "build_tab", None) else ""
        if out and _is_inside(Path(path).parent, Path(out).parent):
            ret = QMessageBox.question(
                self,
                "工程会随考试包分发",
                f"这个目录就是考试包的输出目录：\n{Path(out).parent}\n\n"
                "工程文件含标准答案，**不要随考试包发给学生**。\n仍要保存到这里吗？",
                QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
                QMessageBox.StandardButton.No,
            )
            if ret != QMessageBox.StandardButton.Yes:
                return
        want_encrypt = bool(
            getattr(getattr(self, "build_tab", None), "chk_encrypt", None)
            and self.build_tab.chk_encrypt.isChecked()
        )
        if want_encrypt and Path(path).suffix.lower() == ".json":
            # 加密后是二进制，不能伪装成 .json
            path = str(Path(path).with_suffix(".eesproj"))
        if want_encrypt and self.project_passphrase is None:
            pw = self._ask_passphrase("设置工程口令", confirm=True)
            if pw is None:
                return
            self.project_passphrase = pw
        if not want_encrypt:
            self.project_passphrase = None
        try:
            downgraded = self._save_project_state(Path(path), self.project_passphrase)
        except Exception as e:  # noqa: BLE001
            QMessageBox.critical(self, "保存失败", str(e))
            return
        self.project_path = Path(path)
        self._dirty = False
        self.audit("save_project", path=str(path), encrypted=bool(self.project_passphrase))
        st = settings()
        st.setValue(LAST_PROJECT, str(path))
        st.setValue(PROJECT_DIR, str(Path(path).parent))
        self._refresh_status()
        self.build_tab.set_project_dir(Path(path).parent)
        self.build_tab.set_current_project(Path(path))
        if downgraded:
            QMessageBox.warning(
                self,
                "已降级为明文保存",
                "本机缺少加密依赖（argon2），工程已按明文保存。\n请重新安装/更新管理端以恢复加密。",
            )
        self.statusBar().showMessage(f"已保存 {path}", 5000)

    # ---------------------------------------------------------------- 工程自动保存/打开

    def _audit_dir(self) -> Path:
        return self.project_path.parent if self.project_path else active_projects_dir()

    def audit(self, event: str, **fields) -> None:
        """审计失败绝不影响主流程（例如目录只读）。"""
        try:
            AuditLog(self._audit_dir()).append(event, **fields)
        except OSError:
            pass

    def _ask_passphrase(self, title: str, confirm: bool = False) -> str | None:
        while True:
            pw, ok = QInputDialog.getText(self, title, "口令：", QLineEdit.EchoMode.Password)
            if not ok:
                return None
            if not pw:
                QMessageBox.warning(self, title, "口令不能为空。")
                continue
            if confirm and len(pw) < 8:
                QMessageBox.warning(self, title, "口令至少 8 位。")
                continue
            if confirm:
                pw2, ok2 = QInputDialog.getText(
                    self, title, "再次输入口令：", QLineEdit.EchoMode.Password
                )
                if not ok2:
                    return None
                if pw != pw2:
                    QMessageBox.warning(self, title, "两次输入的口令不一致。")
                    continue
            return pw

    def _last_project_raw(self) -> Path | None:
        raw = settings().value(LAST_PROJECT, "", type=str)
        return Path(raw) if raw else None

    def _last_project_path(self) -> Path | None:
        p = self._last_project_raw()
        return p if p is not None and p.is_file() else None

    def _last_project_hint(self) -> str:
        p = self._last_project_path()
        return f"；上次工程：{p.name}（工具栏【打开上次工程】）" if p else ""

    def _refresh_last_action(self) -> None:
        raw = self._last_project_raw()
        p = self._last_project_path()
        self.act_last.setEnabled(p is not None)
        if p is not None:
            self.act_last.setToolTip(f"上次工程：{p}\n点击打开")
        elif raw is not None:
            self.act_last.setToolTip(f"上次工程文件已不存在：\n{raw}")
        else:
            self.act_last.setToolTip("还没有保存或打开过工程")

    def open_last_project(self) -> None:
        raw = self._last_project_raw()
        if raw is None:
            QMessageBox.information(self, "没有上次工程", "还没有保存或打开过工程。")
            self._refresh_last_action()
            return
        if not raw.is_file():
            QMessageBox.warning(
                self,
                "上次工程不存在",
                f"上次工程文件已不存在：\n{raw}\n\n可能被移动或删除。",
            )
            self._refresh_last_action()
            return
        self._load_project(raw)

    def _load_project(self, path: Path, *, confirm_discard: bool = True) -> bool:
        if confirm_discard and not self._confirm_discard():
            return False
        try:
            state = ProjectState.load(path)
        except ProjectLocked:
            for attempt in range(3):
                title = "工程已加密" if attempt == 0 else "口令错误，请重试"
                pw = self._ask_passphrase(title)
                if pw is None:
                    return False
                try:
                    state = ProjectState.load(path, pw)
                    break
                except ValueError as e:
                    if "口令错误" not in str(e):
                        # 解密成功但工程字段非法：不是口令错误，不能继续重试三次。
                        QMessageBox.critical(self, "工程内容错误", f"{path}\n\n{e}")
                        return self._offer_backup_restore(path)
                    if attempt == 2:
                        QMessageBox.critical(self, "打开失败", f"{path}\n\n{e}")
                        return self._offer_backup_restore(path)
                    QMessageBox.warning(self, "口令错误", "口令不正确，请重试（最多 3 次）。")
                except Exception as e:  # noqa: BLE001
                    if attempt == 2:
                        QMessageBox.critical(self, "打开失败", f"{path}\n\n{e}")
                        return self._offer_backup_restore(path)
                    QMessageBox.warning(self, "口令错误", "口令不正确，请重试（最多 3 次）。")
            self.project_passphrase = pw
            settings().setValue(PROJECT_ENCRYPT, True)
        except Exception as e:  # noqa: BLE001 - 展示给用户，不吞掉
            QMessageBox.critical(self, "打开失败", f"{path}\n\n{e}")
            return self._offer_backup_restore(path)
        else:
            self.project_passphrase = None
            settings().setValue(PROJECT_ENCRYPT, False)
        self.state = state
        self.project_path = path
        self.audit("open_project", path=str(path))
        self._dirty = False
        st = settings()
        st.setValue(LAST_PROJECT, str(path))
        st.setValue(PROJECT_DIR, str(path.parent))
        self._reload_tabs()
        self._refresh_status()
        missing = set(self.state.bank_paths) - set(self.state.banks)
        if missing:
            names = "、".join(sorted(missing))
            self.statusBar().showMessage(
                f"已打开 {path.name}，但 {len(missing)} 个题库源文件读不到（{names}）",
                20000,
            )
            self.setToolTip(f"缺失题库：{names}")
        else:
            self.statusBar().showMessage(f"已打开工程：{path}", 8000)
        if self.state.load_warnings:
            # 旧工程可能带 v1.13.4 之前产生的非法题库键：跳过它们而不是让整份工程
            # 打不开，但必须如实告诉老师"少了什么、怎么办"，不能静默丢数据。
            QMessageBox.warning(
                self,
                "工程已打开，但有部分内容被忽略",
                "\n\n".join(self.state.load_warnings),
            )
        return True

    def _on_built(self, out: str) -> None:
        """打包成功后自动保存工程，并把保存位置明确告诉老师。

        **绝不写在考试包输出目录**：那是要发给学生的目录，工程里有标准答案。
        保存目标 = 「工程保存位置」目录；当前工程若在同一目录就写回原文件，
        否则另存一份到该目录（旧文件保留）。
        """
        prod = Path(out)
        if getattr(self, "build_tab", None) is not None:
            self.build_tab.commit_project_dir()
        output_dir = prod.parent
        target_dir = active_projects_dir()
        blocked = False
        if _is_inside(target_dir, output_dir):
            # 绝不把含标准答案的工程写进要发给学生的目录（含子目录）
            fallback = projects_dir()
            if _is_inside(fallback, output_dir):
                fallback = settings_path().parent / "projects"
            target_dir = fallback
            blocked = True
        if self.project_path is not None and self.project_path.parent == target_dir:
            proj = self.project_path
            renamed = False
        else:
            if self.project_path is not None:
                name = self.project_path.name
                renamed = True
            else:
                payload = json.dumps(
                    {
                        "bank_paths": self.state.bank_paths,
                        "students": self.state.students,
                        "sessions": [x.model_dump() for x in self.state.sessions],
                    },
                    ensure_ascii=False,
                    sort_keys=True,
                )
                digest = hashlib.blake2s(payload.encode("utf-8"), digest_size=3).hexdigest()
                name = f"{prod.stem}-{digest}.eesproj"
                renamed = False
            proj = target_dir / name
            if renamed and proj.exists():
                for i in range(1, 1000):
                    cand = proj.with_name(f"{proj.stem}-{i}{proj.suffix}")
                    if not cand.exists():
                        proj = cand
                        break
                else:
                    stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
                    proj = proj.with_name(f"{proj.stem}-{stamp}{proj.suffix}")

        try:
            proj.parent.mkdir(parents=True, exist_ok=True)
        except OSError as e:
            self.build_tab.log_line(f"✗ 工程目录不可写：{proj.parent}（{e}）")
            QMessageBox.warning(self, "工程自动保存失败", f"目录不可写：{proj.parent}\n\n{e}")
            return

        stray = [x for x in prod.parent.glob("*.eesproj") if x.resolve() != proj.resolve()]
        if stray:
            names = "\n".join(f"· {x.name}" for x in sorted(stray)[:8])
            more = f"\n…（共 {len(stray)} 个）" if len(stray) > 8 else ""
            QMessageBox.warning(
                self,
                "考试包目录里有工程文件",
                f"考试包目录里有 {len(stray)} 个工程文件（含标准答案）：\n{names}{more}\n\n"
                "**不要随考试包发给学生**，请删除或移到工程保存位置。",
            )

        try:
            enc = getattr(self.build_tab, "chk_encrypt", None)
            want_encrypt = bool(enc is not None and enc.isChecked())
            if want_encrypt and self.project_passphrase is None:
                pw = self._ask_passphrase("设置工程口令", confirm=True)
                if pw is None:
                    self.build_tab.log_line("⚠ 未设置工程口令，本次没有保存工程")
                    return
                self.project_passphrase = pw
            if not want_encrypt:
                self.project_passphrase = None
            downgraded = self._save_project_state(
                proj, self.project_passphrase if want_encrypt else None
            )
        except Exception as e:  # noqa: BLE001 - 展示给用户
            self.build_tab.log_line(f"✗ 工程保存失败：{proj}（{e}）")
            QMessageBox.warning(self, "工程自动保存失败", f"{proj}\n\n{e}")
            return

        st = settings()
        st.setValue(LAST_PROJECT, str(proj))
        st.setValue(PROJECT_DIR, str(proj.parent))
        self.project_path = proj
        self._dirty = False
        self.audit("build_saved", path=str(proj), package=str(prod))
        self._refresh_status()
        self.build_tab.set_project_dir(proj.parent)
        self.build_tab.set_current_project(proj)

        note = "（已另存到新目录，旧文件保留）" if renamed else ""
        if downgraded:
            note += "（加密依赖缺失，已明文保存）"
        if blocked:
            note += "（已避开考试包输出目录）"
        self.build_tab.log_line(f"✔ 已保存到工程：{proj}{note}")
        self.statusBar().showMessage(f"工程已保存：{proj}", 10000)

        box = QMessageBox(self)
        box.setWindowTitle("工程已保存")
        box.setIcon(QMessageBox.Icon.Information)
        box.setText(f"工程已保存到：\n{proj}{note}")
        box.setInformativeText("⚠ 该文件含标准答案与判分材料，切勿随考试包分发。")
        open_btn = box.addButton("打开目录", QMessageBox.ButtonRole.ActionRole)
        box.addButton("确定", QMessageBox.ButtonRole.AcceptRole)
        box.exec()
        if box.clickedButton() is open_btn:
            from PySide6.QtGui import QDesktopServices

            QDesktopServices.openUrl(QUrl.fromLocalFile(str(proj.parent)))

    def show_audit(self) -> None:
        files = sorted(self._audit_dir().glob("audit-*.jsonl"))
        if not files:
            QMessageBox.information(self, "没有审计日志", "当前工程还没有审计记录。")
            return
        # 校验整个目录的哈希链（含跨月链接 + 审计锚点），而不是只看最近一份：
        # 只验最近一份发现不了"上个月的日志被整份删掉"，也发现不了最新一份被删。
        ok, problems = verify_chain(self._audit_dir())
        box = QMessageBox(self)
        box.setWindowTitle("审计日志")
        box.setIcon(QMessageBox.Icon.Information if ok else QMessageBox.Icon.Warning)
        box.setText(f"审计日志目录：\n{self._audit_dir()}\n\n共 {len(files)} 份")
        if ok:
            if has_anchor(self._audit_dir()):
                box.setInformativeText(
                    "哈希链校验：通过（含跨月链接与审计锚点；最新一份日志被删/清空也会被发现）"
                )
            else:
                # 旧版本日志没有锚点：不能承诺"最新一份被整份删除也能发现"——
                # 那是无外部锚点哈希链的固有限制，宁可如实提示也不要给假保证。
                box.setInformativeText(
                    "哈希链校验：通过（含跨月链接）\n\n"
                    "⚠ 本目录没有审计锚点（audit-anchor.json，旧版本日志）：中间月份被删能被发现，"
                    "但**最新一份日志被整份删除/清空无法仅靠本链发现**。"
                    "下次产生审计记录时会自动建立锚点。"
                )
        else:
            summary = "哈希链校验：**断链/被改过/有日志缺失**\n\n" + "\n".join(
                f"· {p}" for p in problems[:8]
            )
            box.setInformativeText(summary)
            if len(problems) > 8:
                box.setDetailedText("\n".join(problems))
        open_btn = box.addButton("打开目录", QMessageBox.ButtonRole.ActionRole)
        box.addButton("确定", QMessageBox.ButtonRole.AcceptRole)
        box.exec()
        if box.clickedButton() is open_btn:
            from PySide6.QtGui import QDesktopServices

            QDesktopServices.openUrl(QUrl.fromLocalFile(str(self._audit_dir())))

    def open_projects_dir(self) -> None:
        from PySide6.QtGui import QDesktopServices

        d = active_projects_dir()
        QDesktopServices.openUrl(QUrl.fromLocalFile(str(d)))

    def check_config(self) -> None:
        problems = self.state.validate()
        if not problems:
            QMessageBox.information(self, "检查通过", "配置完整，可以打包。")
            return
        # 问题可能很多（多场次 × 多题库）：直接把全部塞进 QMessageBox 会超屏且无法滚动。
        # 摘要显示前 8 条，完整清单放可滚动/可复制的详细文本里。
        box = QMessageBox(self)
        box.setWindowTitle("配置存在问题")
        box.setIcon(QMessageBox.Icon.Warning)
        box.setText(f"以下 {len(problems)} 个问题会阻止打包：")
        shown = "\n".join(f"· {p}" for p in problems[:8])
        if len(problems) > 8:
            shown += f"\n… 另有 {len(problems) - 8} 条，见「显示详细信息」"
        box.setInformativeText(shown)
        box.setDetailedText("\n".join(problems))
        box.exec()

    def _window_title(self) -> str:
        """窗口标题统一由 branding 生成——改名时不需要满仓库找字符串。"""
        return f"{branding().product} · 管理端"

    def _confirm_web_exam_running(self) -> bool:
        """网页考试服务仍在跑时，退出/切工程要二次确认。

        对话框是非模态的：老师完全可能把它缩到后面去，然后直接关主窗口或切工程。
        旧实现在 `_reload_tabs()` 里连 Tab 一起销毁 QProcess——服务静默中断，
        学生那边只是「突然打不开」，老师却以为一切正常。
        """
        build = getattr(self, "build_tab", None)
        dialog = build.running_web_exam() if build is not None else None
        if dialog is None:
            return True
        answer = QMessageBox.question(
            self,
            "网页考试服务正在运行",
            "网页考试服务仍在运行。继续操作会**停止服务**，学生将立即断连。\n\n继续吗？",
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
            QMessageBox.StandardButton.No,
        )
        return answer == QMessageBox.StandardButton.Yes

    def _confirm_discard(self) -> bool:
        if not self._confirm_web_exam_running():
            return False
        if not self._dirty:
            return True
        return confirm_danger(
            self,
            "确认放弃未保存的修改",
            "当前工程未保存的修改会丢失，继续吗？",
        )

    def _shutdown_tabs(self) -> None:
        for name in ("build_tab", "answers_tab"):
            tab = getattr(self, name, None)
            if tab is not None:
                tab.shutdown()

    def closeEvent(self, event) -> None:  # noqa: N802 - Qt 约定
        if not self._confirm_discard():
            event.ignore()
            return
        self._shutdown_tabs()
        event.accept()

    def _reload_tabs(self) -> None:
        """工程切换后重建全部 Tab。

        直接复用 `_build_tabs()`，而不是手写"删掉前 N 个再插入"——
        旧实现连写四次 `removeTab(0)`，隐含依赖"当前共 5 个 Tab"，
        以后加一个 Tab 就会错位，而且占位页会被漏掉。
        """
        self._shutdown_tabs()
        self._build_tabs()
        self._refresh_status()


def _is_inside(path: Path, root: Path) -> bool:
    """path 是否等于 root 或在 root 之下（用于判断"会不会随包发出去"）。"""
    try:
        return path.resolve().is_relative_to(root.resolve())
    except (OSError, ValueError):
        return False


def make_manifest(state: ProjectState) -> Manifest:
    """供打包 Tab 使用的入口（保留在此以便将来加签名等后处理）。"""
    return state.build_manifest()
