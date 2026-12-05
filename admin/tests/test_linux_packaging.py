"""发布脚本必须打包原生 Linux 产物，并保留模板及执行权限。"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]


@pytest.mark.skipif(sys.platform != "linux", reason="原生 Linux 发布包")
def test_linux_release_zip_contains_native_tools(tmp_path: Path) -> None:
    root = tmp_path / "repo"

    def put(name: str, data: bytes = b"fixture") -> Path:
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return path

    # 发布脚本会 source lib.sh、并调用同目录的卫生检查（stub 模板不得内嵌/已打包）：
    # 夹具必须把这三个脚本一起复制，否则在「只有脚本、没有整仓」的临时目录里会
    # 报 `scripts/lib.sh: No such file or directory`（CI python job 实踩）。
    zip_script = put("scripts/make-release-zip.sh")
    shutil.copy2(ROOT / "scripts" / "make-release-zip.sh", zip_script)
    hygiene_script = put("scripts/check-release-hygiene.sh")
    shutil.copy2(ROOT / "scripts" / "check-release-hygiene.sh", hygiene_script)
    lib_script = put("scripts/lib.sh")
    shutil.copy2(ROOT / "scripts" / "lib.sh", lib_script)

    def put_exe(name: str, extra: str = "") -> Path:
        # make-release-zip 会执行三个原生 exe 的 --version；夹具必须是可执行脚本。
        content = f"#!/bin/sh\n{extra}\nprintf 'fixture test\\n'\n".encode()
        path = put(f"dist/ExamAdmin/{name}", content)
        path.chmod(0o755)
        return path

    put_exe("ExamAdmin")
    put_exe("_internal/exam-builder")
    put_exe("_internal/exam-server")
    # 模板必须是本项目 client 的 PLAIN 构建，否则卫生闸门会拒绝。
    put_exe("stub-template", "# EXAMKEY:PLAIN")
    # 已随包复制的模板不能被旧 target 产物覆盖。
    put("target/release/exam-client", b"outdated template")
    for name in ("教师使用手册.md", "风险接受记录.md"):
        put(f"docs/{name}", "# 测试文档\n".encode())
    put("tools/bank_qc/README.md", b"# Test tools\n")
    # ZIP 自检要求工具随包发布（make-release-zip 的 required 列表）。
    put("tools/bank_qc/verify_bank.py", b"# test\n")
    for name in ("math", "english"):
        put(f"banks/demo/{name}.json", json.dumps({"questions": []}).encode())

    result = subprocess.run(
        ["bash", str(zip_script), "test"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=60,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    # make-release-zip 从 v1.13.4 起统一把版本号归一化为带 v 的文件名（P3-9）。
    archive = root / "dist" / "ExamAdmin-vtest-linux.zip"
    assert archive.is_file()
    with zipfile.ZipFile(archive) as bundle:
        base = "ExamAdmin-vtest/ExamAdmin/"
        for name in ("ExamAdmin", "exam-builder", "exam-server", "stub-template"):
            item = bundle.getinfo(base + name)
            assert (item.external_attr >> 16) & 0o111, f"{name} 缺少执行权限"
        assert b"EXAMKEY:PLAIN" in bundle.read(base + "stub-template")
        assert not any(name.endswith(".exe") for name in bundle.namelist())
