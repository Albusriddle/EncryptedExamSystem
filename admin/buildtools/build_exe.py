"""把管理端打成单文件 exe（PyInstaller）。

## 为什么要自己写脚本而不用命令行

1. `exam-builder.exe` 必须作为**资源**嵌进去，否则教师还得单独拿到它；
2. 打包前要校验 exam-builder 存在且能跑，否则打出来的 exe 一用就报错；
3. 产出后要自检：启动一次，确认 --version 正常。

用法：
    uv run python buildtools/build_exe.py
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

# Windows 控制台默认 GBK，打印 ✓/中文会抛 UnicodeEncodeError。
# 强制 UTF-8 输出，让这个脚本在任何本地化环境下都能跑。
try:
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")
except (AttributeError, OSError):
    pass

ROOT = Path(__file__).resolve().parents[2]  # 仓库根
ADMIN = ROOT / "admin"
EXE = ".exe" if os.name == "nt" else ""
DIST = ROOT / "dist"


def find_artifacts(name: str, root: Path | None = None) -> list[Path]:
    """在 target 下按优先级列出所有 cargo 产物（可能为空）。

    cargo 产物位置取决于是否指定了 `--target`：
      - `cargo build --release`              → target/release/
      - `cargo build --release --target XYZ` → target/XYZ/release/

    GitHub Actions 的 release 工作流用的是后者。若只认前者，
    CI 发布会因"找不到 exam-builder"直接失败。这里按优先级搜索。
    """
    base = root if root is not None else ROOT
    candidates = [
        base / "target" / "release" / name,  # 本机默认构建
        base / "target" / "x86_64-pc-windows-msvc" / "release" / name,
    ]
    for d in sorted((base / "target").glob("*/release")):
        candidates.append(d / name)
    # 多个位置都有产物时把**最新**的排到最前：本机常常同时留着 target/release 与
    # target/<triple>/release，固定取前者可能拿到很久以前的旧 stub，
    # 打出来的发布包里学生端就是旧版本。
    #
    # 但同一批构建产物的 mtime 只差几毫秒，这种情况下仍按"本地优先"，
    # 只有别的布局明显更新（>1 秒）才排到最前——既避免拿到旧产物，
    # 又不改变"本机默认构建优先"的既有语义。
    found = [c for c in candidates if c.is_file()]
    if not found:
        return []
    local = found[0]
    newest = max(found, key=lambda p: p.stat().st_mtime)
    if newest != local and newest.stat().st_mtime - local.stat().st_mtime > 1.0:
        found.remove(newest)
        found.insert(0, newest)
    return found


def find_artifact(name: str, root: Path | None = None) -> Path | None:
    """优先级最高的那个产物（找不到返回 None）。"""
    found = find_artifacts(name, root)
    return found[0] if found else None


BUILDER = find_artifact(f"exam-builder{EXE}")
SERVER = find_artifact(f"exam-server{EXE}")


def _version_matches(output: str, want: str) -> bool:
    """`--version` 输出形如 `exam-builder 1.4.8`；取最后一个空白 token 比对。

    为什么要求**完全相等**而不是 `want in output`：`1.4.8` 是 `1.4.80` 的子串，
    用包含关系会把版本更旧的二进制判成匹配；而这里要防的恰恰是「嵌进发布包的
    builder 是旧提交构建的」——水印显示新版本、实际行为是旧的，排障时最难查。

    比较前归一化两件不影响版本身份的东西：`v` 前缀与 `+build` 构建元数据
    （semver 允许 `v1.4.8+build.7`；若把这类写法判成不匹配，CI 会莫名其妙变红）。
    """
    text = (output or "").strip()
    if not text:
        return False
    token = text.split()[-1].removeprefix("v").split("+", 1)[0]
    return token == want.removeprefix("v").split("+", 1)[0]


def _require_artifact_version(label: str, exe: Path, want: str) -> bool:
    """跑一次 `--version` 并核对版本；任何异常/无输出都算失败。"""
    try:
        proc = subprocess.run(
            [str(exe), "--version"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=20,
        )
    except (OSError, subprocess.SubprocessError) as e:
        print(f"✗ {label} 无法运行：{e}")
        return False
    out = (proc.stdout or "").strip()
    if not _version_matches(out, want):
        shown = out.split()[-1] if out else "(无版本输出)"
        print(f"✗ {label} 版本 {shown} ≠ 仓库 VERSION {want}，先 cargo build --release")
        return False
    print(f"✓ {label} 版本匹配：{want}")
    return True


def check_client_template(client: Path | None) -> str | None:
    """学生端模板缺失时的错误文案；None 表示可以继续。

    抽成函数是为了能单测：`main()` 里找不到 exam-client 以前是**静默跳过**，
    结果发布包里没有 `stub-template.exe`，直到 `make-release-zip.sh` 才失败——
    那时报错位置离原因很远。
    """
    if client is None or not client.is_file():
        return "✗ 找不到 exam-client（学生端模板），请先 cargo build --release -p client"
    return None


def pick_client_template(want: str) -> Path | None:
    """挑一个**版本匹配**的学生端模板；都不匹配返回 None。

    builder/server 早已做版本比对（`pick_artifact_with_version`），学生端模板
    以前只查"存在"：`target` 里留着旧 client 时会被静默打进发布包——学生端
    行为与版本号对不上，排障时最难查（历史审阅 P3-9）。
    """
    candidates = find_artifacts(f"exam-client{EXE}")
    if not candidates:
        print(check_client_template(None))
        return None
    for exe in candidates:
        if _require_artifact_version("exam-client", exe, want):
            return exe
    print(f"✗ exam-client（学生端模板）没有版本匹配的候选（期望 {want}）：")
    for exe in candidates:
        print(f"    {exe}")
    return None


def check_stub_template(builder_exe: Path, client: Path) -> str | None:
    """发布前校验学生端模板是"未内嵌 K_manifest 的 PLAIN stub"；返回错误文案。

    为什么需要（S-P2-2）：`verify-embed.sh` 会用 `EXAM_KEYFILE` 临时构建一个
    **内嵌真实/随机 K_manifest** 的 `target/release/exam-client`；中途 Ctrl-C 或
    失败会留下这个被污染的产物，而 `build_exe.py` 只按 mtime 挑最新产物 →
    把内嵌密钥的 client 当发布模板复制进 `dist/ExamAdmin/stub-template.exe`。
    结果是发布包里的模板本身带密钥，学生端行为/安全口径全错。

    退出码契约由 `exam-builder check-stub` 提供：
    0=PLAIN 可发布；2=内嵌 K_manifest / 本身已是打包文件（拒绝）；
    3=无法确认（陌生 exe / 旧版 / AppImage）；1=读取或参数错误。
    build_exe 的 client 来自本仓库 target，要求 **0** 才继续。
    """
    try:
        proc = subprocess.run(
            [str(builder_exe), "check-stub", "--stub", str(client)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=60,
        )
    except (OSError, subprocess.SubprocessError) as e:
        return f"✗ 无法运行 stub 校验（{builder_exe}）：{e}"
    if proc.returncode == 0:
        print("✓ 学生端模板校验通过（PLAIN，未内嵌 K_manifest）")
        return None
    detail = ((proc.stdout or "") + (proc.stderr or "")).strip()
    hint = ""
    lower = detail.lower()
    if "unrecognized subcommand" in lower or "unexpected argument" in lower:
        # clap 对不认识的子命令返回 2；旧版 builder 在 CI/本机缓存里很常见，
        # 必须提示重建，而不是误判成"内嵌了 K_manifest"。
        hint = "\n  当前 exam-builder 不认识 check-stub：请先 cargo build --release -p builder。"
    elif proc.returncode == 3:
        hint = "\n  状态无法确认：可能不是本仓库构建产物（AppImage/陌生 exe）。"
    elif proc.returncode == 1:
        hint = (
            "\n  若这是旧版 exam-builder（不认识 check-stub），"
            "请先 cargo build --release -p builder。"
        )
    return (
        "✗ 学生端模板状态异常，不能作为发布模板：\n"
        f"{detail}{hint}\n"
        "  常见原因：①把上一场打包出来的成品学生端当成了 stub；"
        "②verify-embed 中途残留的 client 内嵌了 K_manifest。\n"
        "  修法：cargo build --release -p client（不要设置 EXAM_KEYFILE）后重试。"
    )


def pick_artifact_with_version(name: str, label: str, want: str) -> Path | None:
    """按优先级挑一个**版本匹配**的产物；都不匹配返回 None。

    为什么要遍历而不是只看第一个：`find_artifacts` 会同时看到 `target/release` 与
    `target/<triple>/release`；`rust-cache` 恢复的旧产物 mtime 可能更新，于是排在前面的
    是旧的。以前这种「选错产物」会被静默打进包里，现在至少会换个候选再试，
    两个都不对才失败——既守住版本正确，又不在缓存布局变化时误红 CI。
    """
    candidates = find_artifacts(name)
    if not candidates:
        print(f"✗ 找不到 {name}（先 cargo build --release）")
        return None
    for exe in candidates:
        if _require_artifact_version(label, exe, want):
            return exe
    print(f"✗ {label} 没有版本匹配的候选（期望 {want}）：")
    for exe in candidates:
        print(f"    {exe}")
    return None


def copy_legal_files(dest: Path, root: Path | None = None) -> list[str]:
    """把许可证与第三方声明复制进发布目录。

    合规要求：
    - Apache-2.0 §4(a)：再分发必须附许可副本；
    - PySide6/Qt 是 LGPL-3.0：必须附 LGPL/GPL 全文与第三方声明。

    **缺任何一个都必须失败**：早期版本是"有就拷、没有就跳过"，结果
    LICENSE 被误删时构建照常成功、日志照常打勾，发布包静默少一份许可。
    """
    base = root or ROOT
    required = [
        (base / "LICENSE", "LICENSE"),
        (base / "THIRD-PARTY-NOTICES.md", "THIRD-PARTY-NOTICES.md"),
    ]
    missing = [str(src) for src, _ in required if not src.is_file()]
    lic_dir = base / "licenses"
    # TLS 后端 ring 的 ISC 与 AppImage/runtime/字体许可都必须随包附带，不能互相覆盖。
    for name in (
        "LGPL-3.0.txt",
        "GPL-3.0.txt",
        "ISC.txt",
        "OFL-1.1-Noto.txt",
        "AppImage-runtime.txt",
        "LGPL-2.1.txt",
        "AppImage-musl.txt",
        "AppImage-squashfuse.txt",
        "AppImage-zstd.txt",
        "AppImage-zlib.txt",
    ):
        if not (lic_dir / name).is_file():
            missing.append(str(lic_dir / name))
    if missing:
        raise FileNotFoundError("缺少许可证文件：" + "、".join(missing))

    copied: list[str] = []
    for src, name in required:
        shutil.copy2(src, dest / name)
        copied.append(name)
    shutil.copytree(lic_dir, dest / "licenses", dirs_exist_ok=True)
    copied.append("licenses/")
    return copied


def main() -> int:
    # 先把三样前置条件查完再跑 PyInstaller：它在 Windows 上要几分钟，
    # 而「版本不对 / 缺学生端模板」在第一步就能确定，没必要白等。
    version_file = ROOT / "VERSION"
    if not version_file.is_file():
        print("✗ 找不到 VERSION 文件")
        return 1
    want = version_file.read_text(encoding="utf-8").strip()
    if not want:
        print("✗ VERSION 文件为空")
        return 1

    # 确认两个内嵌二进制都能跑、且版本与仓库 VERSION 一致，避免把旧二进制打进去；
    # 多个候选时逐个试，缓存布局变化不会误红。
    builder = pick_artifact_with_version(f"exam-builder{EXE}", "exam-builder", want)
    if builder is None:
        print("  请先运行：cargo build --release -p builder")
        print("  （已搜索 target/release 与 target/*/release）")
        return 1
    server = pick_artifact_with_version(f"exam-server{EXE}", "exam-server", want)
    if server is None:
        print("  请先运行：cargo build --release -p server")
        return 1
    client = pick_client_template(want)
    if client is None:
        print("  请先运行：cargo build --release -p client")
        return 1
    # S-P2-2：复制进发布目录**之前**确认它是未内嵌 K_manifest 的 PLAIN stub。
    # 放在 PyInstaller 之前：否则要白跑几分钟打包，且污染点离原因很远。
    stub_problem = check_stub_template(builder, client)
    if stub_problem:
        print(stub_problem)
        return 1

    DIST.mkdir(exist_ok=True)
    sep = ";" if os.name == "nt" else ":"
    resources = ["--add-data", f"{ROOT / 'assets' / 'ees.svg'}{sep}assets"]
    if sys.platform == "linux":
        # 直接执行本脚本时 sys.path[0] 是 buildtools，而不是 admin。
        sys.path.insert(0, str(ADMIN))
        from buildtools.linux_resources import font_sources

        for font in font_sources():
            resources.extend(["--add-data", f"{font}{sep}fonts"])
    cmd = [
        sys.executable,
        "-m",
        "PyInstaller",
        "--noconfirm",
        "--clean",
        # 用 --onedir 而非 --onefile：
        # ① onefile 每次启动都要把内容解压到 Windows 的 TEMP，
        #    在 TEMP 指向非原生路径（如 MSYS 的 /tmp）时会直接失败：
        #    "Could not create temporary directory!"；
        # ② onedir 启动更快，也更少被杀毒软件误报。
        "--onedir",
        "--windowed",  # 不弹控制台
        "--name",
        "ExamAdmin",
        "--distpath",
        str(DIST),
        "--workpath",
        str(ROOT / "build" / "pyinstaller"),
        "--specpath",
        str(ROOT / "build" / "pyinstaller"),
        # 把 builder 作为数据文件带进去，运行时从 sys._MEIPASS 取
        "--add-binary",
        f"{builder}{sep}.",
        "--add-binary",
        f"{server}{sep}.",
        # 版本号文件：两端水印都读它，必须打进包里，
        # 否则冻结后 app_version() 只能返回 0.0.0。
        "--add-data",
        f"{ROOT / 'VERSION'}{sep}.",
        # 品牌信息：欢迎弹窗的仓库地址/许可证/致谢都从这里读
        "--add-data",
        f"{ROOT / 'branding.json'}{sep}.",
        # 默认题库必须与源码启动一致；不能只依赖仓库外的示例文件夹。
        "--add-data",
        f"{ROOT / 'banks' / 'demo'}{sep}banks/demo",
        # 加密依赖是**动态导入**的（ProjectState.save 里 from app.core import secure），
        # PyInstaller 静态分析看不到 argon2；v0.12.2 因此出现"打包版备份/加密全失败"。
        "--collect-all",
        "argon2",
        "--collect-all",
        "cryptography",
        "--hidden-import",
        "_argon2_cffi_bindings",
        "--hidden-import",
        "app.core.receipt",
        # 让 PyInstaller 能找到 app 包
        "--paths",
        str(ADMIN),
        *resources,
        str(ADMIN / "app" / "main.py"),
    ]
    print("运行 PyInstaller…")
    r = subprocess.run(cmd, cwd=str(ADMIN))
    if r.returncode != 0:
        print("✗ PyInstaller 失败")
        return r.returncode

    # onedir 模式下主程序在 dist/ExamAdmin/ 里，不是 dist 根
    out = DIST / "ExamAdmin" / f"ExamAdmin{EXE}"
    if not out.exists():
        print(f"✗ 未生成 {out}")
        return 1
    size = out.stat().st_size
    print(f"✓ 已生成 {out}（{size / 1024 / 1024:.1f} MB）")

    # 构建后自检：跑一次 --selftest，确认打的包里依赖齐全。
    # 没有这一步的话，"PyInstaller 成功但 exe 一启动就崩"要等到
    # 用户下载后才发现（本轮 CI 真实踩到：漏装 pydantic）。
    try:
        chk = subprocess.run(
            [str(out), "--selftest"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=120,
        )
    except (OSError, subprocess.SubprocessError) as e:
        print(f"✗ 自检无法运行：{e}")
        return 1
    if chk.returncode != 0:
        print("✗ 自检失败：打出来的程序无法启动，缺少依赖？")
        print((chk.stdout or "")[-800:])
        print((chk.stderr or "")[-800:])
        return 1
    print("✓ 自检通过（--selftest 成功）")

    # 版本号必须能从包里读到，否则水印会显示 0.0.0
    got = ""
    try:
        vp = subprocess.run(
            [str(out), "--version"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=60,
        )
        got = (vp.stdout or "").strip()
    except (OSError, subprocess.SubprocessError):
        pass
    if want and want not in got:
        print(f"✗ 版本号未打进包：期望 {want}，实际 {got or '(空)'}")
        return 1
    print(f"✓ 版本号已打包：{got}")

    # 学生端模板与手册放进同一目录：教师只需拷贝这一个文件夹
    # （模板在前置检查里已确认存在且版本可用，这里直接复制）
    rel = out.parent
    shutil.copy2(client, rel / f"stub-template{EXE}")
    print(f"✓ 已附带学生端模板 {rel.name}/stub-template{EXE}")

    try:
        copied = copy_legal_files(rel)
    except FileNotFoundError as e:
        print(f"✗ {e}")
        return 1
    print(f"✓ 已附带许可证文件：{', '.join(copied)}")

    tutorial = ROOT / "docs" / "图片使用教程.md"
    if tutorial.exists():
        shutil.copy2(tutorial, rel / "图片使用教程.md")
        print("✓ 已附带图片使用教程.md")

    # 图片示例题库统一由 make-release-zip.sh 放到发布包根的 示例题库/，
    # 这里不再复制，避免同一个文件在包里出现两份。

    manual = ROOT / "docs" / "教师使用手册.md"
    if manual.exists():
        shutil.copy2(manual, rel / "使用说明.md")
        print("✓ 已附带使用说明.md")

    total = sum(f.stat().st_size for f in rel.rglob("*") if f.is_file())
    print(f"\n发布目录 {rel}（合计 {total / 1024 / 1024:.1f} MB）：")
    for p in sorted(rel.iterdir()):
        kind = "目录" if p.is_dir() else "文件"
        size = (
            sum(f.stat().st_size for f in p.rglob("*") if f.is_file())
            if p.is_dir()
            else p.stat().st_size
        )
        print(f"  [{kind}] {p.name}  {size / 1024 / 1024:.1f} MB")
    print(f"\n教师分发方式：整个 {rel.name} 文件夹压缩后拷给学生/自己留用。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
