"""答题卡收据：签名、验签、文件哈希校验。"""

from __future__ import annotations

from pathlib import Path

import pytest
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

from app.core.receipt import build_receipt, verify_files, verify_receipt


def test_receipt_roundtrip(tmp_path: Path) -> None:
    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"answer-sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt(
        [(sheet, {"student_id": 1, "session_id": 2, "submitted": True})],
        package="pkg.exe",
        signer=key,
    )
    assert verify_receipt(data, key)
    assert verify_files(data) == []


def test_receipt_detects_tamper(tmp_path: Path) -> None:
    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"answer-sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt([(sheet, {"student_id": 1, "session_id": 2})], signer=key)
    sheet.write_bytes(b"tampered")
    assert verify_files(data), "文件被改后必须报哈希不一致"
    assert not verify_receipt(data, Ed25519PrivateKey.generate()), "换钥匙验签必须失败"


def test_public_key_verification_without_private_key(tmp_path: Path) -> None:
    from app.core.receipt import verify_receipt_detailed

    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"answer-sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt([(sheet, {"student_id": 1, "session_id": 2})], signer=key)
    ok, reason = verify_receipt_detailed(data)  # 只用收据里的公钥
    assert ok and reason == "ok"


def test_receipt_reports_wrong_key_and_tamper(tmp_path: Path) -> None:
    from app.core.receipt import verify_receipt_detailed

    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"answer-sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt([(sheet, {"student_id": 1, "session_id": 2})], signer=key)
    ok, reason = verify_receipt_detailed(data, Ed25519PrivateKey.generate())
    assert not ok and reason == "wrong_key"
    data["sheets"][0]["student_id"] = 99
    ok, reason = verify_receipt_detailed(data)
    assert not ok and reason in {"bad_signature", "fingerprint_mismatch"}


def test_receipt_relative_base_dir(tmp_path: Path) -> None:
    from app.core.receipt import verify_files

    src = tmp_path / "src"
    src.mkdir()
    sheet = src / "a.eea"
    sheet.write_bytes(b"answer-sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt([(sheet, {"student_id": 1, "session_id": 2})], signer=key)
    moved = tmp_path / "archive"
    moved.mkdir()
    (moved / "a.eea").write_bytes(b"answer-sheet")
    assert verify_files(data, base_dir=moved) == []


def test_receipt_package_hash(tmp_path: Path) -> None:
    from app.core.receipt import verify_package

    pkg = tmp_path / "pkg.exe"
    pkg.write_bytes(b"package")
    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt(
        [(sheet, {"student_id": 1, "session_id": 2})], package=str(pkg), signer=key
    )
    assert verify_package(data, pkg) == ""
    pkg.write_bytes(b"other")
    assert "不一致" in verify_package(data, pkg)


def test_receipt_trust_anchor(tmp_path: Path) -> None:
    from app.core.receipt import fingerprint, verify_receipt_detailed

    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt([(sheet, {"student_id": 1, "session_id": 2})], signer=key)
    ok, reason = verify_receipt_detailed(data, expected_fingerprint="0000000000000000")
    assert not ok and reason == "untrusted_key"
    ok, reason = verify_receipt_detailed(data, expected_fingerprint=fingerprint(signer=key))
    assert ok and reason == "ok"


def test_package_missing_is_not_silent(tmp_path: Path) -> None:
    from app.core.receipt import verify_package

    data = {"package_sha256": "abc"}
    assert "不存在" in verify_package(data, tmp_path / "missing.exe")


def test_strict_files_reports_extra(tmp_path: Path) -> None:
    from app.core.receipt import verify_files

    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"a")
    key = Ed25519PrivateKey.generate()
    data = build_receipt([(sheet, {"student_id": 1, "session_id": 2})], signer=key)
    (tmp_path / "extra.eea").write_bytes(b"extra")
    issues = verify_files(data, base_dir=tmp_path, strict=True)
    assert any("未签名文件" in x for x in issues)


