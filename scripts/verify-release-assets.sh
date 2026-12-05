#!/usr/bin/env bash
# 发布后回验：从 GitHub Release 下载 4 件资产并按 SHA256SUMS.txt 逐件核对。
#
# ## 为什么要抽成独立脚本
#
# 这段逻辑原先内联在 release.yml 的最后一个 step 里，唯一执行时机是「资产已经
# 上传之后」，所以只会在真实 tag 上第一次运行。v1.13.6 实踩：coreutils 在部分
# 平台按二进制模式输出 `hash *file`，内联脚本把星号当成文件名的一部分，拼出
# `.../*exam-builder.exe` 地址 → 404 → 整条 tag 工作流变红（资产其实全部正确）。
# 抽出来之后可以离线单测（`--self-test`）：解析、`*` 前缀剥离、CRLF、空行、
# 哈希不符、资产件数不符、远端清单多/少文件，全部用夹具断言。
#
# ## 用法
#
#   bash scripts/verify-release-assets.sh --tag v1.13.6 --expected-dir release
#       手动回验：下载并核对 SHA-256（不含远端清单断言）。
#   bash scripts/verify-release-assets.sh --tag v1.13.6 --expected-dir release --api
#       release 工作流用：额外用 GitHub API 断言远端资产**恰好 4 件**且名字与
#       本地一致（需要 GH_TOKEN / GITHUB_TOKEN 与 GITHUB_REPOSITORY）。
#   bash scripts/verify-release-assets.sh --self-test
#       离线单测（不联网、不需要 token），CI 的 tools-scripts 会跑。
#
# 退出码 0 = 回验通过；非 0 = 至少一项不通过（逐项打印原因）。

set -uo pipefail

# Windows 下 Python 默认用 cp936/cp1252 编码 stdout/stderr，打印 ✓/✗ 会直接
# UnicodeEncodeError（本脚本内嵌的 Python 断言要输出这些符号）。统一强制 UTF-8，
# 与 make-release-zip.sh / bump_version.py 的口径一致。
export PYTHONIOENCODING=utf-8

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/lib.sh"

# SHA256SUMS.txt 本身不列入清单（`sha256sum *` 在重定向创建文件之前展开），
# 所以「4 件资产 = 清单 3 行 + 清单自身 1 件」。
SUMS_NAME="SHA256SUMS.txt"
EXPECTED_TOTAL=4
EXPECTED_IN_SUMS=$((EXPECTED_TOTAL - 1))

TAG=""
EXPECTED_DIR=""
USE_API=0
BASE_OVERRIDE=""

usage() {
  cat <<'DOC'
用法：
  bash scripts/verify-release-assets.sh --tag <vX.Y.Z> [--expected-dir release] [--api]
  bash scripts/verify-release-assets.sh --self-test

  --tag <tag>           要回验的 Release tag（如 v1.13.6）
  --expected-dir <dir>  本地资产目录（发布前收集的那个，默认 release）
  --api                 额外用 GitHub API 断言远端恰好 4 件且名字与本地一致
  --base <url>          覆盖下载地址前缀（默认按 GITHUB_REPOSITORY/tag 拼）
  --self-test           离线单测（不联网）
DOC
}

