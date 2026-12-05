#!/usr/bin/env bash
# 发版改版本号：只改标记位，不碰历史叙述（实现见 scripts/bump_version.py）。
#
# 用法：
#   bash scripts/bump-version.sh 1.4.8          # 改到 1.4.8
#   bash scripts/bump-version.sh 1.4.8 --dry-run
#   bash scripts/bump-version.sh --check        # 发布预检 / CI 用
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/lib.sh"

# 挑一个**真的能跑**的解释器（统一实现见 scripts/lib.sh：Windows 上 python3
# 常被应用商店占位程序劫持，python 可能不在 MSYS PATH）。
PY="$(pick_python)" || {
  echo "缺少可用的 Python 3.11+（项目要求 ≥3.11，见 admin/pyproject.toml）"
  exit 2
}

exec "$PY" "$ROOT/scripts/bump_version.py" "$@"