def test_receipt_rejects_non_eea(tmp_path: Path) -> None:
    import pytest

    bad = tmp_path / "x.txt"
    bad.write_text("x", encoding="utf-8")
    key = Ed25519PrivateKey.generate()
    with pytest.raises(ValueError):
        build_receipt([(bad, {"student_id": 1, "session_id": 2})], signer=key)


def test_encrypted_key_backup_roundtrip(tmp_path: Path) -> None:
    from app.core.receipt import export_key, fingerprint, load_key

    key = Ed25519PrivateKey.generate()
    out = tmp_path / "key.pem"
    export_key(out, key, "backup-pass")
    loaded = load_key(out, "backup-pass")
    assert fingerprint(signer=loaded) == fingerprint(signer=key)


def test_receipt_key_creation_is_atomic(tmp_path: Path, monkeypatch) -> None:
    """私钥写一半失败时不能留下半截文件（否则收据体系里多出一个坏密钥）。"""
    from app.core import receipt as receipt_mod
    from app.core import secure as secure_mod

    def boom(_fd: int) -> None:
        raise OSError(28, "No space left on device")

    target = tmp_path / "receipt-key.pem"
    # 只在「制造失败」这一段打补丁：后面还要验证正常路径能建出可用的密钥。
    with monkeypatch.context() as patch:
        patch.setattr(secure_mod.os, "fsync", boom)
        with pytest.raises(OSError):
            receipt_mod.load_or_create_key(target)
    assert not target.exists()
    assert not list(tmp_path.glob("*.tmp"))

    # 正常路径仍然可用，且能被读回
    signer = receipt_mod.load_or_create_key(target)
    loaded = receipt_mod.load_key(target)
    assert loaded.public_key().public_bytes_raw() == signer.public_key().public_bytes_raw()


def test_receipt_key_is_created_with_0600(tmp_path: Path) -> None:
    """私钥要在**创建时**就是 0600：先 0644 再 chmod 会留一个别人可读的窗口。"""
    import os

    from app.core import receipt as receipt_mod

    target = tmp_path / "receipt-key.pem"
    receipt_mod.load_or_create_key(target)
    assert not list(tmp_path.glob("*.tmp")), "创建私钥后不能残留临时文件"
    if os.name != "nt":  # Windows 的 chmod 只切只读位
        assert target.stat().st_mode & 0o777 == 0o600


def test_uppercase_fingerprint_is_accepted(tmp_path: Path) -> None:
    """教师把指纹粘贴成大写时，验签必须照常通过（A-P3-2）。

    根因：`verification_mode()` 先 `lower()` 再判定"是否本机签发人"，而核心
    `verify_receipt_detailed()` 的指纹比较区分大小写——同一个指纹会同时得到
    「模式=local」与「untrusted_key / wrong_key」，收卷审计最后一步被误拦。
    """
    from app.core.receipt import (
        VERIFY_LOCAL,
        fingerprint,
        normalize_fingerprint,
        verification_mode,
        verify_receipt_detailed,
    )

    sheet = tmp_path / "a.eea"
    sheet.write_bytes(b"answer-sheet")
    key = Ed25519PrivateKey.generate()
    data = build_receipt([(sheet, {"student_id": 1, "session_id": 2})], signer=key)
    fp = fingerprint(signer=key)
    entered = f"  {fp.upper()}  "

    assert normalize_fingerprint(entered) == fp
    # 本机模式判定与核心比较必须共用同一口径
    assert verification_mode(entered, fp) == VERIFY_LOCAL
    ok, reason = verify_receipt_detailed(data, signer=key, expected_fingerprint=entered)
    assert ok and reason == "ok", (ok, reason)

    # 跨机验证（不传本机私钥）同样必须接受大写指纹
    ok, reason = verify_receipt_detailed(data, expected_fingerprint=fp.upper())
    assert ok and reason == "ok", (ok, reason)

    # 真的不一致的指纹仍然必须被拒
    ok, reason = verify_receipt_detailed(data, signer=key, expected_fingerprint="0" * 16)
    assert not ok and reason == "untrusted_key"
