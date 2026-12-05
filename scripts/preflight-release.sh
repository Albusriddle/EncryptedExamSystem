#!/usr/bin/env bash
# 发布预检：把发布链路的可本地化环节变成可重复检查，避免只能靠打 tag 才发现问题。
#
# 真实范围（不要再宣传成"复现 release.yml 每一步"）：
#   - 不跑 cargo test / cargo fmt / clippy（CI 的 rust job 与 release 的 release-gate
#     job 负责；本脚本只做发布链路相关的定位/端到端/冒烟）；
#   - 不跑 secret-scan、tools-scripts、Windows 管理员打包（各自有 CI job）；
#   - 非 --full 不跑管理端 PyInstaller 打包（第 4 节计入"跳过项"，不再假装配检）；
#   - 第 3/10/11/12 节需要访问 3 个公网 HTTPS 时间源（学生端零配置解锁必须过时间
#     门禁），第 12 节还要求本机存在非回环网卡；环境不满足时这些节会**明确失败**，
#     不会静默跳过。
#
# 跳过项按原因分成两类，不能再混在一起（2026-12 审阅 P2/P3）：
#   - 按设计跳过（DESIGN_SKIP）：非 --full 不跑管理端 PyInstaller 打包，固定 1 项。
#   - 环境不足跳过（ENV_SKIP）：本机缺 uv/node 等导致某项根本没跑。
# 旧版只打「跳过 N 项」并仍 exit 0，README 却写「发布门禁要求 0 跳过」，
# 两边的「0 跳过」根本不是同一个意思。现在：
#   - 汇总行分别打印两类跳过数；
#   - 设置 EES_PREFLIGHT_NO_ENV_SKIP=1（CI 的 release-preflight job 会设）时，
#     只要出现环境跳过就 exit 1——CI 环境已装齐依赖，任何环境跳过都是门禁漏洞；
#   - 本地缺 PyInstaller 属于「按设计跳过」（非 --full），仍可 exit 0。
#
# 用法：
#   bash scripts/preflight-release.sh            # 只查 Rust 侧（快，约 1 分钟）
#   bash scripts/preflight-release.sh --full     # 连管理端打包一起查（慢，需要 PySide6）
#
# 退出码 0 表示发布链路各环节都在预期位置。

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/lib.sh"

# 日志目录与临时目录都在 target/ 下：target/ 已被 .gitignore 覆盖，脚本中途被杀
# 也不会在仓库根留未跟踪文件（2026-12 审阅 P3）。
mkdir -p "$ROOT/target"

# 第 3 节会在仓库根下造 .preflight/（临时题库 + 打包产物），原逻辑只在跑完那一节
# 时才删。中途 Ctrl-C / 被杀就会留下未跟踪目录，`git add -A` 会把它带进提交。
# 这里统一在退出时清理；成功路径的 rm 保留（幂等）。
# 构建日志同样走 target/ 并在 trap 里清：旧版写仓库根 `.preflight-build.log`，
# 且只在成功路径 rm，失败/中断会把未跟踪文件留在仓库根（2026-12 审阅 P3）。
TMP=""
PREFLIGHT_BUILD_LOG="$ROOT/target/preflight-build.log"
cleanup_tmp() {
  [ -n "${TMP:-}" ] && rm -rf "$TMP" || true
  rm -f "$PREFLIGHT_BUILD_LOG"
}
trap cleanup_tmp EXIT

FULL=0
[ "${1:-}" = "--full" ] && FULL=1

# 可选解释器：第 3/5/7 节要用 python 生成时间窗 / 提取发布说明 / 检查版本标记。
PYTHON_EXE="$(pick_python)" || {
  echo "✗ 缺少可用的 Python 3.11+（且 uv 不可用）——第 3/5/7 节无法执行" >&2
  exit 2
}

PASS=0
FAIL=0
DESIGN_SKIP=0
ENV_SKIP=0

ok()   { echo "  ✓ $1"; PASS=$((PASS + 1)); }
bad()  { echo "  ✗ $1"; FAIL=$((FAIL + 1)); }
# 按设计跳过（非 --full 固定不跑的那些）。
skip_design() { echo "  ↷ $1（按设计跳过：非 --full 不跑，发布门禁用 --full 覆盖）"; DESIGN_SKIP=$((DESIGN_SKIP + 1)); }
# 环境不足跳过（缺依赖/工具）：CI 门禁不允许出现（见 EES_PREFLIGHT_NO_ENV_SKIP）。
skip_env() { echo "  ↷ $1（环境不足跳过：请装依赖后重跑）"; ENV_SKIP=$((ENV_SKIP + 1)); }
head_() { echo; echo "== $1 =="; }

