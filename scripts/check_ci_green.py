#!/usr/bin/env python3
"""发版门禁：被发版 commit 的 `ci` 工作流必须存在、已完成且全绿。

## 为什么需要它

`ci.yml` 只监听 PR 与 push main，**不监听 tag**；而 `release.yml` 的 release-gate
只是把一部分 CI 步骤在 tag 上重跑一遍（fmt/clippy/前端自测/卫生/verify-embed）。
于是过去可以出现：CI 还没跑完、CI 红了，或者该 commit 的某些 job（web-smoke /
drill / release-preflight 的 TLS/监考/网页冒烟 / linux-appimage / secret-scan /
tools-scripts）从未运行，就打个 tag 直接发布。

发布后的资产覆盖这些路径（教师 ZIP 内含 exam-server.exe、网页考试链路），所以
「CI 绿」必须是发版的前置条件，而不是事后参考。本脚本用 GitHub API 查询
**被 tag 指向的那个 commit** 的 ci 工作流结论，并交叉核对 job 级 check-runs：

1. `GET /repos/{repo}/actions/runs?head_sha={sha}`：找 `ci` 工作流运行记录；
   最新一次必须 `status=completed`、`conclusion=success`（找不到记录 = 失败）。
2. `GET /repos/{repo}/actions/runs/{run_id}/jobs`：该次运行的每个 job 都必须是
   `completed/success`（防「run 级别 success 但 job 被跳过」）。
3. `GET /repos/{repo}/commits/{sha}/check-runs`：按 job 名核对 check-run 也是
   `completed/success`（等价的 `gh api repos/$REPO/commits/$SHA/check-runs`）。

**fail-closed**：缺 token / 缺 GITHUB_REPOSITORY / API 报错 / 响应不可解析，全部
按失败处理并打印原因——不允许出现「查不到就当作通过」。

## 用法

    python3 scripts/check_ci_green.py            # commit 取 GITHUB_SHA
    python3 scripts/check_ci_green.py <sha>
    python3 scripts/check_ci_green.py --self-test  # 离线单测（不联网、不需要 token）

环境变量：`GITHUB_REPOSITORY`、`GH_TOKEN` 或 `GITHUB_TOKEN`。
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request

API_ROOT = "https://api.github.com"
WORKFLOW_NAME = "ci"
WORKFLOW_PATH_SUFFIX = ".github/workflows/ci.yml"
TIMEOUT_SECONDS = 30


class GateError(RuntimeError):
    """门禁无法判定（环境/API 异常）——必须按失败处理。"""


def _force_utf8() -> None:
    """Windows 下 Python 默认 GBK/CP1252，打印 ✓/✗ 会 UnicodeEncodeError。"""
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except (AttributeError, ValueError):
            pass


def api_get(path: str, token: str) -> dict:
    """GET GitHub API；任何异常都转成 GateError（调用方判失败）。"""
    url = f"{API_ROOT}{path}"
    request = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "EncryptedExamSystem-ci-gate",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS) as response:  # noqa: S310
            payload = json.load(response)
    except (urllib.error.URLError, OSError, ValueError) as exc:
        raise GateError(f"调用 GitHub API 失败：{url}\n  {exc}") from exc
    if not isinstance(payload, dict):
        raise GateError(f"GitHub API 返回了非对象 JSON：{url}")
    return payload


def find_ci_runs(runs: list[dict], sha: str) -> list[dict]:
    """挑出属于该 commit 的 `ci` 工作流运行（按 name 或 path 识别）。"""
    matched = []
    for run in runs:
        if not isinstance(run, dict):
            continue
        if run.get("head_sha") != sha:
            continue
        name = run.get("name") or ""
        path = run.get("path") or ""
        if name == WORKFLOW_NAME or path.endswith(WORKFLOW_PATH_SUFFIX):
            matched.append(run)
    return matched


def latest_run(runs: list[dict]) -> dict:
    """最新一次运行：先按 created_at，再按 run_number（同秒创建时仍稳定）。"""

    def key(run: dict) -> tuple[str, int]:
        return str(run.get("created_at") or ""), int(run.get("run_number") or 0)

    return max(runs, key=key)


def check_run_gate(runs: list[dict], sha: str) -> tuple[dict | None, list[str]]:
    """门禁 1：该 commit 的最新 ci 运行必须 completed/success。"""
    errors: list[str] = []
    ci_runs = find_ci_runs(runs, sha)
    if not ci_runs:
        errors.append(
            f"被发版 commit {sha} 找不到 ci 工作流运行记录——"
            "要么 CI 从未在它上面跑过，要么该 commit 根本不是 main/PR 历史的一部分。"
        )
        return None, errors
    run = latest_run(ci_runs)
    status = run.get("status")
    conclusion = run.get("conclusion")
    if status != "completed":
        errors.append(
            f"ci 工作流仍在运行（status={status}，run={run.get('html_url')}）——"
            "请等 CI 跑完、确认全绿后再打 tag。"
        )
    elif conclusion != "success":
        errors.append(
            f"ci 工作流结论不是 success（conclusion={conclusion}，run={run.get('html_url')}）——"
            "请先修复 CI，再打 tag。"
        )
    return run, errors


def check_jobs_gate(jobs: list[dict]) -> list[str]:
    """门禁 2：该次运行的每个 job 都必须 completed/success。"""
    errors: list[str] = []
    if not jobs:
        errors.append("ci 工作流运行里没有任何 job 记录，无法确认是否全绿。")
        return errors
    for job in jobs:
        if not isinstance(job, dict):
            continue
        if job.get("status") != "completed" or job.get("conclusion") != "success":
            errors.append(
                f"ci job「{job.get('name')}」不是全绿："
                f"status={job.get('status')} conclusion={job.get('conclusion')}"
            )
    return errors


def check_check_runs_gate(check_runs: list[dict], job_names: list[str]) -> list[str]:
    """门禁 3：按 job 名核对 check-run 也是 completed/success。"""
    errors: list[str] = []
    by_name: dict[str, dict] = {}
    for check_run in check_runs:
        if isinstance(check_run, dict):
            by_name.setdefault(str(check_run.get("name")), check_run)
    for name in job_names:
        check_run = by_name.get(name)
        if check_run is None:
            errors.append(f"commit 上找不到 ci job「{name}」的 check-run（可能仍在排队或从未运行）")
            continue
        if check_run.get("status") != "completed" or check_run.get("conclusion") != "success":
            errors.append(
                f"ci job「{name}」的 check-run 不是全绿："
                f"status={check_run.get('status')} conclusion={check_run.get('conclusion')}"
            )
    return errors


def run_gate(repo: str, sha: str, token: str) -> int:
    runs_payload = api_get(f"/repos/{repo}/actions/runs?head_sha={sha}&per_page=100", token)
    runs = runs_payload.get("workflow_runs")
    if not isinstance(runs, list):
        raise GateError("actions/runs 响应缺少 workflow_runs 数组")

    run, errors = check_run_gate(runs, sha)
    if errors or run is None:
        _report(errors)
        return 1
    print(
        f"✓ ci 工作流运行：status={run.get('status')} conclusion={run.get('conclusion')} "
        f"event={run.get('event')} run={run.get('html_url')}"
    )

    jobs_payload = api_get(f"/repos/{repo}/actions/runs/{run.get('id')}/jobs?per_page=100", token)
    jobs = jobs_payload.get("jobs")
    if not isinstance(jobs, list):
        raise GateError("actions/runs/{id}/jobs 响应缺少 jobs 数组")
    job_errors = check_jobs_gate(jobs)
    job_names = sorted(str(job.get("name")) for job in jobs if isinstance(job, dict))
    for job in sorted(jobs, key=lambda item: str(item.get("name"))):
        if isinstance(job, dict):
            print(f"  · job {job.get('name')}: {job.get('status')}/{job.get('conclusion')}")
    if job_errors:
        _report(job_errors)
        return 1

    checks_payload = api_get(
        f"/repos/{repo}/commits/{sha}/check-runs?per_page=100&filter=latest", token
    )
    check_runs = checks_payload.get("check_runs")
    if not isinstance(check_runs, list):
        raise GateError("commits/{sha}/check-runs 响应缺少 check_runs 数组")
    check_errors = check_check_runs_gate(check_runs, job_names)
    for check_run in sorted(check_runs, key=lambda item: str(item.get("name"))):
        if isinstance(check_run, dict) and check_run.get("name") in job_names:
            print(
                f"  · check-run {check_run.get('name')}: "
                f"{check_run.get('status')}/{check_run.get('conclusion')}"
            )
    if check_errors:
        _report(check_errors)
        return 1

    print(f"✓ 被发版 commit {sha} 的 ci 工作流全部 job 全绿（{len(job_names)} 个）")
    return 0


def _report(errors: list[str]) -> None:
    for error in errors:
        print(f"✗ {error}", file=sys.stderr)
    print(
        "\n发布已中止：请先等 CI 跑完/修复 CI，确认 main 的 ci 工作流全绿后再打 tag。\n"
        "（AGENTS §8：推送 commit 后等 CI 全绿，再 git tag；发布只重跑同一 tag，不改 tag。）",
        file=sys.stderr,
    )


def self_test() -> int:
    """离线单测：固定 JSON 夹具，覆盖通过/未完成/失败/缺 job/缺 check-run。"""
    checks = 0
    failures = 0

    def expect(condition: bool, label: str) -> None:
        nonlocal checks, failures
        checks += 1
        if not condition:
            failures += 1
            print(f"  ✗ 用例失败：{label}", file=sys.stderr)

    sha = "a" * 40
    other = "b" * 40

    def run(**overrides: object) -> dict:
        base = {
            "head_sha": sha,
            "name": "ci",
            "path": ".github/workflows/ci.yml",
            "status": "completed",
            "conclusion": "success",
            "created_at": "2026-12-01T00:00:00Z",
            "run_number": 10,
            "id": 1,
            "html_url": "https://example.invalid/run/1",
            "event": "push",
        }
        base.update(overrides)
        return base

    # 1) 找不到 ci 运行
    _, errors = check_run_gate(
        [run(head_sha=other), run(name="release", path=".github/workflows/release.yml")], sha
    )
    expect(bool(errors), "没有 ci 运行时应失败")

    # 2) CI 仍在运行
    _, errors = check_run_gate([run(status="in_progress", conclusion=None)], sha)
    expect(bool(errors) and "仍在运行" in errors[0], "CI 未完成时应失败")

    # 3) CI 红
    _, errors = check_run_gate([run(conclusion="failure")], sha)
    expect(bool(errors) and "success" in errors[0], "CI 红时应失败")

    # 4) CI 全绿；取最新一次（旧的一次红不能影响最新一次绿）
    latest, errors = check_run_gate(
        [
            run(conclusion="failure", created_at="2026-11-01T00:00:00Z", run_number=1),
            run(created_at="2026-12-01T00:00:00Z", run_number=2),
        ],
        sha,
    )
    expect(not errors and latest is not None, "最新一次 ci 绿时应通过（历史红不计）")

    # 5) job 级：全部 success 才通过
    jobs_ok = [
        {"name": "rust", "status": "completed", "conclusion": "success"},
        {"name": "admin-package", "status": "completed", "conclusion": "success"},
    ]
    expect(check_jobs_gate(jobs_ok) == [], "job 全绿应通过")
    jobs_bad = [*jobs_ok, {"name": "web-smoke", "status": "completed", "conclusion": "failure"}]
    expect(bool(check_jobs_gate(jobs_bad)), "job 红应失败")
    jobs_skipped = [
        *jobs_ok,
        {"name": "secret-scan", "status": "completed", "conclusion": "skipped"},
    ]
    expect(bool(check_jobs_gate(jobs_skipped)), "job 被 skipped 也应失败（等于没跑）")
    expect(bool(check_jobs_gate([])), "没有 job 记录应失败")

    # 6) check-run 级：按 job 名核对
    check_runs_ok = [
        {"name": "rust", "status": "completed", "conclusion": "success"},
        {"name": "admin-package", "status": "completed", "conclusion": "success"},
    ]
    expect(
        check_check_runs_gate(check_runs_ok, ["rust", "admin-package"]) == [],
        "check-run 全绿应通过",
    )
    expect(bool(check_check_runs_gate(check_runs_ok, ["rust", "web-smoke"])), "缺 check-run 应失败")
    check_runs_bad = [
        {"name": "rust", "status": "completed", "conclusion": "success"},
        {"name": "admin-package", "status": "completed", "conclusion": "failure"},
    ]
    expect(
        bool(check_check_runs_gate(check_runs_bad, ["rust", "admin-package"])), "check-run 红应失败"
    )

    # 7) find_ci_runs 过滤：其他 sha / 其他工作流不算
    expect(find_ci_runs([run(), run(head_sha=other)], sha) == [run()], "find_ci_runs 过滤错误")

    print()
    if failures:
        print(f"✗ CI 门禁脚本自测失败：{failures}/{checks} 项不通过", file=sys.stderr)
        return 1
    print(f"✓ CI 门禁脚本自测通过（{checks}/{checks} 项）")
    return 0


def main() -> int:
    _force_utf8()
    parser = argparse.ArgumentParser(description="校验被发版 commit 的 ci 工作流是否全绿")
    parser.add_argument("sha", nargs="?", help="commit SHA（默认取 GITHUB_SHA）")
    parser.add_argument("--self-test", action="store_true", help="离线单测（不联网）")
    args = parser.parse_args()
    if args.self_test:
        return self_test()

    repo = os.environ.get("GITHUB_REPOSITORY", "").strip()
    sha = (args.sha or os.environ.get("GITHUB_SHA", "")).strip()
    token = (os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN") or "").strip()
    missing = [
        name
        for name, value in (
            ("GITHUB_REPOSITORY", repo),
            ("GITHUB_SHA（或命令行参数 sha）", sha),
            ("GH_TOKEN / GITHUB_TOKEN", token),
        )
        if not value
    ]
    if missing:
        print(f"✗ 环境异常，无法校验 CI 结论：缺少 {', '.join(missing)}", file=sys.stderr)
        print("  门禁必须失败而不是假装通过：请在 token/环境变量齐全后重跑。", file=sys.stderr)
        return 1
    try:
        return run_gate(repo, sha, token)
    except GateError as exc:
        print(f"✗ {exc}", file=sys.stderr)
        print("  门禁无法判定 = 失败（fail-closed），不允许带着未知状态发版。", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
