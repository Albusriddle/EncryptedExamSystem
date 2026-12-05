"""答题卡收据：教师用 Ed25519 对"收卷时刻的文件哈希"签名。

它证明的是"收卷之后这些文件没被改过"，**不证明**学生交卷前没改过自己的卡。
收据里带公钥，任何拿到收据的人都能验签；私钥在教师机 appdata，请备份。
"""

from __future__ import annotations

import base64
import hashlib
import json
import warnings
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey, Ed25519PublicKey

from app.core.fsutil import atomic_write, restrict_permissions
from app.core.paths import settings_path


def key_path() -> Path:
    return settings_path().parent / "receipt-key.pem"


#: 流式计算文件哈希的块大小。发布包几百 MB 时整文件 read_bytes() 会瞬间吃掉
#: 同等内存（32 位进程直接 MemoryError），所以统一走分块读取。
HASH_CHUNK = 1 << 20


def sha256_file(path: Path, chunk_size: int = HASH_CHUNK) -> str:
    """分块计算 SHA-256；大包/大答题卡不整文件读入内存。"""
    digest = hashlib.sha256()
    with Path(path).open("rb") as f:
        while True:
            chunk = f.read(chunk_size)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


#: 验签失败原因 → 给教师看的中文说明（"发生了什么 + 怎么办"）。
REASON_TEXT = {
    "malformed": "收据文件格式不完整或已损坏（缺少签名/答题卡列表）。请确认选中的是收据 JSON。",
    "missing_public_key": "收据里没有公钥，也没有本机私钥可用于验证。请重新签发收据。",
    "fingerprint_mismatch": "收据内公钥与它自己记录的指纹不一致，收据可能被改过。",
    "untrusted_key": "收据签发人指纹与你输入的可信指纹不一致；请核对签发人指纹后重试。",
    "wrong_key": "这张收据不是用本机的收据私钥签发的；如为换机/他人签发，请输入签发人指纹。",
    "bad_signature": "签名无效：收据内容被修改过，或签名与公钥不匹配。",
    "ok": "验签通过。",
}


def reason_text(reason: str) -> str:
    """把 `verify_receipt_detailed` 的英文 reason 转成中文说明。"""
    return REASON_TEXT.get(reason, f"未知原因：{reason}")


#: 验签模式。决定是否把本机私钥传给 `verify_receipt_detailed`：
#: - local：教师确认的就是本机签发人 → 传 signer，收据必须由本机私钥签发；
#: - foreign：手输指纹与本机不同（换机/他人签发）→ **不传 signer**，
#:   改由"收据内嵌公钥 + 教师输入的可信指纹"验证。
#:   旧实现无条件传本机私钥：只要本机签过一次收据，就永远无法验证别的机器的
#:   收据（必报 wrong_key），R32 已复现。
VERIFY_LOCAL = "local"
VERIFY_FOREIGN = "foreign"
VERIFY_MISSING = "missing"


def normalize_fingerprint(value: object) -> str:
    """指纹归一化：去首尾空白 + 统一小写；None/非字符串按空串处理。

    为什么所有比较都必须走这里：界面上显示的指纹是小写十六进制，但老师们经常
    从手册、聊天记录或别的机器复制成大写。`verification_mode()` 曾经先 `lower()`
    再判定"是否本机签发人"，而核心的 `verify_receipt_detailed()` 却做区分大小写的
    比较——于是同一个指纹会同时得到「模式说是本机」与「验证报 untrusted_key」，
    收卷审计的最后一步被卡住（A-P3-2）。两处必须共用同一个归一化口径。
    """
    if value is None:
        return ""
    return str(value).strip().lower()


def verification_mode(expected_fingerprint: str, local_fingerprint: str | None) -> str:
    """根据"教师输入的可信指纹"与"本机私钥指纹"决定验签模式。"""
    expected = normalize_fingerprint(expected_fingerprint)
    local = normalize_fingerprint(local_fingerprint)
    if not expected:
        return VERIFY_MISSING
    if local and expected == local:
        return VERIFY_LOCAL
    return VERIFY_FOREIGN


def load_key(path: Path | None = None, password: str | None = None) -> Ed25519PrivateKey:
    p = path or key_path()
    if not p.is_file():
        raise FileNotFoundError(f"收据私钥不存在：{p}")
    return serialization.load_pem_private_key(  # type: ignore[return-value]
        p.read_bytes(), password=password.encode() if password else None
    )


def load_or_create_key(path: Path | None = None) -> Ed25519PrivateKey:
    p = path or key_path()
    if p.is_file():
        return load_key(p)
    k = Ed25519PrivateKey.generate()
    p.parent.mkdir(parents=True, exist_ok=True)
    # 原子写 + 0600 创建：私钥写一半就断电，等于收据体系凭空多出一个坏密钥；
    # 先按 umask 创建再 chmod 会留一个「别人可读」的窗口，所以直接按 0600 建。
    atomic_write(
        p,
        k.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.PKCS8,
            encryption_algorithm=serialization.NoEncryption(),
        ),
        mode=0o600,
    )
    warn = restrict_permissions(p)
    if warn:
        warnings.warn(warn, RuntimeWarning, stacklevel=2)
    return k


