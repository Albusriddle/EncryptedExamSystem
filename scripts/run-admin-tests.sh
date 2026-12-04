#!/usr/bin/env bash
# 运行管理端 pytest，并按 JUnit 结论判定真实结果。
#
# ## 为什么不能只看退出码
#
# Windows + PySide6 在解释器退出阶段会崩（本机 offscreen 退出码 127、CI 上原生
# 平台退出码 1；N-5 实测还有 0xC0000409），但用例本身已经全部跑完。若按退出码
# 判失败，每次提交都红；但若只看退出码 0，则「依赖缺失导致整批 skip」也会全绿
# ——Qt 用例全部以 `pytest.importorskip("PySide6")` 开头，装不上 PySide6 时
# 576 个用例可以 skip 掉一大半而 pytest 正常退出 0。这正是 P2-4 的假绿。
#
# ## 三层判定
#
# 1. 不管 pytest 退出码，先按 JUnit 核对：tests ≥ 基线（默认 576）、
#    skipped ≤ 基线（默认 9）、failures/errors = 0。依赖回退导致 UI 用例整批
#    skip 时 skipped 会远超 9 → 直接红。
# 2. JUnit 全部通过、但退出码非 0 → 视为已知 Qt teardown 崩溃，打印警告后按
#    成功处理（不再只认 127/139，换 runner/Python 版本也不会误判）。
# 3. 缺 JUnit（Linux offscreen 下 conftest 用 os._exit 跳过 teardown，可能赶在
#    junitxml 落盘之前退出）：退出码非 0 时**不猜测**，直接失败；退出码 0 时用
#    `pytest --collect-only` 的采集数兜底（依赖缺失时 importorskip 会让采集数
#    明显下降），并显式打印「skipped 基线未核对」。
#
# ## 基线
#
# 基线常量放在脚本里（新增合法用例时上调 MIN_TESTS，不要靠放宽断言变绿）；
# 也可用环境变量临时覆盖：EES_ADMIN_MIN_TESTS / EES_ADMIN_MAX_SKIPPED。
# 传额外 pytest 参数（-k/--lf 等局部调试）时只查 failures/errors 与 tests>0，
# 不做数量基线——发布/CI 必须不带参数跑全量。
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/admin" || exit 1
mkdir -p "$ROOT/target"
LOG="$ROOT/target/ees-admin-pytest-$RANDOM.log"
XML="$ROOT/target/ees-admin-junit-$RANDOM.xml"
rm -f "$LOG" "$XML"

MIN_TESTS="${EES_ADMIN_MIN_TESTS:-576}"
MAX_SKIPPED="${EES_ADMIN_MAX_SKIPPED:-9}"
FILTERED=0
[ "$#" -gt 0 ] && FILTERED=1

# 解析 JUnit / 兜底统计都要 Python。Windows 上 python3 常被应用商店占位程序
# 劫持，所以按 python3 → python → uv run python 的顺序挑一个能跑的。
pick_python() {
  local cand
  for cand in python3 python; do
    if command -v "$cand" >/dev/null 2>&1 \
      && "$cand" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
      echo "$cand"
      return 0
    fi
  done
  if command -v uv >/dev/null 2>&1; then
    echo "uv run python"
    return 0
  fi
  return 1
}
PY="$(pick_python)" || {
  echo "✗ 缺少可用的 Python 3.11+（且 uv 不可用），无法解析 pytest 结果" >&2
  exit 2
}

# PYTHONUNBUFFERED：conftest 在 offscreen 下用 os._exit 跳过 Qt teardown，
# 缓冲的 stdout 会一起丢掉——CI 里出现过「pytest 失败但日志空白」。
set +e
PYTHONUNBUFFERED=1 QT_QPA_PLATFORM=offscreen uv run pytest -q --junitxml="$XML" "$@" >"$LOG" 2>&1
code=$?
set -e
cat "$LOG"

# ---- 1) JUnit 判定（XML 存在时，无论退出码都先判）----
if [ -f "$XML" ]; then
  if [ "$FILTERED" -eq 1 ]; then
    echo "⚠ 传入了 pytest 过滤参数：只查 failures/errors，跳过数量/跳过数基线（仅局部调试）"
    JUNIT_MIN=1
    JUNIT_MAX=999999
  else
    JUNIT_MIN="$MIN_TESTS"
    JUNIT_MAX="$MAX_SKIPPED"
  fi
  if PYTHONIOENCODING=utf-8 $PY - "$XML" "$JUNIT_MIN" "$JUNIT_MAX" <<'PY'; then
import sys
import xml.etree.ElementTree as ET

path, min_tests, max_skipped = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
try:
    root = ET.parse(path).getroot()
except Exception as exc:  # 残缺/空 XML 一律视为失败，不能当"没问题"
    print(f"✗ 无法解析 JUnit XML：{exc}", file=sys.stderr)
    raise SystemExit(1)
