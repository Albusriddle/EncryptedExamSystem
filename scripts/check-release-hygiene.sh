#!/usr/bin/env bash
# 发布卫生检查：仓库级红线 / 冲突标记 / 学生端模板密钥状态。
#
# 为什么需要它：
#   - `.gitignore` 曾经只跟了旧文件名（kf.txt）；v1.12/v1.13 新增的 K_manifest、
#     PIN 表、加密工程与 master 备份输出名都没被忽略，一次 `git add -A` 就可能
#     把密钥/名册类文件提交进公开仓库（AGENTS §5 红线）。
#   - v1.13.3 的发布 ZIP 曾带着未解决的合并冲突标记（`<<<<<<<`）发给教师；
#     全仓没有任何自动检查能拦住它——文档类缺陷不会让任何测试变红。
#   - 发布链（make-release-zip / verify-embed）需要一条可复用的"stub 模板不得
#     内嵌 K_manifest、不得是已打包文件"字节级断言（S-P2-2）。
#
# 用法：
#   bash scripts/check-release-hygiene.sh            # 仓库级检查（CI / 发布预检 / release）
#   bash scripts/check-release-hygiene.sh --stub-only --stub <path> [--stub <path>...]
#                                                    # 只查学生端模板密钥状态
#   ... --builder <exam-builder 路径>                 # 可选：优先用 builder 的结构级检测
#                                                    # （check-stub 退出码 0/2/3），
#                                                    # 旧版 builder/失败时自动回退字节扫描
#
# 退出码 0 = 全部通过；非 0 = 至少一项不通过（逐项打印 ✗ 原因）。
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

PASS=0
FAIL=0
STUB_MODE=0
STUBS=()
BUILDER=""

ok()  { echo "  ✓ $1"; PASS=$((PASS + 1)); }
bad() { echo "  ✗ $1"; FAIL=$((FAIL + 1)); }

usage() {
  cat <<'DOC'
用法：
  bash scripts/check-release-hygiene.sh
  bash scripts/check-release-hygiene.sh --stub-only --stub <path> [--stub <path>...]
       [--builder <exam-builder 路径>]
DOC
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --stub-only) STUB_MODE=1; shift ;;
    --stub)
      [ "$#" -ge 2 ] || { echo "✗ --stub 缺少路径" >&2; exit 2; }
      STUBS+=("$2"); shift 2 ;;
    --builder)
      [ "$#" -ge 2 ] || { echo "✗ --builder 缺少路径" >&2; exit 2; }
      BUILDER="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "✗ 未知参数：$1（可用：--stub-only --stub <path> --builder <path>）" >&2; exit 2 ;;
  esac
done

# ---------------------------------------------------------------- stub 模板
# 判据与 crates/client/src/keys.rs 的 KEY_STATE_MARKER / common::container 的
# stub_key_state 同源：
#   - 必须是本项目 client 的 PLAIN 构建（EXAMKEY:PLAIN）；
#   - 不能是内嵌 K_manifest 的构建（EXAMKEY:EMBEDDED）——那会让用它打的每个包
#     都解不开，且可能把真实 K_manifest 带进公开 Release；
#   - 不能是已经打过 payload 的包（结构上像已打包文件；截断尾部也逃不掉）。
#
# 优先用 exam-builder check-stub（A 提供的结构级检测，退出码契约：
# 0=PLAIN 可发布 / 2=EMBEDDED 拒绝 / 3=无法确认 / 其它=参数或读取错误）。
# 没有 builder 或它太旧（clap 对未知子命令也返回 2）时，回退纯 bash 字节扫描，
# 保持 CI/预检在无构建产物时也能跑。
check_stub() {
  local path="$1" name out rc guard=""
  name="$(basename "$path")"
  if [ ! -f "$path" ]; then
    bad "stub 不存在：$path"
    return
  fi
  if [ -n "$BUILDER" ] && [ -f "$BUILDER" ]; then
    # v1.13.7 起 check-stub 支持 --require-capture-guard（模板必须声明
    # EES-CAPABILITY:capture-guard-v1，否则 build 默认开启防护时会拒绝它，
    # 两个发布门禁自相矛盾）。旧 builder 没有该参数，探测后按旧参数跑，
    # 让本脚本在升级前后都能用；新 builder 上自动收紧，无需改动调用方。
    local -a stub_args=(check-stub --stub "$path")
    if "$BUILDER" check-stub --help 2>&1 | grep -q -- '--require-capture-guard'; then
      stub_args+=(--require-capture-guard)
      guard="、带 capture-guard-v1 能力标记"
    fi
    out="$("$BUILDER" "${stub_args[@]}" 2>&1)"
    rc=$?
    case "$rc" in
      0)
        ok "stub 模板结构校验通过：$name（exam-builder check-stub：PLAIN 且未打包$guard）"
        return ;;
      2)
        # 区分「builder 明确拒绝」(2) 与「旧 builder 不认识 check-stub」
        # （clap 对未知子命令也返回 2）。后者回退字节扫描，不能误报成拒绝原因。
        if printf '%s\n' "$out" | grep -q 'unrecognized subcommand\|unexpected argument'; then
          echo "  · exam-builder 不支持 check-stub（旧版？），回退字节标记扫描"
        else
          printf '%s\n' "$out" >&2
          bad "$name 不能作为发布模板（exam-builder check-stub 拒绝，具体原因见上方输出）"
          return
        fi
        ;;
      3)
        echo "  · exam-builder check-stub 返回 3（无法确认：陌生/旧版/AppImage），回退字节标记扫描"
        ;;
      *)
        echo "  · exam-builder check-stub 返回 $rc（参数/读取错误），回退字节标记扫描"
        ;;
    esac
  fi
  if ! grep -aq 'EXAMKEY:PLAIN' "$path"; then
    bad "$name 不是本项目 client 的 PLAIN 构建（缺少 EXAMKEY:PLAIN 标记）"
    return
  fi
  if grep -aq 'EXAMKEY:EMBEDDED' "$path"; then
    bad "$name 内嵌了 K_manifest（EXAMKEY:EMBEDDED），不能作为发布模板；"\
