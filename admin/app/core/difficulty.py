"""平均难度区间的可行性校验（Qt-free）。

难度口径（v0.7.0 起）：
- `1..255` 才是有效难度；
- `0` 与 `None` 一律视为**未标注**（旧题库里 0 曾被用作"多选"标记）。
设置区间的题库必须所有题都标注了 1..255 的难度。

## 性能上限（为什么需要）

旧实现用 Python 大整数位集 DP，复杂度约 `O(n·k·k·difficulty/字长)`，没有
操作数上限。实测 2 个 2000 题题库 + "难度区间 + 抽全部"时，单次
`ProjectState.validate()` 要 6–15 秒；而一次配置变更会触发 2–3 次 validate，
界面直接冻结几十秒（R32 复现）。

现在分三层：
1. **滑动窗口快速判定**：把难度排序后取窗口和为 k 的连续子数组，只要有一个
   窗口的均值落在区间内，就**必然存在**可行子集（窗口本身就是子集）→ 直接返回；
2. 规模不大时跑**精确**位集 DP（与旧行为完全一致）；
3. 规模超过操作数上限时退化为**滑动窗口近似**（与 Rust `picker::window_fallback`
   同一算法族）：找不到窗口就判不可行。这保证 Python 不会因校验而冻结，
   也不会出现"Python 说可行、builder 却说不可行"的相反漂移。
"""

from __future__ import annotations

import math

from app.core.models import ExamBank

#: 精确 DP 的操作数上限（估算值 = n·k·(hi_sum/64+1)）。
#: 实测 1.5e8 时单次约 0.1–0.2 秒；超过就退化为滑动窗口近似。
DP_OPS_LIMIT = 150_000_000


def _window_feasible(sorted_diffs: list[int], k: int, lo_sum: int, hi_sum: int) -> bool:
    """排序后是否存在长度为 k 的连续窗口，其和在 [lo_sum, hi_sum] 内。"""
    if k <= 0 or k > len(sorted_diffs):
        return False
    total = sum(sorted_diffs[:k])
    if lo_sum <= total <= hi_sum:
        return True
    for i in range(k, len(sorted_diffs)):
        total += sorted_diffs[i] - sorted_diffs[i - k]
        if lo_sum <= total <= hi_sum:
            return True
    return False


def _dp_ops_estimate(n: int, k: int, hi_sum: int) -> int:
    return n * k * (hi_sum // 64 + 1)


def feasible_average(diffs: list[int], k: int, lo: int, hi: int) -> bool:
    """是否存在 k 个难度的平均值落在 [lo, hi]。

    只看 min/max 会放过 {1,3} 抽 1 题、区间 2–2 这种"区间在范围内但没有
    任何子集能达到"的情况——那种配置会让学生在考场解锁时失败。
    因此优先做精确判定；规模过大时按模块注释退化为滑动窗口近似，绝不冻结 UI。
    """
    if k <= 0 or k > len(diffs):
        return False
    lo_sum = math.ceil(k * lo)
    hi_sum = math.floor(k * hi)
    if lo_sum > hi_sum:
        return False

    ordered = sorted(int(d) for d in diffs)
    # 快速路径：窗口本身就是合法子集，命中即可直接返回，省掉整张 DP。
    if _window_feasible(ordered, k, lo_sum, hi_sum):
        return True
    if _dp_ops_estimate(len(diffs), k, hi_sum) > DP_OPS_LIMIT:
        # 近似分支：与 Rust window_fallback 一样只认"排序后连续窗口"。
        return False

    dp = [0] * (k + 1)
    dp[0] = 1
    for d in ordered:
        for j in range(k, 0, -1):
            dp[j] |= dp[j - 1] << d
    mask = ((1 << (hi_sum + 1)) - 1) ^ ((1 << lo_sum) - 1)
    return bool(dp[k] & mask)


def uses_fallback(diffs: list[int], k: int, lo: int, hi: int) -> bool:
    """该次校验是否会走「规模过大 → 滑动窗口近似」分支（供 UI 提示用）。"""
    if k <= 0 or k > len(diffs):
        return False
    lo_sum = math.ceil(k * lo)
    hi_sum = math.floor(k * hi)
    if lo_sum > hi_sum:
        return False
    ordered = sorted(int(d) for d in diffs)
    if _window_feasible(ordered, k, lo_sum, hi_sum):
        return False
    return _dp_ops_estimate(len(diffs), k, hi_sum) > DP_OPS_LIMIT


def check_difficulty_range(bank: ExamBank, pick: int, lo: int, hi: int) -> list[str]:
    """返回问题列表（空 = 可以按这个区间抽题）。"""
    problems: list[str] = []
    if not (1 <= lo <= hi <= 255):
        problems.append(f"平均难度区间 {lo}–{hi} 不合法（应为 1–255 且最小值 ≤ 最大值）")
        return problems
    if pick < 1:
        problems.append("抽题数必须 ≥ 1")
        return problems
    if pick > len(bank.questions):
        problems.append(f"抽题数 {pick} 超过题量 {len(bank.questions)}")
        return problems

    missing = [q.id for q in bank.questions if not q.difficulty]
    if missing:
        sample = "、".join(missing[:5])
        more = "…" if len(missing) > 5 else ""
        problems.append(
            f"题库「{bank.title}」有 {len(missing)} 道题未标注难度（{sample}{more}），"
            "无法按平均难度抽题；请补全 difficulty（1–255）或取消该题的难度限制"
        )
        return problems

    diffs = [int(q.difficulty) for q in bank.questions if q.difficulty]
    if not feasible_average(diffs, pick, lo, hi):
        vals = sorted(diffs)
        min_mean = sum(vals[:pick]) / pick
        max_mean = sum(vals[-pick:]) / pick
        approx = (
            "（题库规模较大，已用滑动窗口近似判定；如需精确校验请减小抽题数或缩小难度区间）"
            if uses_fallback(diffs, pick, lo, hi)
            else ""
        )
        problems.append(
            f"题库「{bank.title}」抽 {pick} 题的可达平均难度为 "
            f"{min_mean:.2f}–{max_mean:.2f}，你设置的 {lo}–{hi} 无法满足"
            "（该区间内没有可行的题目组合）" + approx
        )
    return problems