# 可执行后缀探测：两种产物布局都要看，否则在"只有 triple 目录"的
# CI 布局下会把 Windows 的 .exe 当成不存在。
EXE=""
for cand in "$ROOT/target/release/exam-builder.exe" \
            "$ROOT"/target/*/release/exam-builder.exe; do
  [ -f "$cand" ] && EXE=".exe" && break
done

# ---------------------------------------------------------------- 1. 产物定位

head_ "1. 产物定位（release 工作流用 --target 构建）"
TRIPLE="x86_64-pc-windows-msvc"
for name in "exam-builder$EXE" "exam-client$EXE"; do
  found=""
  for cand in "target/release/$name" "target/$TRIPLE/release/$name"; do
    [ -f "$cand" ] && found="$cand" && break
  done
  if [ -z "$found" ]; then
    for d in target/*/release; do
      [ -f "$d/$name" ] && found="$d/$name" && break
    done
  fi
  [ -n "$found" ] && ok "$name 可在 $found 定位" || bad "$name 找不到（先 cargo build --release）"
done

# find_artifact 必须同时认两种布局
PY_SCRIPT="$ROOT/admin/buildtools/build_exe.py"
if [ -f "$PY_SCRIPT" ]; then
  if grep -q 'target" / "release"' "$PY_SCRIPT" \
     && grep -q 'x86_64-pc-windows-msvc' "$PY_SCRIPT"; then
    ok "build_exe.py 同时认 target/release 与 target/<triple>/release"
  else
    bad "build_exe.py 只认一种产物布局（CI 会失败）"
  fi
else
  bad "缺少 $PY_SCRIPT"
fi

# ---------------------------------------------------------------- 2. 冒烟

