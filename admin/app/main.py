"""管理端入口。

用法：
    uv run python -m app.main          # 源码运行
    ExamAdmin.exe                      # PyInstaller 打包后
"""

from __future__ import annotations

import json
import os
import sys
import traceback
from pathlib import Path

from PySide6.QtWidgets import QApplication, QMessageBox

from app.ui.application import configure_application
from app.ui.main_window import MainWindow

#: 崩溃日志轮转阈值与保留份数：长期运行时无限 append 会把磁盘写满，
#: 而且日志里有绝对路径/异常文本（可能含题库、学生路径）。
CRASH_LOG_MAX_BYTES = 1 << 20
CRASH_LOG_KEEP = 2


def log_dir() -> Path:
    """崩溃日志优先写入用户状态目录，不可写再回退。"""
    from app.core.paths import state_dir

    candidates = [state_dir(), Path(sys.executable).parent]
    for c in candidates:
        try:
            c.mkdir(parents=True, exist_ok=True)
            return c
        except OSError:
            continue
    return Path.cwd()


def rotate_crash_log(
    path: Path,
    max_bytes: int = CRASH_LOG_MAX_BYTES,
    keep: int = CRASH_LOG_KEEP,
) -> None:
    """崩溃日志超过阈值时轮转（admin-crash.log → .1 → .2，最老的丢弃）。"""
    try:
        if not path.is_file() or path.stat().st_size <= max_bytes:
            return
    except OSError:
        return
    for i in range(keep - 1, 0, -1):
        src = path.with_name(f"{path.name}.{i}")
        dst = path.with_name(f"{path.name}.{i + 1}")
        try:
            if src.is_file():
                os.replace(src, dst)
        except OSError:
            continue
    try:
        os.replace(path, path.with_name(f"{path.name}.1"))
    except OSError:
        pass


def append_crash_log(path: Path, text: str) -> None:
    """追加崩溃栈并尽量按 0600 创建（日志可能含题库/学生路径）。"""
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    except OSError:
        with path.open("a", encoding="utf-8") as f:
            f.write(text + "\n")
        return
    with os.fdopen(fd, "a", encoding="utf-8") as f:
        f.write(text + "\n")


def print_error(message: str) -> None:
    """向 stderr 输出 UTF-8 中文；stderr 被重定向时 Windows 默认 locale 会乱码。

    AGENTS §7.5：跨进程边界必须显式编码。脚本被 `subprocess` 捕获时，
    Python 会用 locale 编码（中文 Windows 为 GBK）写 stderr，而调用方按
    UTF-8 解码 → 排障信息变乱码。命令行工具的错误文案必须固定 UTF-8。
    """
    data = (message.rstrip("\n") + "\n").encode("utf-8")
    try:
        sys.stderr.buffer.write(data)
        sys.stderr.flush()
    except (AttributeError, OSError):
        print(message, file=sys.stderr)


def install_excepthook() -> None:
    """把未捕获异常变成**看得见**的提示 + 日志文件。

    背景：Qt 的槽函数里抛异常会被事件循环吞掉，窗口上毫无反应。
    教师看到的是"点了没反应"，完全无从排查。
    装上这个钩子后，任何漏网的异常都会弹窗并把栈写进 crash.log。
    """

    def hook(exc_type, exc, tb) -> None:  # noqa: ANN001
        text = "".join(traceback.format_exception(exc_type, exc, tb))
        path = log_dir() / "admin-crash.log"
        rotate_crash_log(path)
        try:
            append_crash_log(path, text)
        except OSError:
            path = None
        try:
            box = QMessageBox()
            box.setIcon(QMessageBox.Icon.Critical)
            box.setWindowTitle("程序遇到错误")
            box.setText(f"{exc_type.__name__}: {exc}")
            box.setInformativeText(
                f"详细信息已写入\n{path}\n\n可以把这句话发给技术支持。"
                if path
                else "详细信息无法写入磁盘。"
            )
            box.setDetailedText(text[-2000:])
            box.exec()
        except Exception:  # noqa: BLE001 - 弹窗失败也不能再抛
            pass
        sys.__excepthook__(exc_type, exc, tb)

    sys.excepthook = hook


