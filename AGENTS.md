# AGENTS.md — AI / 自动化代理在本仓库的工作规则

> **本文件是强制性的。** 任何在本仓库工作的 AI 代理（以及人类贡献者）都必须遵守。
> 违反标注 **MUST / MUST NOT** 的条目，其改动一律视为不可合并。
>
> 若本文件与用户当轮的明确指令冲突，**以用户指令为准**，但必须在回复中说明冲突点与影响。

---

## 0. 开工前必读

按顺序读完再动手，不要凭印象改代码：

1. `README.md` —— 项目定位与能力边界
2. `docs/保密考试系统_架构与实施方案.md` —— 设计取舍
3. 本文件
4. 你要改的那个模块的现有注释 —— **本仓库的注释记录了大量踩坑历史，改之前先读懂"为什么这样写"**

---

## 1. 工作流：先方案，后执行

- 用户说「**审阅 / review / 看看有什么问题**」时：**只审阅**，输出问题清单与方案，**MUST NOT** 直接改代码。
- 修复前 MUST 给出方案（含取舍与替代方案），得到明确「执行」后再动手。
- 用户说「**在推进工程进度前停下**」时：完成当前修复即停，**MUST NOT** 顺手加新功能。
- 一次提交只做一件事。**MUST NOT** 把重构、格式化、功能、修复混在一个提交里。
- **MUST NOT** force-push `main`；**MUST NOT** 改写已发布 tag 的历史。

---

## 2. 提交前必须全绿（MUST）

任何一项失败都**不得**提交、不得打 tag：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                     # 必须全部通过
bash scripts/run-admin-tests.sh            # 必须全部通过（Windows 上按 JUnit 结论，避免 Qt teardown 127/139 误判；v1.13.4 起断言用例数/跳过数基线）
(cd admin && uv run ruff check . && uv run ruff format --check .)
uv run --project admin ruff check scripts  # scripts/ 静态检查，与 CI 对齐
bash scripts/check-release-hygiene.sh      # 全仓合并冲突标记 / 敏感输出名（stub 密钥状态用 --stub-only --stub <path>；新 builder 会自动加 --require-capture-guard；发布链已内置调用）
node scripts/test-frontend.mjs             # 前端契约 + node --check + 变异自测
bash scripts/verify-embed.sh               # 全过
bash scripts/preflight-release.sh          # 全过
```

提交信息里 MUST 写明实际跑过的验证与结果。**MUST NOT** 声称"应该没问题"。

**提交前 MUST 用 `git show --stat HEAD` 核对"声称改过的文件"是否真的在提交里**。
> 真实教训：v0.1.18 的提交信息写着"调用处 300→60"，但那次替换其实改在了
> `timegate.rs` 的测试里，真正的调用方 `workflow.rs` 一处没动——直到两轮后
> 才被发现。凡在回复或提交信息里提到"改了某个文件/某一行"，提交后 MUST
> 跑一次 `git show --stat HEAD` 并核对文件名清单。

---

## 3. 测试规则（MUST）

- 修 bug MUST 附带**能复现该 bug 的回归测试**。正确顺序：先写出失败的测试 → 确认它确实失败 → 再修 → 确认转绿。
- 测试 MUST 断言**用户可见行为**，不能只断言内部数据结构。
  > 反例（真实教训）：场次保存后界面勾选消失，而只断言 `state.sessions[0].exams` 的用例一直是绿的。
- 涉及 Qt 的测试 MUST 以 `pytest.importorskip("PySide6")` 开头：CI 已安装 PySide6
  并以 `QT_QPA_PLATFORM=offscreen` 真实运行，但缺 GUI 依赖的环境（如精简容器）
  应能跳过而不是整批失败。
- 涉及信号联动的 UI bug，测试 MUST 复刻真实接线（如 `tab.changed.connect(refresh_choices)`），否则复现不出来。
- **MUST NOT** 为了让测试通过而放宽断言、删除用例、跳过测试。
- 测试写磁盘时 **MUST NOT** 用 `std::env::temp_dir()`（本机 MSYS 下指向 `/tmp`，原生进程写不进去）；用 `target/` 下的目录。

---

## 4. 验证规则（MUST）

- **MUST NOT 用屏幕截图验证 GUI**。DPI 缩放与多显示器会给出完全错误的结论（本项目已因此误判 3 次，把"布局正常"看成"被裁切"）。
  必须用程序自报：
  | 对象 | 手段 |
  |---|---|
  | 管理端界面 | `ExamAdmin.exe --dump-ui <dir>`（自绘 PNG + `info.json`） |
  | 学生端弹窗/布局 | **debug 构建** + `EES_DEBUG_LAYOUT=<file>` |
  | 学生端题号卡 | **debug 构建** + `EES_NAV_JUMP=<n>` + `EES_DEBUG_NAV=<file>` |
  | 管理端弹窗是否存在 | 枚举进程可见顶层窗口数（主窗口 + 对话框 = 2）；**注意带 owner 的对话框也算** |

- 验收对象 MUST 是**发布包**（从 GitHub Release 下载的那份），不能只测本地源码构建。
- 学生端 GUI 验证前 MUST 先删 `%LOCALAPPDATA%\ExamSystem\skip_welcome`，否则欢迎弹窗不出现。
- 布局类结论 MUST 用具体数值（rect 坐标、`contains`、`center_offset`）支撑，不能写"看起来正常"。

---

## 5. 安全红线（MUST NOT）

- **MUST NOT** 把 master 密钥、`kf.txt`、真实题库、学生名册提交入库。
  `.gitignore` 已覆盖 `kf.txt` / `m[0-9].json` / `*.key` / `bank*.json` / `examadm-*/`，以及原子保存留下的 `*.eesproj.bak` / `*.eekey.bak` / `*.kmanifest.bak`（同为含答案/密钥的敏感副本）；发布链/预检的仓库根临时产物 `.preflight-build.log` / `_smoke/` / `body.md` / `live.json` / `verify-release/` 也在忽略清单里。
- master **MUST** 只通过环境变量 `EXAM_MASTER` 传给子进程；**MUST NOT** 出现在命令行参数（进程列表可见）、子进程输出或**日志**里。日志输出 MUST 经过打码。
  - 教师需要保存 master 时，**唯一**允许的导出方式是「复制主密钥」按钮 → 剪贴板
    （教师主动操作，内容不落盘）。MUST NOT 为了"方便"再把它打进日志或写进文件。
- **MUST NOT** 让标准答案进入 `Paper` / `PaperItem`。类型层面已保证（这两个结构没有 `answer` 字段），不要为了方便加回去。
- 写临时题库文件时 **MUST** 剥掉 `answer`，并在打包结束（成功/失败/取消）后删除临时目录。
- **MUST NOT** 引入"可由包内配置指定时间源"的能力（`time_sources` 曾因此被删除）：那等于给时间门禁开后门。
- **MUST NOT** 在 release 构建里保留可用的调试开关。所有 `EES_*` 环境变量 MUST 经 `diag_env` / `diag_path`（`#[cfg(debug_assertions)]`）访问。
- 包内解析出的参数都是**不可信输入**（KDF 参数、salt、偏移、长度），MUST 先校验范围/边界再用，**MUST NOT** 出现可 panic 的路径。