suites = root.findall("testsuite") if root.tag == "testsuites" else [root]
tests = sum(int(s.attrib.get("tests", "0")) for s in suites)
failures = sum(int(s.attrib.get("failures", "0")) for s in suites)
errors = sum(int(s.attrib.get("errors", "0")) for s in suites)
# skipped 优先取 testsuite 属性；有的 pytest 版本只写 <skipped/> 子元素，两种都数。
skipped = sum(int(s.attrib.get("skipped", "0")) for s in suites)
if skipped == 0:
    skipped = sum(1 for case in root.iter("testcase") for _ in case.findall("skipped"))
print(f"pytest JUnit: tests={tests} failures={failures} errors={errors} skipped={skipped}")
if failures or errors:
    # 只打印汇总时 CI 里看不到是哪一个用例：JUnit 有 testcase 名称，失败时
    # 逐个列出（含 classname::name），避免下一轮还要翻 XML/重跑。
    named = False
    for case in root.iter("testcase"):
        if case.find("failure") is not None or case.find("error") is not None:
            named = True
            print(
                f"  ✗ {case.attrib.get('classname', '')}::{case.attrib.get('name', '')}",
                file=sys.stderr,
            )
    if not named:
        # 某些 pytest/插件组合会把失败记在 testsuite 属性上、testcase 里没有
        # failure 子节点；这种情况必须把原始 XML 打出来，不能只报数字。
        print("  JUnit XML 无失败 testcase 节点，原始片段：", file=sys.stderr)
        try:
            print(open(path, encoding="utf-8", errors="replace").read()[:6000], file=sys.stderr)
        except OSError as exc:
            print(f"  读取 JUnit 失败：{exc}", file=sys.stderr)
    print(f"✗ 有用例失败/错误（failures={failures} errors={errors}）", file=sys.stderr)
    raise SystemExit(1)
if tests < min_tests:
    print(
        f"✗ 用例数 {tests} < 基线 {min_tests}：测试被删，或依赖安装回退导致整批 skip/收集失败",
        file=sys.stderr,
    )
    raise SystemExit(1)
if skipped > max_skipped:
    print(
        f"✗ 跳过数 {skipped} > 基线 {max_skipped}："
        "很可能是依赖（PySide6 等）缺失导致整批 skip，等于 UI 没测",
        file=sys.stderr,
    )
    raise SystemExit(1)
print(f"✓ 数量基线通过：tests={tests} ≥ {min_tests}，skipped={skipped} ≤ {max_skipped}")
PY
    :
  else
    echo "✗ JUnit 判定未通过（见上）" >&2
    exit 1
  fi
elif [ "$code" -ne 0 ]; then
  # 没有 XML 又非 0 退出：可能是真实失败、也可能是崩溃。无法区分就不能放过。
  echo "✗ pytest 退出码 $code，且没有生成 JUnit XML，无法区分真实失败与 teardown 崩溃" >&2
  exit "$code"
else
  # 退出码 0 但没有 XML（Linux offscreen 的 os._exit 抢在写盘前）。
  # 用 collect-only 的数量兜底：依赖缺失时 importorskip 会让采集数明显下降。
  if [ "$FILTERED" -eq 1 ]; then
    echo "⚠ 过滤运行且未生成 JUnit：跳过数量基线断言（仅局部调试）"
  else
    COLLECT_LOG="$ROOT/target/ees-admin-collect-$RANDOM.log"
    set +e
    QT_QPA_PLATFORM=offscreen uv run pytest -q --collect-only >"$COLLECT_LOG" 2>&1
    collect_code=$?
    set -e
    collected="$(grep -Eo '[0-9]+ tests? collected' "$COLLECT_LOG" | tail -1 | grep -Eo '^[0-9]+' || true)"
    if [ "$collect_code" -ne 0 ] || [ -z "$collected" ]; then
      tail -20 "$COLLECT_LOG" >&2
      rm -f "$COLLECT_LOG"
      echo "✗ 未生成 JUnit，且 collect-only 失败/无法解析用例数，无法核对基线" >&2
      exit 1
    fi
    rm -f "$COLLECT_LOG"
    if [ "$collected" -lt "$MIN_TESTS" ]; then
      echo "✗ 采集用例数 $collected < 基线 $MIN_TESTS（依赖缺失导致整批 skip？）" >&2
      exit 1
    fi
    echo "⚠ 本平台未生成 JUnit（Qt teardown 在写盘前退出）：已用 collect-only 核对用例数"
    echo "  $collected ≥ $MIN_TESTS，但 skipped 基线未核对；发布门禁以能落 JUnit 的 job 为准。"
  fi
fi

# ---- 2) 退出码判定：JUnit 已证明全部通过时，非 0 只可能是已知 teardown 崩溃 ----
if [ "$code" -eq 0 ]; then
  exit 0
fi
echo "⚠ pytest 退出码 $code，但 JUnit 已证明用例全部通过且数量达标；按已知 Qt teardown 崩溃处理"
exit 0