def selftest() -> int:
    """验证依赖与资源，不创建窗口或写入用户数据目录。

    打包（PyInstaller）后由 build_exe.py 调用，用来确认产物真的能跑——
    缺少依赖（如 pydantic）时 PyInstaller 不会报错，但打出来的 exe
    一启动就 ModuleNotFoundError。这一步把它变成构建期失败。
    """
    try:
        import argon2  # noqa: F401
        import pydantic  # noqa: F401
        from PySide6.QtWidgets import QApplication  # noqa: F401

        from app.branding import branding
        from app.core import secure
        from app.core.default_banks import (
            new_demo_project,
        )
        from app.core.models import Manifest  # noqa: F401
        from app.core.state import ProjectState  # noqa: F401
        from app.ui.main_window import MainWindow  # noqa: F401

        # 自检仍须发现漏带或损坏的示例，但不需要创建供工程保存路径引用的快照。
        project = new_demo_project(persist=False)
        if (
            len(project.banks) != 3
            or sum(len(bank.questions) for bank in project.banks.values()) != 14
        ):
            raise RuntimeError("内置示例题库应为 3 库 14 题")
        blob = secure.seal(secure.MAGIC_KEY, "selftest-pass", b"x" * 32)
        if secure.unseal(secure.MAGIC_KEY, "selftest-pass", blob) != b"x" * 32:
            raise RuntimeError("secure.seal/unseal 自检失败")
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        ed = Ed25519PrivateKey.generate()
        ed.public_key().verify(ed.sign(b"selftest"), b"selftest")

        # 收据模块是动态导入的，必须显式跑一次，防止打包漏模块
        import tempfile
        from pathlib import Path

        from app.core.receipt import build_receipt, verify_receipt

        with tempfile.TemporaryDirectory() as d:
            fake = Path(d) / "a.eea"
            fake.write_bytes(b"selftest")
            rec = build_receipt([(fake, {"student_id": 1, "session_id": 1})], signer=ed)
            if not verify_receipt(rec):
                raise RuntimeError("receipt 自检失败")

        # 品牌信息必须真的打进包：漏了 branding.json 时程序照常启动，
        # 只是欢迎弹窗的"致谢"会空着——这种静默降级必须在这里拦下。
        b = branding()
        if not b.repo_url or len(b.credits) < 3:
            raise RuntimeError(
                f"branding.json 未正确打包（仓库={b.repo_url!r}, 致谢 {len(b.credits)} 项）"
            )
    except Exception:  # noqa: BLE001 - 打印完整栈以便打包时定位
        import traceback

        traceback.print_exc()
        return 1
    return 0


def main() -> int:
    if "--selftest" in sys.argv:
        return selftest()
    if "--install-desktop" in sys.argv:
        from app.core.desktop import install_desktop_entry

        try:
            print(f"桌面启动器已创建：{install_desktop_entry()}")
        except (OSError, ValueError) as exc:
            print(f"创建启动器失败：{exc}", file=sys.stderr)
            return 1
        return 0
    if "--dump-ui" in sys.argv:
        # 诊断用：把主窗口与工具栏渲染成 PNG，并打印水印控件状态。
        # 打包后无法从外部检查 Qt 控件，只能让程序自己报告。
        #
        # 缺目录参数时旧实现直接 IndexError traceback；AGENTS §4 指定该命令
        # 用于打包版验收，必须给出可行动报错（P3-11）。
        from PySide6.QtWidgets import QToolBar

        idx = sys.argv.index("--dump-ui")
        if idx + 1 >= len(sys.argv) or sys.argv[idx + 1].startswith("-"):
            print_error("--dump-ui 需要一个输出目录，例如：ExamAdmin.exe --dump-ui <目录>")
            return 2
        app = QApplication(sys.argv)
        bundled_fonts = configure_application(app)
        win = MainWindow()
        win.show()
        for _ in range(10):
            app.processEvents()
        out = Path(sys.argv[idx + 1])
        try:
            out.mkdir(parents=True, exist_ok=True)  # 目录不存在时 write_text 会抛异常
        except OSError as e:
            print_error(f"无法创建输出目录 {out}：{e}")
            return 2
        win.grab().save(str(out / "window.png"))
        bar = win.findChild(QToolBar)
        if bar is not None:
            bar.grab().save(str(out / "toolbar.png"))
        lbl = getattr(win, "watermark_label", None)
        info = {
            "window": [win.width(), win.height()],
            "qt_style": app.style().objectName(),
            "qt_platform": app.platformName(),
            "font_family": app.font().family(),
            "bundled_fonts": bundled_fonts,
            "font_point_size": app.font().pointSizeF(),
            "device_pixel_ratio": win.devicePixelRatioF(),
            "tabs": [win.tabs.tabText(index) for index in range(win.tabs.count())],
            "build": {
                "stub": win.build_tab.edit_stub.text(),
                "output": win.build_tab.edit_out.text(),
            },
            "toolbar": [bar.width(), bar.height()] if bar else None,
            "label_text": lbl.text() if lbl else None,
            "label_geom": [lbl.x(), lbl.y(), lbl.width(), lbl.height()] if lbl else None,
            "label_visible": lbl.isVisible() if lbl else None,
            "style": lbl.styleSheet() if lbl else None,
            "banks": [
                {
                    "exam_id": win.banks_tab.table.item(row, 0).text(),
                    "source": win.state.bank_paths.get(win.banks_tab.table.item(row, 0).text(), ""),
                    "title": win.banks_tab.table.item(row, 1).text(),
                    "questions": int(win.banks_tab.table.item(row, 2).text()),
                    "pick": int(win.banks_tab.table.item(row, 3).text()),
                }
                for row in range(win.banks_tab.table.rowCount())
            ],
            "status": win.statusBar().currentMessage(),
        }
        (out / "info.json").write_text(
            json.dumps(info, ensure_ascii=False, indent=2), encoding="utf-8"
        )
        print(json.dumps(info, ensure_ascii=False))
        return 0
    if "--version" in sys.argv:
        # 供构建自检读取，确认 VERSION 真的被打进包里
        from app.version import app_version

        print(app_version())
        return 0
    app = QApplication(sys.argv)
    configure_application(app)
    install_excepthook()
    win = MainWindow()  # 正常启动：自带示例题库的新工程（上次工程由工具栏按钮打开）
    win.show()
    # 欢迎弹窗：放在主窗口显示之后，避免"弹窗背后一片空白"。
    # 之前这行因为注释被格式化而漏掉，导致教师端根本没弹窗。
    from app.ui.welcome import show_welcome_if_needed

    show_welcome_if_needed(win)
    return app.exec()


if __name__ == "__main__":
    raise SystemExit(main())