---

## 6. 必须保持的不变量（MUST）

| 不变量 | 位置 |
|---|---|
| 时间门禁在派生入场密钥**之前** | `client/src/workflow.rs::unlock` 的步骤顺序 |
| 同 `(student_id, session_id, salt)` 必得同一份试卷 | `common/src/picker.rs`，改动需保持 `GOLDEN_FP` 或显式说明 |
| 试卷指纹 = 学号 + 场次 + 每大题 `exam_id`（及 `part_id`）+ 题目 id；**不含题干/分值/title** | 改这些标识会让已发试卷指纹失效 |
| `VERSION` 是唯一版本来源，三处同步 | `VERSION` / `Cargo.toml` / `admin/pyproject.toml`；两个锁文件（`Cargo.lock` / `admin/uv.lock`）与文档里的版本标记由 `scripts/bump-version.sh` 派生 |
| 对外文案唯一来源 | `branding.json`（Rust `include_str!`，Python 运行时读） |
| Python 与 Rust 的校验规则一致 | `ProjectState.validate()` ↔ `validate_sessions_impl()` |
| `admin/app/core/` 不依赖 Qt | 核心逻辑可脱离 GUI 独立测试 |
| 时间必须带显式时区 | 两端都拒绝无偏移时间（会被当成 UTC，静默偏移 8 小时） |
| 同一学生不得同时出现在重叠场次 | Rust `check_student_overlap` + Python `_check_student_overlap` |
| 答题卡 `qids`/`answers` 等长同序，且绑定试卷指纹 | `common/src/answer_sheet.rs`（改格式需同时改客户端与 builder 校验） |
| 调用外部进程必须显式 `encoding="utf-8"` | 中文 Windows 默认 GBK；解码失败发生在读取线程里、不会抛给调用方，只会得到空输出 |

---

## 7. 代码风格

**Rust**
- `rustfmt` 默认格式；`clippy -D warnings` 必须干净。
- 错误用 `anyhow`（应用层）/ `thiserror`（库层）。**MUST NOT** 对用户输入 `unwrap()`。
- 注释写**为什么**，不写"是什么"。踩过的坑要写进注释（本仓库已有大量先例）。

**Python**
- `ruff`，行宽 100，`select = ["E","F","I","UP","B"]`。
- `app/core/` MUST 保持 Qt-free；GUI 相关只能放 `app/ui/`。
- 用户可见的报错 MUST 说明"发生了什么 + 怎么办"，不能只抛原始异常。