head_ "2. 冒烟测试"
# 统一查找：任意 target 布局都要认（Linux CI 是 target/<linux-triple>/release）
find_bin() {
  local name="$1" cand
  for cand in "target/release/$name" "target/$TRIPLE/release/$name"; do
    [ -f "$cand" ] && { echo "$cand"; return 0; }
  done
  for cand in target/*/release/"$name"; do
    [ -f "$cand" ] && { echo "$cand"; return 0; }
  done
  return 1
}
BUILDER="$(find_bin "exam-builder$EXE" || true)"
CLIENT="$(find_bin "exam-client$EXE" || true)"

if [ -n "$BUILDER" ]; then
  MASTER="$("$BUILDER" keygen 2>/dev/null)"
  [ "${#MASTER}" -eq 64 ] && ok "keygen 输出 64 位十六进制" || bad "keygen 输出长度异常"
else
  bad "找不到 exam-builder，跳过冒烟"
  MASTER=""
fi

# ---------------------------------------------------------------- 3. 端到端

head_ "3. 端到端：学生端必须零配置可解锁"
if [ -n "$BUILDER" ] && [ -n "$CLIENT" ] && [ -n "$MASTER" ]; then
  TMP="$ROOT/.preflight"
  rm -rf "$TMP"; mkdir -p "$TMP"
  # 用 Python 生成时间窗：`date -d` 是 GNU 扩展，macOS/BSD 上不存在
  # （CI 与 Windows-MSYS 恰好都是 GNU date，所以这个坑只在维护者本机暴露）。
  # 用 timezone.utc 而不是 datetime.UTC：本脚本不假设 Python 3.11。
  # 解释器统一走 scripts/lib.sh 的 pick_python（裸 `python` 在 MSYS 里可能不存在）。
  NS="$($PYTHON_EXE -c "import datetime;print((datetime.datetime.now(datetime.timezone.utc)-datetime.timedelta(hours=1)).strftime('%Y-%m-%dT%H:%M:%SZ'))" 2>/dev/null || true)"
  NE="$($PYTHON_EXE -c "import datetime;print((datetime.datetime.now(datetime.timezone.utc)+datetime.timedelta(hours=1)).strftime('%Y-%m-%dT%H:%M:%SZ'))" 2>/dev/null || true)"
  if [ -z "$NS" ] || [ -z "$NE" ]; then
    bad "无法用「$PYTHON_EXE」生成时间窗（解释器探测见脚本开头）"
  fi
  cat > "$TMP/m.json" <<JSON
{"version":2,"salt":"00112233445566778899aabbccddeeff",
 "sessions":[{"session_id":1,"start":"$NS","end":"$NE",
 "students":[2021001],"exams":[{"file":"demo/math.json","pick":2}]}]}
JSON
  # 注意：产物名不要用 default.exe —— 该名字在 MSYS(Windows) 下无法执行（退出码 127）
  EXAM_MASTER="$MASTER" "$BUILDER" build --manifest "$TMP/m.json" --banks banks/ \
    --stub "$CLIENT" --out "$TMP/pkg.exe" > "$TMP/build.log" 2>&1
  if [ $? -eq 0 ]; then
    grep -q "已内嵌密钥" "$TMP/build.log" && ok "默认打包已内嵌密钥" \
      || bad "默认打包未内嵌密钥（学生将无法零配置使用）"
  else
    bad "打包失败：$(tail -2 "$TMP/build.log" | tr '\n' ' ')"
  fi

  if [ -f "$TMP/pkg.exe" ]; then
    if "$TMP/pkg.exe" --student 2021001 --package "$TMP/pkg.exe" 2>/dev/null | grep -q "解锁成功"; then
      ok "学生零配置可解锁"
    else
      bad "学生零配置无法解锁（发布物不可用）"
    fi
    if "$TMP/pkg.exe" --student 9999999 --package "$TMP/pkg.exe" >/dev/null 2>&1; then
      bad "名单外学号竟然解锁成功"
    else
      ok "名单外学号被拒绝"
    fi
  fi
  rm -rf "$TMP"
else
  bad "缺少二进制，跳过端到端"
fi

# ---------------------------------------------------------------- 4. 管理端打包

head_ "4. 管理端打包（PyInstaller）"
if [ "$FULL" -eq 1 ]; then
  if [ -f "$ROOT/admin/.venv/Scripts/python.exe" ]; then
    VENV_PY="$ROOT/admin/.venv/Scripts/python.exe"
  elif [ -f "$ROOT/admin/.venv/bin/python" ]; then
    VENV_PY="$ROOT/admin/.venv/bin/python"
  else
    VENV_PY="$PYTHON_EXE"
  fi
  if "$VENV_PY" -c "import PySide6, PyInstaller" 2>/dev/null; then
    ok "PySide6 与 PyInstaller 可用"
    # 日志写 target/ 而不是仓库根：旧版只在成功路径 rm，build 失败/Ctrl-C 时
    # `.preflight-build.log` 会留在仓库根成为未跟踪文件（2026-12 审阅 P3）。
    # 现在由开头注册的 trap 在退出时清理（成功/失败/中断都清）。
    if "$VENV_PY" "$ROOT/admin/buildtools/build_exe.py" > "$PREFLIGHT_BUILD_LOG" 2>&1; then
      ok "build_exe.py 成功产出"
      if [ -f "$ROOT/dist/ExamAdmin/ExamAdmin$EXE" ] || [ -f "$ROOT/dist/ExamAdmin/ExamAdmin.exe" ]; then
        ok "主程序位于 dist/ExamAdmin/"
      else
        bad "主程序不在预期位置"
      fi
      if [ -f "$ROOT/dist/ExamAdmin/_internal/exam-builder$EXE" ]; then
        ok "exam-builder 作为资源内嵌"
      else
        bad "exam-builder 未内嵌（教师端无法打包）"
      fi
      # S-P2-2：发布包里的 stub 模板必须是 PLAIN（未内嵌 K_manifest）且非已打包文件。
      # build_exe 只按 mtime 挑 target 产物；verify-embed 的中间态（带 EXAM_KEYFILE）
      # 若残留，会把"所有包都解不开"的模板打进发布包。
      # 优先用包内 builder 的结构级检测（check-stub，能识破"截断旧包"当模板），
      # builder 太旧/不可用时脚本自动回退字节标记扫描。
      STUB="$ROOT/dist/ExamAdmin/stub-template$EXE"
      STUB_BUILDER="$ROOT/dist/ExamAdmin/_internal/exam-builder$EXE"
      if bash "$ROOT/scripts/check-release-hygiene.sh" --stub-only \
           --builder "$STUB_BUILDER" --stub "$STUB" >/dev/null 2>&1; then
        ok "发布包 stub 模板为 PLAIN（未内嵌 K_manifest、未打包）"
      else
        bad "发布包 stub 模板状态异常（缺失/内嵌密钥/已打包）"
      fi
    else
      bad "build_exe.py 失败：$(tail -3 "$PREFLIGHT_BUILD_LOG" | tr '\n' ' ')"
    fi
    rm -f "$PREFLIGHT_BUILD_LOG"
  else
    bad "缺少 PySide6/PyInstaller，无法检查管理端打包"
  fi
else
  skip_design "管理端打包（加 --full 启用，需要 PySide6/PyInstaller）"
fi

# ---------------------------------------------------------------- 5. Release 说明

head_ "5. Release 说明只包含当前版本"
if [ -f "$ROOT/VERSION" ] && [ -f "$ROOT/docs/release-notes.md" ]; then
  BODY="$(PYTHONIOENCODING=utf-8 $PYTHON_EXE "$ROOT/scripts/release_body.py" 2>/dev/null || true)"
  VER="$(tr -d '[:space:]' < "$ROOT/VERSION")"
  if [ -z "$BODY" ]; then
    bad "无法提取当前版本 Release 说明"
  elif printf '%s
' "$BODY" | grep -q "## 更新摘要（v${VER}）"        && [ "$(printf '%s
' "$BODY" | grep -c '^## 更新摘要（v')" = "1" ]; then
    ok "Release 说明仅包含 v${VER}"
  else
    bad "Release 说明包含历史版本或缺少当前版本"
  fi
else
  bad "缺少 VERSION 或 release-notes.md"
fi

# ---------------------------------------------------------------- 6. 版本三处一致

head_ "6. 版本文件一致（VERSION / Cargo.toml / pyproject.toml）"
V=$(tr -d '[:space:]' < "$ROOT/VERSION" 2>/dev/null || true)
CV=$(grep -m1 '^version = ' "$ROOT/Cargo.toml" 2>/dev/null | cut -d'"' -f2 || true)
PV=$(grep -m1 '^version = ' "$ROOT/admin/pyproject.toml" 2>/dev/null | cut -d'"' -f2 || true)
if [ -n "$V" ] && [ "$V" = "$CV" ] && [ "$V" = "$PV" ]; then
  ok "三处版本一致：$V"
else
  bad "版本不一致：VERSION=$V Cargo=$CV pyproject=$PV"
fi

# ---------------------------------------------------------------- 7. 版本标记只落在标记位

head_ "7. 版本标记一致（bump_version --check）"
# 发版时「全库替换版本号」会误改文档里的历史叙述（`vX.Y.Z 起`、历史发版小节、
# 审阅轮次标题）。这里机械检查所有**标记位**是否都等于 VERSION，漏改一处就红。
mkdir -p "$ROOT/target"
VMARK_LOG="$ROOT/target/version-markers.log"
if PYTHONIOENCODING=utf-8 $PYTHON_EXE "$ROOT/scripts/bump_version.py" --check >"$VMARK_LOG" 2>&1; then
  ok "版本标记一致（历史叙述未被误改）"
else
  bad "版本标记不一致：$(tail -3 "$VMARK_LOG" | tr '\n' ' ')"
fi
rm -f "$VMARK_LOG"

# ---------------------------------------------------------------- 8. 许可证合规

head_ "8. 许可证合规（Apache-2.0 分发 + PySide6 LGPL-3.0）"
# 清单必须与 admin/buildtools/build_exe.py::copy_legal_files 的强制清单一致：
# 旧版这里只查 5 个文件，build_exe 却要求 12 个（含 AppImage/字体/ring 许可），
# 结果是「预检全绿、打包缺许可证失败」。缺任何一份都发不出合规包。
for f in \
  LICENSE \
  THIRD-PARTY-NOTICES.md \
  licenses/LGPL-3.0.txt \
  licenses/GPL-3.0.txt \
  licenses/ISC.txt \
  licenses/OFL-1.1-Noto.txt \
  licenses/AppImage-runtime.txt \
  licenses/LGPL-2.1.txt \
  licenses/AppImage-musl.txt \
  licenses/AppImage-squashfuse.txt \
  licenses/AppImage-zstd.txt \
  licenses/AppImage-zlib.txt; do
  if [ -f "$ROOT/$f" ]; then ok "存在 $f"; else bad "缺少 $f（发布包必须带上）"; fi
done

# ---------------------------------------------------------------- 9. 管理端测试

head_ "9. 管理端测试"
if command -v uv >/dev/null 2>&1 && [ -d "$ROOT/admin" ]; then
  # 不用 /tmp：Windows 的 MSYS 环境可能没有 /tmp（实测会直接 no such file），
  # 写到仓库 target/ 下更稳，也不会污染系统临时目录。
  mkdir -p "$ROOT/target"
  PYTEST_LOG="$ROOT/target/preflight-pytest.log"
  if (cd "$ROOT" && bash scripts/run-admin-tests.sh >"$PYTEST_LOG" 2>&1); then
    ok "pytest 全部通过"
  else
    # 只 tail -3 时 CI 里看不到失败原因（v1.13.6 踩过：只看到两个用例名）。
    bad "pytest 失败（末 40 行见下）"
    tail -40 "$PYTEST_LOG" >&2
  fi
  rm -f "$PYTEST_LOG"
else
  # 缺 uv 时 pytest 根本没跑。旧版只 echo「跳过」就继续以「预检通过」收尾，
  # 本地用户会误以为测试也过了；现在计入跳过项，汇总行显式列出。
  skip_env "管理端测试（本机缺少 uv 或 admin/）"
fi

# ---------------------------------------------------------------- 10. 外部证书自检冒烟

# 自检逻辑的单测在 Rust 里直接调 `check_external()`，覆盖不到「CLI → 分级 → 退出码 → 文案」
# 这层；v1.6.0 就是靠手工验证的，这里固化成门禁（项数由汇总行动态统计，不要写死）。
head_ "10. 外部证书自检"
TLSCERT_LOG="$ROOT/target/preflight-tls-cert.log"
# 二进制由脚本自己定位（本地 target/release、CI 的 target/<triple>/release 都认）
if bash "$ROOT/scripts/smoke-tls-cert.sh" >"$TLSCERT_LOG" 2>&1; then
  ok "外部证书自检冒烟通过（配套/不配套/strict/IPv6）"
else
  bad "外部证书自检冒烟失败：$(tail -3 "$TLSCERT_LOG" | tr '\n' ' ')"
fi
rm -f "$TLSCERT_LOG"

# ---------------------------------------------------------------- 11. 监考页冒烟

# 监考页是唯一带**写操作**的页面（收卷/终止/批量），而 v1.8.0 的门禁里一个字都没提它：
# 路由写错、`include_str!` 路径打错、响应头丢 `no-store`、令牌鉴权被绕过，CI 都会全绿。
# 这里用纯 curl 把它钉住（项数由汇总行动态统计，不要写死）。
head_ "11. 监考页"
MONLOG="$ROOT/target/preflight-monitor.log"
if bash "$ROOT/scripts/smoke-monitor.sh" >"$MONLOG" 2>&1; then
  ok "监考页冒烟通过（页面/令牌/收卷/tls-only/弱令牌）"
else
  bad "监考页冒烟失败：$(tail -3 "$MONLOG" | tr '\n' ' ')"
fi
rm -f "$MONLOG"

# ---------------------------------------------------------------- 12. 网页考试冒烟

# v1.10.3 现场事故：地址通告失败（横幅给出 127.0.0.1 / 回环）在单测里是绿的，因为
# 断言与被测值同源。`smoke-web.sh` 现在解析横幅、断言通告地址不是回环、并用该地址
# 跑完登录/作答/交卷——这一条把「通告地址可达」变成发布门禁。
head_ "12. 网页考试冒烟"
WEBLOG="$ROOT/target/preflight-web.log"
if bash "$ROOT/scripts/smoke-web.sh" >"$WEBLOG" 2>&1; then
  ok "网页考试冒烟通过（横幅地址非回环 + 全流程）"
else
  bad "网页考试冒烟失败：$(tail -3 "$WEBLOG" | tr '\n' ' ')"
fi
rm -f "$WEBLOG"

# ---------------------------------------------------------------- 13. 前端自测

# 学生端 / 监考页前端自测（纯函数 + 契约断言）此前只在 CI 的 web-smoke 里跑，发布预检
# 不覆盖：改学生端文案、把事件接线删掉，本地 preflight 仍然全绿。这里补上。
head_ "13. 前端自测（学生端 / 监考页）"
FELOG="$ROOT/target/preflight-frontend.log"
if command -v node >/dev/null 2>&1; then
  if node "$ROOT/scripts/test-frontend.mjs" >"$FELOG" 2>&1; then
    ok "前端自测通过（纯函数 + 真实渲染契约 + 变异自测）"
  else
    bad "前端自测失败：$(tail -3 "$FELOG" | tr '\n' ' ')"
  fi
else
  bad "缺少 node，无法跑前端自测（scripts/test-frontend.mjs）"
fi
rm -f "$FELOG"

# ---------------------------------------------------------------- 14. 发布卫生

# .gitignore 红线（K_manifest/PIN/工程/答题卡）与未解决冲突标记：
# v1.13.3 的发布 ZIP 曾带着 `<<<<<<<` 冲突标记发给教师，而当时 CI/preflight/
# release 三道门都拦不住；本仓库也没有任何检查能发现「敏感输出名未忽略」。
# 统一放在 scripts/check-release-hygiene.sh，CI 与 release-gate 也会直接调用。
head_ "14. 发布卫生（敏感产物忽略 / 冲突标记）"
HYGIENE_LOG="$ROOT/target/preflight-hygiene.log"
if bash "$ROOT/scripts/check-release-hygiene.sh" >"$HYGIENE_LOG" 2>&1; then
  ok "发布卫生检查通过（.gitignore 红线 / 冲突标记）"
else
  bad "发布卫生检查失败：$(tail -3 "$HYGIENE_LOG" | tr '\n' ' ')"
fi
rm -f "$HYGIENE_LOG"

# ---------------------------------------------------------------- 汇总

echo
if [ "$FAIL" -eq 0 ]; then
  # 预期项数 = 通过项 + 按设计跳过 + 环境跳过。数量对不上说明某个检查被静默跳过了：
  # 旧版有「缺 uv 只 echo 跳过、脚本仍报通过」的假绿，这一行是兜底。
  # 非 --full：28 项通过 + 1 项按设计跳过（管理端打包）= 29 项检查；
  # --full：33 项通过、0 跳过。
  if [ "$FULL" -eq 1 ]; then EXPECTED=33; else EXPECTED=29; fi
  ACTUAL=$((PASS + DESIGN_SKIP + ENV_SKIP))
  if [ "$ACTUAL" -ne "$EXPECTED" ]; then
    echo "✗ 检查项数不匹配：预期 $EXPECTED 项，实际执行 $ACTUAL 项（有检查被静默跳过）"
    exit 1
  fi
  # 真实口径（不要再写「发布门禁要求 0 跳过」这种两义表述）：
  #   - 非 --full 固定 1 项按设计跳过（管理端打包），这是开关的语义，不是漏洞；
  #   - 「0 跳过」的真实承诺只针对**环境不足跳过**：CI 的 release-preflight 已装齐
  #     uv/PySide6/Qt 与 node，此时任何环境跳过都说明依赖没装上、有检查没跑；
  #     所以 CI 设 EES_PREFLIGHT_NO_ENV_SKIP=1，出现环境跳过直接失败。
  if [ "$ENV_SKIP" -gt 0 ] && [ "${EES_PREFLIGHT_NO_ENV_SKIP:-0}" = "1" ]; then
    echo "✗ 出现 $ENV_SKIP 项环境不足跳过（EES_PREFLIGHT_NO_ENV_SKIP=1 时不允许）：见上方 ↷ 行"
    exit 1
  fi
  if [ "$DESIGN_SKIP" -gt 0 ] || [ "$ENV_SKIP" -gt 0 ]; then
    echo "✓ 发布预检通过（$PASS 项通过；按设计跳过 $DESIGN_SKIP 项，环境跳过 $ENV_SKIP 项）"
    if [ "$DESIGN_SKIP" -gt 0 ]; then
      echo "  · 按设计跳过 = 非 --full 不含管理端打包（加 --full 可覆盖，--full 应为 0 跳过）。"
    fi
    if [ "$ENV_SKIP" -gt 0 ]; then
      echo "  · 环境跳过不计入「全过」承诺：CI 的 release-preflight 设了 EES_PREFLIGHT_NO_ENV_SKIP=1，"
      echo "    依赖装齐时应为 0；本地请装 uv/node 后重跑。"
    fi
  else
    echo "✓ 发布预检通过（$PASS 项，0 跳过）"
  fi
  exit 0
else
  echo "✗ 发布预检失败：$FAIL 项不通过（$PASS 项通过，按设计跳过 $DESIGN_SKIP 项，环境跳过 $ENV_SKIP 项）"
  exit 1
fi