# list_dir_files <dir>：按行列出目录下的一级普通文件名（排序）。
# 不用 `find -printf`：BSD/BusyBox 的 find 不认它，GitHub 的 Windows runner
# 与开发机可能不是同一套 findutils。
list_dir_files() {
  local dir="$1" path
  for path in "$dir"/*; do
    [ -f "$path" ] && basename "$path"
  done | sort
}

# ---------------------------------------------------------------- 解析函数

# parse_sums_line <line>：解析一行 sha256sum 输出，成功时打印 "hash name"。
# 兼容三种真实形态：
#   - 文本模式：`<64 hex>  <name>`（两个空格）
#   - 二进制模式：`<64 hex> *<name>`（coreutils 的 `*` 只是二进制标记，不属于文件名；
#     v1.13.6 发布后回验就是被它坑的，这里必须有回归）
#   - CRLF 行尾（Windows 上生成的清单）
# 返回：0 = 成功；1 = 空行/纯空白行（跳过）；2 = 格式非法（调用方应判失败）。
parse_sums_line() {
  local line="$1" hash rest
  line="${line%$'\r'}"
  # 去掉首尾空白：空行/纯空白行直接跳过。
  line="${line#"${line%%[![:space:]]*}"}"
  line="${line%"${line##*[![:space:]]}"}"
  [ -n "$line" ] || return 1
  hash="${line%%[[:space:]]*}"
  rest="${line#"$hash"}"
  # 去掉 hash 与文件名之间的分隔空白（1 个或 2 个空格）。
  rest="${rest#"${rest%%[![:space:]]*}"}"
  # 二进制模式的文件名前缀 `*`。
  rest="${rest#\*}"
  [[ "$hash" =~ ^[0-9a-fA-F]{64}$ ]] || return 2
  [ -n "$rest" ] || return 2
  printf '%s %s\n' "$hash" "$rest"
}

# sha256_of <file>：输出小写十六进制 SHA-256。sha256sum → shasum → Python 兜底。
sha256_of() {
  local file="$1" py
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
    return
  fi
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
    return
  fi
  py="$(pick_python)" || {
    echo "✗ 没有 sha256sum/shasum，且找不到 Python，无法核对哈希" >&2
    return 1
  }
  $py - "$file" <<'PY'
import hashlib
import sys

digest = hashlib.sha256()
with open(sys.argv[1], "rb") as fh:
    for chunk in iter(lambda: fh.read(1024 * 1024), b""):
        digest.update(chunk)
print(digest.hexdigest())
PY
}

# fetch_url <url> <out>：下载（CDN 刚上传时可能有秒级延迟，重试 12 次 × 5 秒）。
# 单测会覆写这个函数（同名 shell 函数），所以不要把路径写死在别处。
fetch_url() {
  local url="$1" out="$2" i
  for i in $(seq 1 12); do
    if curl -fsSL --retry 2 -o "$out" "$url"; then
      return 0
    fi
    sleep 5
  done
  echo "✗ 下载失败（重试 12 次）：$url" >&2
  return 1
}

# assert_remote_asset_names <json-file> <expected name...>：读 GitHub API 的
# release JSON 文件，断言资产恰好 EXPECTED_TOTAL 件、名字集合与期望集合完全相等。
# 单独成函数是为了能离线喂夹具（--self-test）。
# 注意：JSON 走**文件**而不是 stdin——python 脚本本身要占用 stdin（heredoc）。
assert_remote_asset_names() {
  local json_file="$1" py
  shift
  py="$(pick_python)" || {
    echo "✗ 找不到 Python 3.11+，无法解析 GitHub API 响应" >&2
    return 1
  }
  $py - "$json_file" "$EXPECTED_TOTAL" "$@" <<'PY'
import json
import sys

json_file, expected_total = sys.argv[1], int(sys.argv[2])
expected = sorted(sys.argv[3:])
try:
    with open(json_file, encoding="utf-8") as fh:
        payload = json.load(fh)
except (OSError, ValueError) as exc:
    print(f"✗ 无法解析 Release API 响应 {json_file}：{exc}", file=sys.stderr)
    raise SystemExit(1)
assets = payload.get("assets", [])
names = sorted(asset.get("name", "") for asset in assets)
if len(names) != expected_total:
    print(f"✗ 远端资产 {len(names)} 件，期望恰好 {expected_total} 件：{names}", file=sys.stderr)
    raise SystemExit(1)
if names != expected:
    only_remote = sorted(set(names) - set(expected))
    only_local = sorted(set(expected) - set(names))
    print(
        f"✗ 远端资产清单与本地不一致：多出 {only_remote}，缺少 {only_local}",
        file=sys.stderr,
    )
    raise SystemExit(1)
print(f"✓ 远端资产恰好 {expected_total} 件且与本地清单一致：{names}")
PY
}

# fetch_release_json <tag>：调 GitHub API 取 release（含 assets），输出 JSON。
fetch_release_json() {
  local tag="$1" repo="${GITHUB_REPOSITORY:-}" token="${GH_TOKEN:-${GITHUB_TOKEN:-}}" py
  [ -n "$repo" ] || {
    echo "✗ --api 需要 GITHUB_REPOSITORY 环境变量" >&2
    return 1
  }
  [ -n "$token" ] || {
    echo "✗ --api 需要 GH_TOKEN / GITHUB_TOKEN（拿不到 token 必须失败，不能假装通过）" >&2
    return 1
  }
  py="$(pick_python)" || {
    echo "✗ 找不到 Python 3.11+，无法调用 GitHub API" >&2
    return 1
  }
  $py - "$repo" "$tag" "$token" <<'PY'
import json
import sys
import urllib.error
import urllib.request

repo, tag, token = sys.argv[1], sys.argv[2], sys.argv[3]
url = f"https://api.github.com/repos/{repo}/releases/tags/{tag}"
request = urllib.request.Request(
    url,
    headers={
        "Authorization": f"Bearer {token}",
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "EncryptedExamSystem-release-verify",
    },
)
try:
    with urllib.request.urlopen(request, timeout=30) as response:  # noqa: S310 - 固定 GitHub API
        payload = json.load(response)
except (urllib.error.URLError, OSError, ValueError) as exc:
    print(f"✗ 读取 Release {tag} 失败：{exc}", file=sys.stderr)
    raise SystemExit(1)
print(json.dumps(payload, ensure_ascii=False))
PY
}

# ---------------------------------------------------------------- 核心回验

# verify_release_assets <base-url> <expected-dir>
# 逻辑顺序：
#   1. 本地资产目录必须恰好 4 件（发布前收集的那份）；
#   2. 下载线上 SHA256SUMS.txt，必须与本地逐字节一致；
#   3. 逐行解析清单（含 `*` 前缀/CRLF），名字必须在本地 4 件之内、不得重复；
#      清单之外剩下的恰好只有 SHA256SUMS.txt 本身；
#   4. 逐件下载并核对 SHA-256；
#   5. 断言本次下载的文件数 == 4（「回验循环同样断言 4 件」）。
verify_release_assets() {
  local base="$1" expected_dir="$2" work raw name hash listed_name
  local -a expected_names=() listed_names=()
  local failed=0 lineno=0 rc=0 dup="" unlisted="" local_name

  # ---- 1) 本地资产必须恰好 4 件 ----
  while IFS= read -r name; do expected_names+=("$name"); done < <(list_dir_files "$expected_dir")
  if [ "${#expected_names[@]}" -ne "$EXPECTED_TOTAL" ]; then
    echo "✗ 本地资产应为 $EXPECTED_TOTAL 件，实际 ${#expected_names[@]} 件：${expected_names[*]:-（空）}" >&2
    return 1
  fi

  work="$ROOT/target/verify-release-assets-$$"
  rm -rf "$work"
  mkdir -p "$work"

  # ---- 2) 清单本身：线上必须与本地逐字节一致 ----
  if ! fetch_url "$base/$SUMS_NAME" "$work/$SUMS_NAME"; then
    echo "✗ 回验失败：下载 $SUMS_NAME 失败（工作目录：$work）" >&2
    return 1
  fi
  if ! cmp -s "$work/$SUMS_NAME" "$expected_dir/$SUMS_NAME"; then
    echo "✗ 回验失败：线上 $SUMS_NAME 与本地不一致（工作目录：$work）" >&2
    return 1
  fi

  # ---- 3) 解析清单并逐件下载核对 ----
  while IFS= read -r raw || [ -n "$raw" ]; do
    lineno=$((lineno + 1))
    if ! name="$(parse_sums_line "$raw")"; then
      rc=$?
      if [ "$rc" -eq 2 ]; then
        echo "✗ $SUMS_NAME 第 $lineno 行格式非法：$raw" >&2
        failed=1
      fi
      continue
    fi
    hash="${name%% *}"
    listed_name="${name#* }"
    listed_names+=("$listed_name")
    if ! printf '%s\n' "${expected_names[@]}" | grep -qxF "$listed_name"; then
      echo "✗ $SUMS_NAME 列出的 $listed_name 不在本地 $EXPECTED_TOTAL 件资产里" >&2
      failed=1
    fi
    if ! fetch_url "$base/$listed_name" "$work/$listed_name"; then
      failed=1
      continue
    fi
    if [ "$(sha256_of "$work/$listed_name")" != "$(printf '%s' "$hash" | tr 'A-F' 'a-f')" ]; then
      echo "✗ $listed_name 的 SHA-256 与 $SUMS_NAME 不一致" >&2
      failed=1
    fi
  done < "$work/$SUMS_NAME"

  if [ "${#listed_names[@]}" -ne "$EXPECTED_IN_SUMS" ]; then
    echo "✗ $SUMS_NAME 应列出 $EXPECTED_IN_SUMS 件资产，实际 ${#listed_names[@]} 件" >&2
    failed=1
  else
    dup="$(printf '%s\n' "${listed_names[@]}" | sort | uniq -d)"
    if [ -n "$dup" ]; then
      echo "✗ $SUMS_NAME 有重复条目：$(printf '%s' "$dup" | tr '\n' ' ')" >&2
      failed=1
    fi
    for local_name in "${expected_names[@]}"; do
      [ "$local_name" = "$SUMS_NAME" ] && continue
      if ! printf '%s\n' "${listed_names[@]}" | grep -qxF "$local_name"; then
        unlisted+="$local_name "
      fi
    done
    if [ -n "$unlisted" ]; then
      echo "✗ 本地资产没有出现在 $SUMS_NAME 里：$unlisted" >&2
      failed=1
    fi
  fi

  # ---- 4) 下载件数断言：4 件（清单 3 件 + 清单自身）。远端多出的由 --api 查 ----
  local downloaded
  downloaded="$(list_dir_files "$work" | wc -l | tr -d ' ')"
  if [ "$downloaded" -ne "$EXPECTED_TOTAL" ]; then
    echo "✗ 本次下载应为 $EXPECTED_TOTAL 件资产，实际 $downloaded 件" >&2
    failed=1
  fi

  if [ "$failed" -ne 0 ]; then
    echo "✗ 发布后回验失败（工作目录：$work，可人工检查后删除）" >&2
    return 1
  fi
  rm -rf "$work"
  echo "✓ 发布后回验通过（$EXPECTED_TOTAL 件资产，SHA-256 与发布清单一致）"
  return 0
}

# ---------------------------------------------------------------- 单测

# 用固定内容生成夹具：内容不必是真实资产，只要 4 件齐全、清单与内容一致。
self_test() {
  local checks=0 failures=0 tmp="$ROOT/target/verify-release-assets-selftest-$$"
  local h="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  local payload_ok payload_extra payload_missing rc

  rm -rf "$tmp"
  mkdir -p "$tmp/remote" "$tmp/expected" "$tmp/remote-bad" "$tmp/expected-bad" \
    "$tmp/expected-five"

  # ck <rc>：断言 rc == 0。
  ck() {
    checks=$((checks + 1))
    if [ "$1" -ne 0 ]; then
      failures=$((failures + 1))
      echo "  ✗ 用例失败（第 $checks 项）" >&2
    fi
  }
  # eq <actual> <expected>
  eq() {
    checks=$((checks + 1))
    if [ "$1" != "$2" ]; then
      failures=$((failures + 1))
      echo "  ✗ 用例失败（第 $checks 项）：期望「$2」，实际「$1」" >&2
    fi
  }

  echo "== parse_sums_line（\`*\` 前缀 / CRLF / 空行 回归）=="
  eq "$(parse_sums_line "$h  exam-builder.exe")" "$h exam-builder.exe"
  # v1.13.6 发布后回验失败的直接原因：二进制模式输出 `hash *file`。
  eq "$(parse_sums_line "$h *exam-builder.exe")" "$h exam-builder.exe"
  eq "$(parse_sums_line "$h  exam-builder.exe"$'\r')" "$h exam-builder.exe"
  eq "$(parse_sums_line "  $h   file name with spaces")" "$h file name with spaces"
  parse_sums_line "" >/dev/null
  eq "$?" "1"
  parse_sums_line "   " >/dev/null
  eq "$?" "1"
  parse_sums_line "not-a-hash  file" >/dev/null
  eq "$?" "2"
  parse_sums_line "$h" >/dev/null
  eq "$?" "2"

  echo "== 整链：混合 \`*\`/CRLF 的清单 + 4 件资产 =="
  printf 'zip-content' > "$tmp/remote/ExamAdmin-v9.9.9-windows.zip"
  printf 'builder' > "$tmp/remote/exam-builder.exe"
  printf 'stub' > "$tmp/remote/stub-template.exe"
  {
    printf '%s *ExamAdmin-v9.9.9-windows.zip\r\n' "$(sha256_of "$tmp/remote/ExamAdmin-v9.9.9-windows.zip")"
    printf '%s  exam-builder.exe\n' "$(sha256_of "$tmp/remote/exam-builder.exe")"
    printf '\r\n'
    printf '%s *stub-template.exe\n' "$(sha256_of "$tmp/remote/stub-template.exe")"
  } > "$tmp/remote/SHA256SUMS.txt"
  cp "$tmp/remote"/* "$tmp/expected/"
  fetch_url() { cp "$tmp/remote/${1##*/}" "$2"; }
  verify_release_assets "file://$tmp/remote" "$tmp/expected" >/dev/null 2>&1
  ck "$?"

  echo "== 整链：篡改一件资产 → 必须失败 =="
  cp -r "$tmp/remote/." "$tmp/remote-bad/"
  printf 'tampered' > "$tmp/remote-bad/exam-builder.exe"
  cp -r "$tmp/expected/." "$tmp/expected-bad/"
  fetch_url() { cp "$tmp/remote-bad/${1##*/}" "$2"; }
  verify_release_assets "file://$tmp/remote-bad" "$tmp/expected-bad" >/dev/null 2>&1
  rc=$?
  checks=$((checks + 1))
  if [ "$rc" -eq 0 ]; then
    failures=$((failures + 1))
    echo "  ✗ 用例失败：资产被篡改却回验通过" >&2
  fi

  echo "== 整链：本地 5 件资产 → 必须失败 =="
  cp -r "$tmp/expected/." "$tmp/expected-five/"
  printf 'extra' > "$tmp/expected-five/extra.exe"
  fetch_url() { cp "$tmp/remote/${1##*/}" "$2"; }
  verify_release_assets "file://$tmp/remote" "$tmp/expected-five" >/dev/null 2>&1
  rc=$?
  checks=$((checks + 1))
  if [ "$rc" -eq 0 ]; then
    failures=$((failures + 1))
    echo "  ✗ 用例失败：本地 5 件资产却回验通过" >&2
  fi

  echo "== 远端清单断言：恰好 4 件 / 多一件 / 少一件 =="
  payload_ok='{"assets":[{"name":"ExamAdmin-v9.9.9-windows.zip"},{"name":"exam-builder.exe"},{"name":"stub-template.exe"},{"name":"SHA256SUMS.txt"}]}'
  printf '%s' "$payload_ok" > "$tmp/payload-ok.json"
  assert_remote_asset_names "$tmp/payload-ok.json" \
    ExamAdmin-v9.9.9-windows.zip exam-builder.exe stub-template.exe SHA256SUMS.txt >/dev/null 2>&1
  ck "$?"
  payload_extra='{"assets":[{"name":"ExamAdmin-v9.9.9-windows.zip"},{"name":"exam-builder.exe"},{"name":"stub-template.exe"},{"name":"SHA256SUMS.txt"},{"name":"extra.exe"}]}'
  printf '%s' "$payload_extra" > "$tmp/payload-extra.json"
  assert_remote_asset_names "$tmp/payload-extra.json" \
    ExamAdmin-v9.9.9-windows.zip exam-builder.exe stub-template.exe SHA256SUMS.txt >/dev/null 2>&1
  rc=$?
  checks=$((checks + 1))
  if [ "$rc" -eq 0 ]; then
    failures=$((failures + 1))
    echo "  ✗ 用例失败：远端多出一件资产却通过" >&2
  fi
  payload_missing='{"assets":[{"name":"exam-builder.exe"},{"name":"stub-template.exe"},{"name":"SHA256SUMS.txt"}]}'
  printf '%s' "$payload_missing" > "$tmp/payload-missing.json"
  assert_remote_asset_names "$tmp/payload-missing.json" \
    ExamAdmin-v9.9.9-windows.zip exam-builder.exe stub-template.exe SHA256SUMS.txt >/dev/null 2>&1
  rc=$?
  checks=$((checks + 1))
  if [ "$rc" -eq 0 ]; then
    failures=$((failures + 1))
    echo "  ✗ 用例失败：远端少一件资产却通过" >&2
  fi

  rm -rf "$tmp"
  echo
  if [ "$failures" -ne 0 ]; then
    echo "✗ 回验脚本自测失败：$failures/$checks 项不通过" >&2
    return 1
  fi
  echo "✓ 回验脚本自测通过（$checks/$checks 项）"
  return 0
}