**通用**
- 中文注释与中文提交信息；技术术语保留英文原文。
- 注释里不要写会过期的数字（如版本号、测试数量）；必需时用占位或从源头读取。

---

## 7.5 平台相关（MUST）

- 跨语言边界（Python 调 Rust/子进程）MUST 显式 `encoding="utf-8"`；**MUST NOT** 依赖
  `locale.getpreferredencoding()`。真实事故：v0.3.1 收卷页因此把"解密成功"显示成"无输出"。
- CI MUST 至少有一个 **Windows** job 跑完整测试（`admin-package` 已包含）；
  ubuntu 上的 UTF-8 locale 永远暴露不了 GBK 类问题。

## 7.6 交互约定（MUST）

- 可调值控件 MUST 用 `app/ui/widgets.py` 的 `NoWheelComboBox` / `NoWheelSpinBox` / `NoWheelDateTimeEdit`；
  页签栏 MUST 用 `NoWheelTabBar`。Qt 6 下这些控件**无焦点也响应滚轮**，且会吞掉事件让页面不滚。
- 勾选框 MUST 用 `make_checkbox()`（`CompactCheckBox`）：Windows 11 样式下整行都是点击区，
  不限宽就会「点说明文字 = 切换状态」。长说明放 `setToolTip()`，不要写进控件文案。
- 危险方向的状态切换（关闭加密、放开回看、启用 PIN、清空大题）MUST 有二次确认，
  且确认 MUST 挂在 `clicked`（用户动作）而不是 `toggled`（程序化赋值也会触发）。
- 新增控件后 MUST 同时更新 `tests/test_ui_widgets.py` 的两层守护：五个 Tab 的控件树断言 + 整个 `app/ui` 的 AST 扫描（含对话框）。

## 8. 提交与发布

- 提交身份：`Albusriddle <albusriddle@foxmail.com>`。
- 提交信息：中文，首行 `type(scope): 摘要`（type ∈ feat/fix/docs/test/chore/refactor/perf），正文写**根因**、**方案**、**验证结果**。
- 发布流程：
  1. 先在 `docs/release-notes.md` 写好新版本的 `## 更新摘要（vX.Y.Z）` 小节，再跑
     `bash scripts/bump-version.sh <版本>`——它同步 **5 个版本文件**（`VERSION` / `Cargo.toml` /
     `admin/pyproject.toml` / `admin/uv.lock` / `Cargo.lock`）与 **12 个标记文件里的 16 处标记位**
     （各文档「适用版本 / 当前版本 / 基线小节」），历史叙述不会被改；
     一致性由发布预检第 7 步的 `bump_version --check` 把关（**以脚本打印的「17 个文件」为准**，
     新增标记文件时不要手改这里的数字口径）
  2. 全量验证全绿，并**推送 commit 后等 CI 全绿**（尤其是 Windows 的 admin-package job）
  3. `git tag v<版本>` 并推送 tag（`release-gate` 会先校验该 commit 的 CI 全部 job 成功，红则拒绝发布）
  4. 等 `release` 工作流完成，**核对资产齐全**（`ExamAdmin-v<版本>-windows.zip` + `exam-builder.exe` +
     `stub-template.exe` + `SHA256SUMS.txt`，共 4 件；发布说明与架构文档同口径）
- 只改文档时 **不需要** 发新版本，直接提交推送即可。

---

## 9. 禁止事项速查

| 禁止 | 原因 |
|---|---|
| 提交密钥/真题/名册 | 公开仓库，永久泄漏 |
| 用截图判断 GUI 布局 | DPI 下结论不可靠，已误判多次 |
| 只断言模型、不断言界面 | 会出现"数据对、界面错"的绿测试 |
| 在 `admin/app/core/` import Qt | 核心逻辑要保持可独立测试（CI 现在装了 Qt，但分层不能破） |
| 在 release 里留 `EES_*` 开关 | 把测试钩子发给学生 |
| 允许包内自定义时间源 | 时间门禁后门 |
| 用字符串比较时间 | 跨时区会判错 |
| 把 `exam_id` 直接拼进文件路径 | 路径穿越（已发生过） |
| 无上限使用包内的 KDF 参数 | 数 TB 内存分配 → abort |
| 未经确认改写已发布 tag | 破坏他人已下载的包 |

---

## 10. 交付回复的格式要求

完成一轮工作后，回复 MUST 包含：

1. **做了什么**（对应问题编号）
2. **根因**（不是"改了哪里"，而是"为什么会坏"）
3. **验证证据**（实际命令 + 实际输出，或矩形数值）
4. **仍未解决的**（如实列出，不要粉饰）

**MUST NOT** 使用"应该可以""理论上没问题"这类无证据表述。