"请用未设置 EXAM_KEYFILE 的 cargo build --release -p client 重新构建"
    return
  fi
  if tail -c 16 "$path" | grep -aq 'EXAMTAIL'; then
    bad "$name 是已经打包过的学生端（尾部含 EXAMTAIL），不能当模板"
    return
  fi
  ok "stub 模板状态正确：$name（PLAIN、未内嵌密钥、未打包）"
}

if [ "$STUB_MODE" -eq 1 ] || [ "${#STUBS[@]}" -gt 0 ]; then
  [ "${#STUBS[@]}" -gt 0 ] || { echo "✗ --stub-only 需要至少一个 --stub <path>" >&2; exit 2; }
  echo "== stub 模板检查 =="
  for stub in "${STUBS[@]}"; do check_stub "$stub"; done
else
  # ------------------------------------------------------------ .gitignore 红线
  echo "== 敏感产物忽略规则（AGENTS §5 红线）=="
  # 这些都是文档化的"标准输出文件"：教师按手册在仓库目录里操作后，
  # 一旦 `git add -A` 就会把密钥/PIN/工程/答题卡提交进公开仓库。
  # `.bak` 变体必须单列：`*.eesproj` 只匹配以 `.eesproj` 结尾的名字，
  # 自动备份 `demo.eesproj.bak` 不匹配（2026-12 审阅实测漏口）。
  SENSITIVE_NAMES=(
    "kmanifest.txt"
    "demo.kmanifest"
    "demo.kmanifest.bak"
    "pins.csv"
    "demo.eesproj"
    "demo.eesproj.bak"
    "demo.eekey"
    "demo.eekey.bak"
    "projects/demo.eesproj"
    "receipts.jsonl"
    "answers-2021001-1-ab12cd34.eea"
    "VERSION.tmp-1234"
    "bank.tmp-456"
  )
  MISSING_IGNORE=()
  for name in "${SENSITIVE_NAMES[@]}"; do
    git check-ignore -q -- "$name" || MISSING_IGNORE+=("$name")
  done
  if [ "${#MISSING_IGNORE[@]}" -eq 0 ]; then
    ok ".gitignore 覆盖全部敏感/临时产物名（${#SENSITIVE_NAMES[@]} 个样本）"
  else
    bad ".gitignore 未覆盖：${MISSING_IGNORE[*]}"
  fi

  # 仓库根临时产物（工作流/预检脚本曾经/现在会在这里落文件）。它们不含密钥，
  # 但本地演练或中断后残留会被 `git add -A` 带进提交（2026-12 审阅 P3）。
  TEMP_NAMES=(
    ".preflight-build.log"
    "_smoke/m.json"
    "body.md"
    "live.json"
    "verify-release/SHA256SUMS.txt"
  )
  MISSING_TEMP=()
  for name in "${TEMP_NAMES[@]}"; do
    git check-ignore -q -- "$name" || MISSING_TEMP+=("$name")
  done
  if [ "${#MISSING_TEMP[@]}" -eq 0 ]; then
    ok ".gitignore 覆盖 workflow/preflight 的仓库根临时产物名（${#TEMP_NAMES[@]} 个样本）"
  else
    bad ".gitignore 未覆盖临时产物名：${MISSING_TEMP[*]}"
  fi

  # 被跟踪文件里绝不允许出现这些扩展名（历史已确认仓库干净；新增即红线）。
  TRACKED_BAD="$(git ls-files -- '*.eesproj' '*.eesproj.bak' '*.eekey' '*.eekey.bak' \
    '*.eea' '*.pem' '*.key' 'kmanifest.txt' 'pins.csv' 'receipts.jsonl' \
    '*.kmanifest' '*.kmanifest.bak' 2>/dev/null || true)"
  if [ -z "$TRACKED_BAD" ]; then
    ok "仓库未跟踪密钥/工程/答题卡类文件（git ls-files 自检）"
  else
    bad "仓库里跟踪了敏感文件：$(printf '%s' "$TRACKED_BAD" | tr '\n' ' ')"
  fi

  # ------------------------------------------------------------ 冲突标记
  echo "== 冲突标记 =="
  # 只看行首的 git 冲突标记：`<<<<<<<` / `>>>>>>>`。`=======` 与 Markdown 的
  # setext 标题下划线同形，单独扫会误报；真实冲突必然同时出现左右标记。
  MARKERS="$(git grep -n -I -E '^(<<<<<<<|>>>>>>>)( |$)' -- . 2>/dev/null || true)"
  if [ -z "$MARKERS" ]; then
    ok "被跟踪文本文件无 git 冲突标记"
  else
    printf '%s\n' "$MARKERS" | head -20 >&2
    bad "发现未解决的冲突标记（见上）"
  fi
fi

echo
if [ "$FAIL" -eq 0 ]; then
  echo "✓ 发布卫生检查通过（$PASS 项）"
  exit 0
fi
echo "✗ 发布卫生检查失败：$FAIL 项不通过（$PASS 项通过）"
exit 1
