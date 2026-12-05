#!/usr/bin/env bash
# 发布/验收脚本共用的小工具。被 `source`，不要直接执行。
#
# 为什么要有这个文件（2026-12 审阅 P2/P3）：
#   - 二进制定位逻辑在仓库里重复实现了 6+ 份，每份支持的 cargo 布局不同。
#     v1.13.6 发布翻车就是「脚本只认 target/release、发布用 --target 构建」；
#     这里给出唯一实现，避免同一类缺陷再各写一份。
#   - 解释器发现也重复了 5 份：Windows 上 `python3` 可能是应用商店占位程序
#     （一执行就退出 49），`python` 可能不在 MSYS PATH。统一按
#     `python3 → python → uv run python` 探测，且**真的执行一次**才算数。
#
# 用法示例：
#   source "$ROOT/scripts/lib.sh"
#   PY="$(pick_python)" || { echo "缺少 Python 3.11+"; exit 2; }
#   BIN="$(find_release_bin exam-builder.exe)" || { echo "先 cargo build --release"; exit 1; }

# pick_python：输出可直接执行的解释器命令。
# 返回值可能是含空格的 `uv run python`，调用方按 `$PY script.py`（不加引号）展开。
pick_python() {
  local cand
  for cand in python3 python; do
    if command -v "$cand" >/dev/null 2>&1 \
      && "$cand" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
      echo "$cand"
      return 0
    fi
  done
  # uv 兜底也要**真的能跑**才算数：`uv run python` 在没有 pyproject.toml 的目录
  # （例如仓库根）会直接报错，不能因为 uv 存在就假定可用。
  if command -v uv >/dev/null 2>&1 \
    && uv run python -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
    echo "uv run python"
    return 0
  fi
  return 1
}

# find_release_bin：在两种 cargo 产物布局里定位一个可执行文件。
#   1) `target/release/<name>`            —— 默认布局（CI 的多数 job 用）
#   2) `target/<triple>/release/<name>`   —— `cargo build --target <triple>`（release.yml）
# 找到输出路径并返回 0；找不到返回 1（调用方决定报错文案）。
# 注意：调用方应先 cd 到仓库根，或自行传绝对路径；本函数按当前目录解析。
find_release_bin() {
  local name="$1" cand
  for cand in "target/release/$name" target/*/release/"$name"; do
    if [ -f "$cand" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}