# ---------------------------------------------------------------- 入口

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tag)
      [ "$#" -ge 2 ] || { echo "✗ --tag 缺少参数" >&2; exit 2; }
      TAG="$2"; shift 2 ;;
    --expected-dir)
      [ "$#" -ge 2 ] || { echo "✗ --expected-dir 缺少参数" >&2; exit 2; }
      EXPECTED_DIR="$2"; shift 2 ;;
    --base)
      [ "$#" -ge 2 ] || { echo "✗ --base 缺少参数" >&2; exit 2; }
      BASE_OVERRIDE="$2"; shift 2 ;;
    --api) USE_API=1; shift ;;
    --self-test) self_test; exit $? ;;
    -h|--help) usage; exit 0 ;;
    *) echo "✗ 未知参数：$1" >&2; usage >&2; exit 2 ;;
  esac
done

[ -n "$TAG" ] || { echo "✗ 必须指定 --tag（或 --self-test）" >&2; usage >&2; exit 2; }
[ -n "$EXPECTED_DIR" ] || EXPECTED_DIR="release"

if [ -n "$BASE_OVERRIDE" ]; then
  BASE="$BASE_OVERRIDE"
else
  REPO="${GITHUB_REPOSITORY:-}"
  [ -n "$REPO" ] || {
    echo "✗ 未指定 --base 且没有 GITHUB_REPOSITORY，无法拼下载地址" >&2
    exit 1
  }
  BASE="https://github.com/$REPO/releases/download/$TAG"
fi

mapfile -t EXPECTED_NAMES < <(list_dir_files "$EXPECTED_DIR")
if [ "${#EXPECTED_NAMES[@]}" -eq 0 ]; then
  echo "✗ 本地资产目录为空或不存在：$EXPECTED_DIR" >&2
  exit 1
fi

if ! verify_release_assets "$BASE" "$EXPECTED_DIR"; then
  exit 1
fi

if [ "$USE_API" -eq 1 ]; then
  API_JSON="$ROOT/target/verify-release-api.json"
  if ! fetch_release_json "$TAG" > "$API_JSON"; then
    rm -f "$API_JSON"
    exit 1
  fi
  if ! assert_remote_asset_names "$API_JSON" "${EXPECTED_NAMES[@]}"; then
    rm -f "$API_JSON"
    exit 1
  fi
  rm -f "$API_JSON"
fi

exit 0