def export_key(
    out: Path,
    signer: Ed25519PrivateKey | None = None,
    passphrase: str | None = None,
) -> Path:
    k = signer or load_or_create_key()
    enc = (
        serialization.BestAvailableEncryption(passphrase.encode())
        if passphrase
        else serialization.NoEncryption()
    )
    # 导出的也是私钥：同样原子写、按 0600 创建（Windows 上 chmod 无效，失败只警告）。
    atomic_write(
        out,
        k.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.PKCS8,
            encryption_algorithm=enc,
        ),
        mode=0o600,
    )
    warn = restrict_permissions(out)
    if warn:
        warnings.warn(warn, RuntimeWarning, stacklevel=2)
    return out


def public_b64(signer: Ed25519PrivateKey | None = None) -> str:
    k = signer or load_key()
    raw = k.public_key().public_bytes(
        encoding=serialization.Encoding.Raw,
        format=serialization.PublicFormat.Raw,
    )
    return base64.b64encode(raw).decode("ascii")


def fingerprint(signer: Ed25519PrivateKey | None = None, public_key: str | None = None) -> str:
    if public_key:
        raw = base64.b64decode(public_key)
    else:
        k = signer or load_key()
        raw = k.public_key().public_bytes(
            encoding=serialization.Encoding.Raw,
            format=serialization.PublicFormat.Raw,
        )
    return hashlib.sha256(raw).hexdigest()[:16]


def _canonical(data: dict[str, Any]) -> bytes:
    body = {k: v for k, v in data.items() if k != "signature"}
    return json.dumps(body, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def build_receipt(
    files: list[tuple[Path, dict[str, Any]]],
    *,
    package: str = "",
    signer: Ed25519PrivateKey | None = None,
) -> dict[str, Any]:
    k = signer or load_or_create_key()
    sheets = []
    for path, sheet in files:
        if Path(path).suffix.lower() != ".eea":
            raise ValueError(f"不是答题卡文件：{path}")
        sheets.append(
            {
                "file": str(path),
                "name": Path(path).name,
                "sha256": sha256_file(Path(path)),
                "student_id": int(sheet.get("student_id") or 0),
                "session_id": int(sheet.get("session_id") or 0),
                "submitted": bool(sheet.get("submitted")),
            }
        )
    pkg = Path(package) if package else None
    data: dict[str, Any] = {
        "version": 1,
        "created": datetime.now(UTC).isoformat(timespec="seconds"),
        "package": str(package or ""),
        "package_sha256": (sha256_file(pkg) if pkg and pkg.is_file() else ""),
        "public_key": public_b64(k),
        "key_fingerprint": fingerprint(signer=k),
        "sheets": sheets,
    }
    data["signature"] = base64.b64encode(k.sign(_canonical(data))).decode("ascii")
    return data


def verify_receipt_detailed(
    data: dict[str, Any],
    signer: Ed25519PrivateKey | None = None,
    expected_fingerprint: str | None = None,
) -> tuple[bool, str]:
    """返回 (是否通过, 原因)。原因：malformed / missing_public_key / fingerprint_mismatch /
    wrong_key / bad_signature / ok。"""
    if not isinstance(data, dict) or not data.get("signature") or not data.get("sheets"):
        return False, "malformed"
    pub = data.get("public_key")
    recorded = normalize_fingerprint(data.get("key_fingerprint"))
    if pub:
        try:
            fp = normalize_fingerprint(fingerprint(public_key=pub))
            if recorded and fp != recorded:
                return False, "fingerprint_mismatch"
        except Exception:  # noqa: BLE001 - 公钥损坏
            return False, "malformed"
    elif signer is not None:
        pub = public_b64(signer)
    else:
        return False, "missing_public_key"
    expected = normalize_fingerprint(expected_fingerprint)
    if expected and recorded != expected:
        return False, "untrusted_key"
    if signer is not None and recorded:
        if normalize_fingerprint(fingerprint(signer=signer)) != recorded:
            return False, "wrong_key"
    try:
        Ed25519PublicKey.from_public_bytes(base64.b64decode(pub)).verify(
            base64.b64decode(data["signature"]), _canonical(data)
        )
    except (InvalidSignature, ValueError):
        return False, "bad_signature"
    return True, "ok"


def verify_receipt(data: dict[str, Any], signer: Ed25519PrivateKey | None = None) -> bool:
    return verify_receipt_detailed(data, signer)[0]


def verify_files(
    data: dict[str, Any], base_dir: Path | None = None, strict: bool = False
) -> list[str]:
    """返回问题列表；base_dir 用于回答"文件被移动"的情况。"""
    issues: list[str] = []
    expected: set[str] = set()
    for s in data.get("sheets", []):
        expected.add(str(s.get("name") or Path(str(s.get("file", ""))).name))
        p = Path(str(s.get("file", "")))
        if not p.is_file() and base_dir is not None:
            p = Path(base_dir) / str(s.get("name") or p.name)
        if not p.is_file():
            issues.append(f"文件不存在：{p}")
            continue
        got = sha256_file(p)
        if got != s.get("sha256"):
            issues.append(f"哈希不一致（文件被改过）：{p.name}")
    if strict and base_dir is not None:
        for extra in sorted(Path(base_dir).glob("*.eea")):
            if extra.name not in expected:
                issues.append(f"未签名文件：{extra.name}")
    return issues


def verify_package(data: dict[str, Any], package: Path) -> str:
    """返回空串表示包哈希一致；否则返回问题描述。"""
    want = data.get("package_sha256")
    if not want:
        return ""
    if not package.is_file():
        return "考试包不存在，无法核对"
    got = sha256_file(package)
    return "" if got == want else "考试包哈希不一致（包被替换过）"
