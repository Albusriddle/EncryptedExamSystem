# 保密考试系统（EncryptedExamSystem）

> 面向校内闭卷 / 随堂考试的离线加密考试系统：教师在管理端编排题库与场次，生成一个自带加密数据的
> 学生端程序；学生在断网环境作答，答题卡加密落盘；教师收卷、校验、判分、导出成绩。
>
> 定位是**「防误操作 + 现场监考」**，不是密码学意义上的强防作弊系统——它挡不住有合法学号的
> 学生解出本场题干（见 R-01）。防什么、不防什么见 [安全边界与威胁模型](docs/安全边界与威胁模型.md)；
> 已经明确接受、且**没有**修复的风险见 [风险接受记录](docs/风险接受记录.md)。
> **不要把它宣传成「防作弊系统」**：本系统失效的正是作弊面（同场题干可解），不是机密性。
> 需要**题干保密 / 防伪造答题卡 / 可举证提交**时请用**网页模式**（学生不拿考试包，服务端封存答题卡并写收据）；坚持离线模式则按 R-01～R-04 接受相应边界。
>
> 当前版本：**1.13.7**（已发布；`VERSION` / `Cargo.toml` / `admin/pyproject.toml` 三处一致；锁文件与各文档
> 「适用版本」标记由 `scripts/bump-version.sh` 派生）。

| 组件 | 技术形态 | 职责 |
|---|---|---|
| `ExamAdmin` | Python + PySide6 | 教师端图形界面：题库、学生与班级、场次、打包、收卷判分、审计 |
| `exam-builder` | Rust CLI | 打包、校验包、校验答题卡、导出 PIN 表、考后查看原卷 |
| `exam-client` | Rust + egui 单文件程序；Windows exe / Linux ELF、AppImage | 桌面学生端：学号（可选 PIN）登录、网络时间门禁、离线作答、答题卡落盘 |
| `exam-server` | Rust 内置 HTTP/1.1 + TLS | 网页作答服务端：登录 / 取卷 / 每次保存即加密落盘 / 交卷 / 自动收卷，并带**监考页** |

> 教师包提供学生端模板（Windows `stub-template.exe`，Linux 视构建方式提供 ELF 或 AppImage 模板）。
> 学生拿到的是 `exam-builder` 生成的考试包，不是模板本身。
>
> 文档在 `docs/` 下（本文链接带 `docs/` 前缀），`docs/` 内各文档互为同级；另有开发用的题库质检
> skill 位于 `.agents/skills/question-bank-qc/`（不随发布包分发）。

---

## 1. 主要能力

### 1.1 题型与判分

支持七种题型：

| `type` | 名称 | 学生端作答方式 | 自动判分 |
|---|---|---|---|
| `single` | 单选 | 选项按钮，单选 | ✅ |
| `multiple` | 多选 | 选项按钮，多选 | ✅（集合比较，顺序无关） |
| `judge` | 判断 | 选项按钮 | ✅ |
| `fill` | 填空（旧称补全） | 按占位符逐空输入 | ✅（可选「按项给分」） |
| `fix` | 改错 | 按行号逐条改正 | ✅（可选「按项给分」） |
| `essay` | 问答 | 多行文本框；桌面端 **5000 字符上限**（v1.13.4 起计数显示 `N/5000`、到上限提示「超出部分不会保存」，**不再静默截断**；网页端为服务端单题 1 MiB 上限，差异见[学生端交互规格](docs/学生端交互规格.md) §5） | ❌ 人工给分 |
| `code` | 代码简答 | 等宽多行编辑器 + 行号 + 语法高亮 | ❌ 人工给分 |

- 自动判分在收卷判分页**按题型勾选**启用，默认只勾单选 / 多选 / 判断；填空与改错也能自动判；
- 可选项：忽略大小写、忽略空白、填空 / 改错按项给分；
- 已判分也能**双击「得分」列改分**，导出里留「原分 → 新分」与「调整时间」；
- 代码题**不执行**学生代码、**不自动判分**：编译运行学生代码有安全与公平风险，评分依据是题库里的评分点（人工对照）。

### 1.2 代码简答题

- 语言声明二选一，**不允许同时出现**：
  - `code_language`：只允许 1 种语言（字符串）；
  - `code_languages`：允许 2–8 种语言（数组，**最多 8 个**；产品层不禁止只写 1 个，但单语言请用 `code_language`）；
  - 都不写 = 不限制，学生自选；
  - 两个都写 → 导入 / 打包直接报错： `code_language 与 code_languages 不能同时填写，二者只写一个`。
- 支持 11 种（大小写不敏感，落库前转小写）：`python` / `c` / `cpp` / `java` / `rust` / `javascript` / `typescript` / `go` / `sql` / `bash` / `text`。
- 学生端语言控件**三态**：
  1. 只允许 1 种 → 灰色只读，不给选择机会；
  2. 允许 ≥2 种 → 下拉框只能从这些里选；
  3. 未限制 → 下拉框列出全部 11 种，并提示「本题老师出题时未限制语言，请以考场老师通知为准」。
- 「自动识别语言」按钮**只有学生点击时才运行**，不自动覆盖学生已选语言；识别结果若不在允许集合内，会提示「识别为 X，但本题只允许 Y」。
- 学生显式选择的语言写入答题卡 `chosen_code_languages`；导出 CSV 有「学生自报语言」列， **仅阅卷参考，不参与判分**；若超出题目允许集合，该列标注「超出允许：…」。
- 答案保留缩进、换行、行尾空格，不做 `trim`、不替换缩进、不截断；
- 容量：**单题 1 MiB**（`CODE_MAX_BYTES`）、**整卡答案 16 MiB**（`MAX_TOTAL_ANSWER_BYTES`），界面实时显示「本题 x/1024 KiB · 整卡 x/16 MiB」；
- 超过 **256 KiB** 降级为纯等宽（不做语法高亮），避免逐帧高亮卡死，答案本身不受影响。

### 1.3 输入/输出示例（`samples`，v1.9.0 起）

题目顶层可以写结构化示例，学生端渲染成「输入 / 输出」两个等宽框：

```json
"samples": [
  {"input": "3", "output": "*\n**\n***"},
  {"input": "", "output": "EMPTY"}
]
```

| 项 | 规则 |
|---|---|
| 数量 | ≤ 20 个 |
| 大小 | 单个示例的 `input` + `output` **合计** ≤ 4096 字节（UTF-8）；中文一字 3 字节 |
| 空值 | 两者都为空的示例直接报错；`input` 为空是合法的（程序不需要输入） |
| 渲染 | 桌面端与网页端都显示「示例 N / 输入 / 输出」，单框限高 240 px，长内容在框内滚动；空串显示「（空）」 |
| 判分 | **不参与判分**，只用于展示 |
| 兼容 | 旧学生端（< v1.9.0）会忽略该字段；要与旧端混用时，建议在题干里再保留一份文字版 |
| 外部格式 | 题目 / 答案分离（`format_version: 2`）**不支持** `samples`，写了被**静默忽略**（不报错） |

> ⚠ **能过 Schema 不代表能导入**。`schemas/exam-bank.schema.json` 里 `input` / `output`
> **各自** `maxLength: 4096`，是**单字段**上限，比运行时**松**：JSON Schema 的 `maxLength` 计的是
> **字符**，运行时校验的是两字段**合计字节**。所以单字段写满 4096 个汉字的示例（≈12 KB）能过
> Schema，却会在导入 / 打包时被拒。真正生效的永远是「`input` + `output` 合计 ≤ 4096 字节」。

> 注意区分：题目顶层 `samples` 是给学生看的输入 / 输出示例，会进包；`answer.samples` 是代码题
> 评分材料里的样例，打包时随 `answer` 一起被剥离，只给教师看。

### 1.4 题干渲染（Markdown 子集）

桌面学生端只解析下面这些语法，其余按纯文本显示（不报错、不 panic）：

| 语法 | 写法 | 备注 |
|---|---|---|
| 围栏代码块 | ` ```c … ``` ` | 语言标记可省略；未闭合按普通文本 |
| 行内代码 | `` `int x` `` | 等宽 + 浅底 |
| 加粗 | `**重点**` | **不跨行**（v1.9.0 起）：`**第一行` 换行 `第二行**` 不会渲染成加粗 |
| 标题 | `# ` / `## ` / `### `（最多 6 级） | `#` 后必须有空格 |
| 列表 | `- 项` / `1. 项` | 只支持一级；续行需两个空格缩进 |
| 引用 | `> 文字` | 灰底块 |
| 表格 | 竖线表格 + 分隔行 | 缺分隔行按普通文本；`\|` 表示竖线字符 |
| 图片 | `![说明](data:image/png;base64,…)` | 只能 data URI，且独占一行 |

**不支持**：链接、斜体、删除线、嵌套列表、HTML。`![x](https://…)` 不会联网加载，只按文字显示。

> **图片题性能（v1.13.4 起）**：题干解析缓存改为按**总字节预算**（v1.13.4 为 64 MiB，2026-12 审阅实测
> 20 张大图卷会被挤爆后上调为 **256 MiB**），含大图 data URI 的题干也能命中；单题超过预算时内容仍正常显示，
> 只是不缓存（重绘时重新解析）。同一张图的 BLAKE3 键在解析时只算一次，滚动/重绘不再每帧
> 重新解析整段 base64。纹理缓存仍为 128 MB / 32 张，图片硬上限仍为 4 MB / 4096 px；详见 [图片使用教程](docs/图片使用教程.md)。

> **加粗不跨行**是为输出示例服务的：一整行只有 `*` / `**` / `***` 的「星号三角形」不会再被下一行
> 吃掉（v1.9.0 修的正是这个 bug）。
>
> **网页端只渲染围栏代码块与图片**；加粗、标题、列表、表格、引用在浏览器里按纯文本（等宽）显示。
> 题干要在两种端都好看，请以「代码块 + 图片」为主，把格式信息写进文字里。

### 1.5 考试组织

- 题库导入支持两种形态：原生 JSON（题目 + 答案同文件）、题目 / 答案分离（`format_version: 2`，`X.questions.json` + `X.answers.json`）；**代码简答题只能用原生 JSON**，外部格式**不支持** `code` 题（**明确报错**）与 `samples`（**静默忽略**）；
- 学生名单 / 班级（班级成员恒为全局名单子集）；
- 场次两种模式：
  - **按题库 + 平均难度区间**：`exams[]`，可设 `difficulty_min/max`，只约束抽出 N 题的**平均值**，不限制单题；
  - **按大题（section）**：`sections[]`，每个大题固定题库；大题下还可再分「部分（part）」；
- 同一学生不得同时出现在重叠场次（Rust `check_student_overlap` + Python `_check_student_overlap`）；
- 打包：每个场次 → 名单内每生一个信封；可选每生 6 位 PIN；可选签名时间令牌；可选「仅教师可查看原卷」（默认勾选 = 学生无回看，取消勾选才允许学生回看）。
  **发布链闸门（v1.13.4 起）**：`exam-builder build` 默认拒绝把「编译期嵌入了 `K_manifest` 的 client」当 `--stub` 模板（必须用未内嵌的 `stub-template.exe`；逃生阀 `--allow-embedded-stub` 仅限开发排障）；manifest 里的 `file` 只允许 `--banks` 下相对子路径。
- **离线包分发控制**（v1.12.0 起）：可用 `--no-embed-key` 打包（包内不含 `K_manifest`），开考时由监考投放 `kmanifest.txt`（`--kmanifest-file` / `EXAM_KMANIFEST` / 同目录自动发现），只防「开考前提前拿到包」；配合「不提前发包」的分发流程，见教师手册 6.6 / 6.7。
- **一机一次提交（离线，v1.13.0 起）**：交卷成功后在本机写「提交账本」三处（用户数据目录 `submitted/`、注册表 `HKCU\Software\EncryptedExamSystem\Submitted`、答题卡同目录隐藏文件）；学生删掉答题卡重启会被「本机已交卷，不能再次作答」拦截。教师可用 `exam-client --reset-submission --kmanifest-file <FILE>` 重置账本（只删账本、不删答题卡；学生界面没有入口；**必须在该学生机、该学生 Windows 账户下执行**，见教师手册 8.7）。**v1.13.4 起默认扫描集包含答题卡同目录隐藏账本**；若考试包不在默认位置，请显式加 `--answers-dir <答题卡目录>`（不加时 CLI 会打印「未扫描答题卡目录」警告，此时复查结论不完整）。边界：三处账本都在本机，本机管理员可清掉，离线无法绝对阻止。

### 1.6 时间门禁

- 并发请求 3 个公共 HTTPS 站点的 `Date` 响应头：`www.baidu.com` / `www.aliyun.com` / `www.tencent.com`；
- 取**中位数**；成功源 ≥2 且分歧不超阈值才放行（3 源容差 60 秒、2 源容差 10 秒），否则 **fail-closed**；
- 本机时钟只作参考，偏差过大只警告，不参与判定；
- 可选签名时间令牌（`off` / `prefer` / `require`，默认 `off`，需自建时间服务），协议见 [时间令牌协议](docs/时间令牌协议.md)；
- 网页服务端（`exam-server`）启动时做同一套三源校验：默认 `warn` 只告警（机房 / 隔离局域网无外网是常态），`require` 不通过拒绝启动；成功时把「网络 − 本机」的偏差存成时钟偏移，之后场次判定都用校准后的时间（不改系统时钟、开考后断网也不影响）；
- 时间门禁在**派生入场密钥之前**执行（`client/src/workflow.rs::unlock` 的步骤顺序），这是必须保持的不变量。

### 1.7 网页考试与监考页

- 网页考试自 **v1.4.0** 起提供（服务端 + 管理端「网页考试…」入口）；**v1.4.0 / v1.4.1 存在题干不渲染、填空与改错判分全错的缺陷，请使用 v1.4.2 及以上**——即 **v1.4.0 提供、v1.4.2 起可用**；
- `exam-server` 在隔离局域网里提供浏览器作答入口，默认 **HTTPS（自签证书）** 8443 端口；明文端口只做 301 跳转，不承载页面与数据；
- **对外通告地址**（v1.10.3 起）：启动时枚举本机全部非回环 IPv4，横幅打印 `考试服务已启动：<url>` 与 `本机地址：a, b, c`；探测失败会明确告警（`未能自动探测局域网地址`），不再静默回退成回环地址。需要固定时用 `--advertise-host <HOST>`（管理端对应「学生访问地址」输入）；`--tls-host` 为**追加**到默认 SAN，不再替换；
- 学生用学号（启用 PIN 时再输 PIN）登录；答案每 600 ms 防抖保存一次，**每次保存即加密落盘**；教师机崩溃 / 断电后重登可恢复未交卷答案，刷新页面自动回到原卷；
- **监考页**（v1.8.0 起）：浏览器打开启动横幅里的 `/monitor?t=…`，可看全场状态，并做 **强制收卷 / 批量收卷 / 终止 / 解除**四个写操作；
- 监考令牌独立于学生会话，存在 `<答题卡目录>/monitor.token`，不落 cookie；写操作全部记入 `events.jsonl`；
- **考试内容防护**（v1.11 起）：Windows 学生端窗口**捕获排除**（截屏/录屏变黑，打包页可关，需 Win10 2004+）；学生端与网页均为**学号+场次+实时时间水印**；网页与桌面端题干均**不可选中复制**（网页 `user-select:none` + 复制拦截；桌面端只对**试卷题目区**关闭 egui 的 label 选中：题干/选项/模板不可选中（本版起；作答框除外），学号/场次/网络时间/试卷指纹等元数据、拦截页路径与顶部错误条仍可复制）、网页 `Ctrl+P` 防打印；**切屏记录**（桌面写 `focus-<学号>-<场次>-<试卷指纹前8位>.jsonl`，网页上报后显示在监考页「切屏」列）。定位是**威慑与追溯**，不是安全边界；
- **切屏次数随卡封存**（v1.13.0 起）：桌面端交卷 / 到点冻结、网页端服务端封存答题卡时，把当时的「离开窗口 / 离开页面」累计次数写入答题卡可选字段 `focus_lost`（答题卡版本仍为 2；旧卡按 0 读；0 不写盘）；封存后计数冻结，`exam-builder verify-answer-sheet` 在 >0 时显示「切屏次数：N（考试期间离开窗口/页面）」。仍只作考务参考，不自动判罚；
- **学生端交互规格**（v1.13.0 起）：桌面离线端与网页端的状态机、关键文案、信息架构按 [学生端交互规格](docs/学生端交互规格.md) 验收（明确「行为/文案/信息架构一致，不做像素级一致」）；`scripts/test-frontend.mjs` 有对应契约断言（v1.13.1 起断言真实渲染/赋值、剥离注释与测试段，并带 **3 条**变异自测；v1.13.4 起另含 `node --check` 语法门禁、全仓合并冲突标记扫描与复制范围/终态/时间窗等行为断言；发布预检第 13 节强制执行）；
- **网页端交互收口**（v1.13.4 起）：填空 / 改错改为**结构化输入**（填空每空一格、改错每处「行号 + 改为」，旧包缺 `blank_count` 时退回带常驻格式说明的文本输入），格式错误**明确报错而不是静默 0 分**；登录时间窗外与「学号或 PIN 不正确」分开提示（列出场次时间；**仍计入按学号限速**）；到点自动交卷终态显示「考试已结束」；防复制只拦题目区，登录地址 / 错误横幅 / 终态页可复制；监考页「终止 → 解除」可达，无 `--roster` 时被终止学生仍显示为 blocked 行；不支持 `<dialog>` 的旧浏览器降级为 `window.confirm` 或明确提示；
- **网页回看到点收起**（v1.13.1 起）：允许学生回看时，交卷后的只读回看页在本地时钟（按服务端时间校准）到达结束时间后自动切到「考试已结束」终态，卷面不再显示；不再停在回看页等会话失效；
- **网页考试与监考页补充（v1.13.4 起）**：监考页写操作状态机修正——「终止」后行仍可「解除」、计数与表格一致、`persisted=false`/审计写盘失败会页面告警、终止可填原因；服务端加请求头 5 s / 单请求 10 s 总时限、全局连接上限 512（`--max-conns`）、每 IP 并发默认 64（`--max-conns-per-ip`，可调）与按学生保存限速（60 次/5 秒）；学生主动交卷（默认策略）后会话立即失效、监考强制收卷保留会话供页面切终态；`.eea` 落盘后收紧 ACL 并校验导出文件名白名单；TLS 自检改用校准时钟并可 `--tls-check-host` 限定自检地址；
- 与网页模式相关的风险 **R-05 / R-06** 已记入 [风险接受记录](docs/风险接受记录.md)，属**已接受、未修复**，不是「已修复」。

### 1.8 收卷、判分、审计

- 答题卡 `.eea` 加密落盘，文件名 `answers-<学号>-<场次>-<试卷指纹前8位>.eea`；
- **桌面端交卷 / 结束页显示答题卡路径**（路径显示 v1.13.0 起；交卡指引 v1.13.3 起，v1.13.4 改中性文案）：大字显示 `答题卡已保存到：<完整路径>` 与 `branding.json` 的 `answer_submit_hint`：「**交卷后请按监考要求提交答题卡：①如监考提供了群里的答题卡提交链接，请打开链接，在页面里上传这份 `.eea` 文件（在自动打开的文件夹或下方路径里）；②看到页面提示上传成功再离开考场（有疑问举手找监考老师）；③如监考要求现场交卡，请按监考要求把这份 `.eea` 交给监考老师。不要用 QQ 直接发文件；删除它会导致无法再次提交。**」（**不把 QQ 写成必经路径**，第①步是条件句、第③步是现场交卡），并提供「复制路径」「打开所在文件夹」按钮（复制成功显示绿字「✓ 已复制路径（可粘贴到提交页）」，v1.13.4 起）；**首次进入锁定页且已冻结、已落盘时自动打开答题卡文件夹并复制完整路径（每张答题卡只自动定位一次：成功后写入与答题卡同目录的持久标记 `.<答题卡文件名>.revealed`（如 `.answers-2021001-1-ab12cd34.eea.revealed`），换卷/新卡才会再次触发；失败时显示原因）**——剪贴板会被这条完整路径覆盖；答题卡未落盘 / 文件被删除 / 整卡超限未能自动交卷时红字告警（后两者给「重试保存」/ 现场处理提示与卡路径），监考需逐台核对文件已交。**高风险考试按现场收卡流程执行**（学生按监考要求把 `.eea` 交给监考，不依赖群链接），见教师手册 6.4 / 8.1；
- 教师端批量校验，**必须选择学生端包**（否则无法证明答题卡绑定了本包原卷；v1.13.4 起输入框标签即「学生端包（必选，用于绑定校验）」，主密钥必须是 64 位十六进制，校验中可取消；判分按答题卡所属场次解析题库，不同场次可用相同题目 ID，同场次跨库重复会被拒绝）；
- 管理端健壮性（v1.13.4 起）：所有危险确认默认「否」（回车不执行危险操作）；保存前先校验、坏工程可从 `.bak` 恢复；外部题库逐条错误、畸形文件不再整批崩；收据验签原因中文化并支持跨机验签；损坏卡交卷时间显示「交卷时间异常」；大题库难度 DP 超上限时用近似校验并提示；导出 CSV 防公式注入；监考令牌默认遮罩；`--dump-ui` 缺参给可行动报错；
- 缺考名单（已交卷 / 未交卷 / 缺考 / 校验失败 / 名单外）、**五份成绩 CSV + `说明.txt`** （明细 / 汇总 / 未判分 / 全量 / 考生成绩表；`说明.txt` 为 `utf-8-sig`）；
- 审计菜单：签发答题卡收据（Ed25519）、验证收据、备份 / 恢复收据私钥、考后查看原卷；
- **网页模式服务端答题卡收据**（v1.12.0 起）：服务端封存每张 `.eea` 时写 `<答题卡目录>/receipts.jsonl`（哈希链）；`exam-builder verify-receipts` 可离线校验「封存后未改 / 目录与清单一致 / 与包内原卷绑定」，退出码 0/2。
- 哈希链审计日志 `audit-YYYYMM.jsonl`（blake2s-128），改一行即断链。

---

## 2. 安全边界（摘要）

**已实现**

- 考试包内**不含明文标准答案**：`answer` 与 `judge` 在打包时被剥离；
- 包内只嵌**混淆后的 `K_manifest`**（密钥区 `EXAMKEY1` + 32 字节 XOR 掩码），不是 master；
- master 只在教师机；学生端不接收、不保存 master；
- 答题卡不是明文；
- 工程文件默认口令加密（`EESPROJ3`，兼容读取 `EESPROJ2`；Argon2id + AES-256-GCM）；主密钥可导出 `.eekey` 加密备份；
- 时间门禁失败即拒绝；
- 发布链闸门（v1.13.4 起）：打包前扫描学生端模板不得内嵌 `K_manifest`（`EXAMKEY:EMBEDDED`）、三个 exe 版本必须与 `VERSION` 一致、全仓不得有未解决合并冲突标记；`builder` 的 manifest `file` 只允许 `--banks` 下相对子路径（拒绝绝对路径 / `..` / 符号链接逃逸）；发布链的 `check-stub` 还会要求模板带 `EES-CAPABILITY:capture-guard-v1`（v1.11+ 截屏防护）能力标记（新 builder 自动加 `--require-capture-guard`）；
- 网页服务端加固（v1.13.4 起）：请求头 5 s / 单请求 10 s 总时限、并发连接 512、每 IP 并发默认 64（可调）、按学生保存限速（60 次/5 秒，按学号+场次）、单题 1 MiB / 整卡 16 MiB 上限前移；交卷（默认策略）后会话 token 即时吊销；
- 网页状态文件权限收紧：Windows 受保护 DACL（仅当前用户）、Unix `0600`；答题卡 `.eea` 落盘后同样收紧 ACL，状态文件中的导出文件名按白名单校验（v1.13.4 起）；
- 网页登录限速按**真实对端 IP** 分桶（默认 60 次/分钟，可配置）；监听地址可只绑局域网网卡；
- 代码高亮只影响显示，不执行代码。

**已接受、未修复的风险（不得写成「已修复」）**

| 编号 | 内容 |
|---|---|
| R-01 | 同场学生可解出本场全部**题干**（答案 / judge 已剥离） |
| R-02 | 同场学生可读取 / 伪造他人答题卡，`check_binding` 只校验原卷指纹与 qids |
| R-03 | 默认无 PIN 时，任意已知名单内学号可解锁该生信封 |
| R-04 | Header 可被重加密，时间窗 / 回看策略只是 UI 约束，不是密码学边界 |
| R-05 | 网页考试模式：自签 TLS 挡被动嗅探但不挡主动中间人（未核对指纹时）、浏览器不可控、教师机单点 |
| R-06 | 监考页在明文模式（`--tls off`）下**默认允许写操作**（`--monitor-write-mode tls-only` 可关），令牌可被同网段嗅探 |

**明确不承诺**：不防伪造、不防同场协作、不证明答题卡作者身份、不阻止 DevTools / 切屏 / 截图 / 搜索，也不对抗任何形式的作弊；答题卡收据只能证明「收卷之后没被改」。

决策、补偿措施与复审触发条件见 [风险接受记录](docs/风险接受记录.md)；威胁模型见 [安全边界与威胁模型](docs/安全边界与威胁模型.md)。

---

## 3. 版本门禁

容器格式当前实现到 **v8**；**v9 的 P0 新格式未实现**。

| 包类型 | 容器版本 | 最低学生端 |
|---|---|---|
| 普通包 | v4 | 未逐版本验证（保守写 v0.15.0+） |
| 启用签名时间令牌（`mode != off`） | v5 | 未逐版本验证（保守写 v0.15.0+） |
| 按大题（`sections`） | v6 | **v0.14.0+** |
| 大题下再分部分（`parts`） | v7 | **v0.15.0+** |
| 含代码简答题（`qtype = code`） | v8 | **v1.1.1+** |
| P0 per-student / Header 签名 | **v9（未实现）** | — |

> v6 在 **v0.14.0** 就能读（按大题是那一版引入的），v7 才需要 v0.15.0；v4 / v5 的下界没有逐版本
> 验证过，因此保守写成 v0.15.0+。解析侧接受 v3–v8（`MIN_SUPPORTED_VERSION = 3`）。旧学生端遇到
> 高于它认识的版本会**明确拒绝**（`不支持的版本 N（当前支持 3–8）`），不会静默显示空白题。

答题卡：`EESANS02` / v2（v1.3.0 起新增 `chosen_code_languages`），可读取 `EESANS01` / v1 旧卡。 **v1.2.x 及更早的管理端 / builder 读不了 v2 卡**，升级学生端时请同步升级管理端。v1.13.0 起新增**可选字段** `focus_lost`（切屏次数，交卷/结束后冻结）：版本号仍为 2，旧卡按 `0` 读、`0` 值不写盘；旧版工具读取时忽略该字段（看不到次数），**重存答题卡会丢掉它**——复核请用 v1.13+ 工具。

语言下拉框与「自动识别语言」按钮需 **v1.3.0+** 学生端；`samples` 示例块需 **v1.9.0+** 学生端；学生端题号旁的 `#题库ID` 显示为 **v1.10.0** 新增（桌面端与网页端都有）。

> **v1.10.0 起的三个关键变化**（历史说明）：Linux 原生运行 / AppImage / 默认示例题库（Linux 产物不随 GitHub Release 分发）；学生端题号旁显示 `#题库ID`（桌面端与网页端）；`exam-builder` 移除命令行 `--master`（master 只走 `EXAM_MASTER` 或 `--master-file`）。

---

## 4. 快速开始（教师）

1. Windows 从 GitHub Release 下载 `ExamAdmin-v<版本>-windows.zip`（v1.13.4 起资产名统一带 `v`，与 tag 一致）并解压； Linux 从源码构建，或从 GitHub Actions 的 `linux-appimage` job 下载 `exam-admin-linux-appimage` 制品（内含 AppImage；见 [Linux 桌面指南](docs/arch-linux.md)）——**Linux 产物不随 Release 分发**；
2. Windows 双击 `ExamAdmin/ExamAdmin.exe`（保留整个文件夹）；Linux 在文件属性中允许执行，然后双击 AppImage，可从「帮助 → 创建桌面启动器」添加应用菜单入口；
3. **[题库]** 默认已加载数学、英语与题型展示示例（3 库 14 题）；可直接试用，正式考试请先移除示例再导入自己的题库（可多选）；
4. **[学生]** 粘贴学号（每行一个）或按班级维护；
5. **[场次]** 新建场次：时间、名单、科目与抽题数；
6. **[打包]**：生成 / 粘贴主密钥 → 选输出学生包 → 按需勾选每生 PIN、时间令牌、「仅教师可查看原卷」（默认勾选 = 学生无回看）→ 开始打包；
7. Windows 发生成的 `.exe`；Linux AppImage 桌面版默认生成 `StudentClient.AppImage`，只需分发这一份文件；
8. 考后 **[收卷判分]**：拖入 `.eea` → 填 master → 选学生端包 → 校验 → 生成成绩 → 导出 CSV。

完整步骤、按钮名、常见报错对照见 [教师使用手册](docs/教师使用手册.md)。

## 5. 快速开始（学生）

- 双击学生端 `.exe`（Windows）或 `.AppImage`（Linux；先允许执行），输入学号（启用 PIN 时再输入 6 位 PIN）；题号旁会显示 `#题库ID`——它是**题目**的 `id`（如 `#q16`），不是导入时填的**题库 ID**（`exam_id`，用作文件名）；
- 等待网络时间校验（至少 2 个时间源成功）；作答 → 交卷（**再点一次确认，5 秒内有效**；另有「取消」按钮）；
- 答题卡自动加密保存在学生包同目录；不可写时 Windows 回退 `%LOCALAPPDATA%\ExamSystem\answers\`， Linux 回退 `${XDG_DATA_HOME:-~/.local/share}/ExamSystem/answers/`；
- 交卷 / 到点冻结后，页面会**大字显示答题卡的完整路径**（路径显示 v1.13.0 起）与 `branding.json` 的同一条中性交卡指引（v1.13.4 起）：**交卷后请按监考要求提交答题卡**（①有群链接才按链接上传 `.eea`；②看到上传成功再离开；③现场交卡按监考要求交给老师；不要用 QQ 直接发文件；删除它会导致无法再次提交）；**首次进入锁定页且已冻结、已落盘时自动打开答题卡文件夹并复制完整路径（每张答题卡只自动定位一次：成功后写入与答题卡同目录的持久标记 `.<答题卡文件名>.revealed`（如 `.answers-2021001-1-ab12cd34.eea.revealed`），换卷/新卡才会再次触发；失败时显示原因）**，剪贴板会被这条完整路径覆盖；按监考要求把 `.eea` 交走（**高风险考试为现场收卡**）；答题卡未落盘时页面是红字告警；
- 若教师允许，交卷后可在结束时间前只读回看。

---

## 6. 从源码构建

### Arch Linux（原生运行，无需 Wine）

安装 Arch 依赖后，在仓库根执行：

```bash
bash scripts/build-linux.sh              # Rust 产物 + 隔离的 Python GUI 环境 + 自检
bash scripts/run-admin.sh                # 教师管理端
# 推荐桌面分发：生成教师 AppImage、学生 AppImage 模板和 Linux ZIP
bash scripts/build-linux.sh --appimage
# 或仅生成传统目录式 Linux ZIP
bash scripts/build-linux.sh --package
```

依赖安装、Wayland/X11、学生端运行、XDG 数据目录与排错见 **[Arch Linux 指南](docs/arch-linux.md)**。AppImage 版包含中文字体与学生模板，教师和学生都可双击启动，无需安装 Python 或 Wine；传统无扩展名 ELF 仍可用。请为不同操作系统分别构建和分发。 Arch 本机构建不等于兼容旧发行版；CI 的 `linux-appimage` job 使用 Ubuntu 22.04 基线，上传 `exam-admin-linux-appimage` 供下载；`release.yml` 不发布 Linux 产物。跨发行版支持仍需在目标系统验收。

### 通用构建

前置：Rust（见 `rust-toolchain.toml`）、Python 3.11+、[uv](https://github.com/astral-sh/uv)； Windows 管理端另需 PySide6 / PyInstaller。

```bash
# Rust：common / builder / client / server
cargo build --release --workspace

# 管理端（开发态直接跑；--extra build 提供 PyInstaller，打包必需）
cd admin
uv sync --extra gui --extra build --group dev
uv run python -m app.main
```

生成管理端发布目录与教师 zip：

```bash
cd admin && uv run python buildtools/build_exe.py
cd .. && bash scripts/make-release-zip.sh <版本>
```

发布前必须全绿（详见 [代码审阅报告](docs/代码审阅报告.md) 的「如何复跑」）：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/run-admin-tests.sh            # Windows 上按 JUnit 结论，避免 Qt teardown 127/139 误判；v1.13.4 起断言用例数/skipped 基线
cd admin && uv run ruff check . && uv run ruff format --check .
cd .. && uv run --project admin ruff check scripts
python scripts/bump_version.py --check     # 17 个文件 / 16 个版本标记（以脚本输出为准）
bash scripts/check-release-hygiene.sh              # 冲突标记 / .gitignore 红线（stub 密钥状态用 --stub-only --stub <path>；v1.13.4 起；CI/preflight/release 同款）
node scripts/test-frontend.mjs             # 前端契约 + 变异自测 + node --check 语法门禁
bash scripts/verify-embed.sh
bash scripts/preflight-release.sh          # 加 --full 连管理端打包与 ZIP 一起查
```

> **v1.13.4 起发布门禁与 CI 对齐**：`release.yml` 打 tag 时不再只校验三处版本，而是同时跑
> `bump_version --check`、前端自测、marker scan、`verify-embed`、fmt/clippy 与依赖 `--locked`；
> 发布后核对 4 件资产（zip + 两个 exe + `SHA256SUMS.txt`）与 `SHA256SUMS.txt`/GitHub digest 一致。
> 提交前清单里若漏掉 `scripts/` 的 ruff 或前端自测，就会出现「本地绿、CI 红」——以 CI 为准。

---

## 7. 目录结构

```text
crates/common/       共享模型、加密、容器格式、抽题、答题卡、时间门禁、审计原语
crates/builder/      exam-builder：keygen / build / verify / verify-answer-sheet /
                     review-paper / export-pins
crates/client/       桌面学生端：GUI（egui）、解锁流程、答题卡、代码编辑器、Markdown 渲染
crates/server/       exam-server：内置 HTTP/1.1 + TLS 的网页作答服务端与监考页
                     src/：main / tls / clock / secure_fs / monitor；assets/：app.js、monitor.js、codemirror 等
admin/app/core/      Qt-free 核心逻辑：models / state / grading / audit / receipt / secure /
                     bank_import / images / difficulty / default_banks（新工程示例与快照）
admin/app/ui/        PySide6 界面：题库、学生、场次、打包、收卷判分、审计菜单
admin/buildtools/    PyInstaller / Linux AppImage 打包脚本
banks/demo/、examples/  假题库（CI/演示，不含真题）与可直接导入的示例（含图片题）
docs/                本文档集（含题库规范、出题质检与难度口径）
tools/bank_qc/       题库门禁与难度评分（verify_bank / score_bank）
schemas/             题库 / manifest 的 JSON Schema（由 pydantic 生成，有漂移检查）
scripts/             build-linux / run-admin / verify-embed / preflight-release / make-release-zip /
                     run-admin-tests / smoke-answers / smoke-web / smoke-appimage / smoke-monitor /
                     smoke-tls-cert / drill-web / test-frontend.mjs / release_body.py /
                     bump_version.py / check-release-hygiene.sh
licenses/            LGPL-3.0 / LGPL-2.1 / GPL-3.0 / ISC / OFL-1.1-Noto 与 AppImage runtime 相关全文
                     （完整清单以 `ls licenses/` 与 THIRD-PARTY-NOTICES 为准；`build_exe.py` 会强制要求全部随包）
worker/              Cloudflare Worker 时间服务（只有空的 `worker/src`，未实现）
```

> `exam-server` 的完整参数表、TLS 实现细节与已知限制写在仓库内的 `crates/server/README.md`
> （**只写路径、不做成链接**：发布包除包根入口（`开始这里.md` / `使用说明.md` / `风险接受记录.md`）
> 与 `ExamAdmin/` 外，只带 `docs/`、`tools/`、`示例题库/`；指向 `crates/` 的链接在包里就是死链，
> `make-release-zip.sh` 会直接判失败）。

---

## 8. 测试与验证基线（v1.13.7）

| 项 | 基线 |
|---|---|
| Rust | 数量以当次 `cargo test` 输出为准；本版基线：Windows **740 passed**（本机实测；builder 37+12 / client 282 / common 196 / server 213），Linux 以 CI 输出为准 |
| Python | 数量以当次 `pytest` / `run-admin-tests.sh` 输出为准；本版基线：Windows **691 passed + 9 skipped**（JUnit tests=700、failures=0、errors=0；PySide6 offscreen；跳过项为 Linux 专属/权限语义用例）。`run-admin-tests.sh` 按 JUnit 断言「tests ≥ 脚本基线、skipped ≤ 9」，并用 `--collect-only` 断言「收集数 == 脚本基线」（基线常量在脚本里；删用例或加用例忘改基线都立刻红），依赖回退导致整批 skip 会变红 |
| 密钥嵌入端到端 | `scripts/verify-embed.sh`：项数以脚本末行为准（末行打印 `✓ 密钥嵌入验收全部通过（N 项）`；v1.13.4 起含「发布用 client 必须是 PLAIN 模板、未内嵌 `K_MANIFEST`」断言） |
| 发布预检 | `scripts/preflight-release.sh`：v1.13.4 起：非 `--full` **28 项通过 + 1 项按设计跳过**（跳过 = 管理端 PySide6 打包，只有 `--full` 才跑，汇总行显式打印）；`--full` **33 项、0 跳过**。跳过项分「按设计跳过」与「环境不足跳过」两类分别计数；CI 的 `release-preflight` job 固定跑非 `--full`（28+1）并设 `EES_PREFLIGHT_NO_ENV_SKIP=1`（出现环境跳过即失败），管理端打包由 CI `admin-package` 与本地 `--full` 覆盖；`release-gate` 不执行本脚本。脚本内有预期项数断言（PASS + 两类跳过必须等于预期） |
| 前端自测 | `node scripts/test-frontend.mjs`：本版基线 **77 项**（v1.13.4 时为 68 项；含 `node --check`、全仓 marker scan、复制范围/终态/登录时间窗/填空改错结构/`<dialog>` 降级等行为断言；以脚本末行为准） |
| 冲突标记 | 全仓行首**完整**标记 `^(<<<<<<<|>>>>>>>)( |$)` 扫描必须为 **0**（行尾也算完整标记；`=======` 与 Markdown setext 标题下划线同形、不单独扫；真实冲突必同时带左右标记。v1.13.4 起进 CI、preflight、release 与 `make-release-zip.sh`；排除 `target/`、`.venv/` 与临时检视报告） |
| CI | 9 个 job：`rust` / `python` / `linux-appimage` / `release-preflight` / `admin-package`（Windows：PyInstaller 打包 + `--selftest` + 教师 ZIP 自检；当前调用同一 `make-release-zip.sh` 并断言其自检结论，不再手写第二份结构断言） / `e2e` / `secret-scan` / `tools-scripts`（全脚本 `bash -n`、发布卫生、门禁脚本离线自测） / `web-smoke` |

> 数字会随提交变化，**以 CI 与脚本输出为准**。发布预检的汇总行现在分两类跳过：
> 「✓ 发布预检通过（N 项通过；按设计跳过 1 项，环境跳过 0 项）」；测试数量看 `cargo test` / `pytest` 的统计行。
> **发布链（v1.13.4 起，2026-12 收口）**：`release-gate` 的第一步用 `scripts/check_ci_green.py` 校验被发版
> commit 的 `ci` 工作流「存在、completed、所有 job success」，fail-closed（等价排查命令
> `gh api repos/$GITHUB_REPOSITORY/commits/$GITHUB_SHA/check-runs`）；之后再跑 `bump_version --check` /
> 前端自测 / 发布卫生与 marker scan / `verify-embed` / fmt / clippy。tag 路径**仍不重跑** CI 的
> preflight 网页/监考/TLS 冒烟、`smoke-web` + `drill-web`、`linux-appimage`、`secret-scan`、`tools-scripts`、
> `admin-package` 的 Windows 打包（以被发版 commit 的 CI 结论为准）；tag 实际重跑上述门禁 + `build-windows`
> 的 cargo test / pytest / 零配置解锁冒烟 / 教师 ZIP 自检 / stub 模板闸门 / 发布后回验。发布后由
> `scripts/verify-release-assets.sh --tag … --expected-dir release --api` 下载 4 件资产核对 SHA-256，
> 上传前与回验都断言「恰好 4 件」；脚本含离线 `--self-test`，CI `tools-scripts` 会连同
> `check_ci_green.py --self-test` 一起跑。CI `admin-package` 不再手写第二份 ZIP 断言，改为调用同一
> `make-release-zip.sh` 并断言其自检结论（单一来源）。
>
> **v1.13.4 的 CI 变化**：`admin-package` 追加以同一脚本生成教师 ZIP 并断言结构（顶层单目录、
> 三个 exe、docs/licenses 份数、`--version`）；pytest 统一改为调用 `scripts/run-admin-tests.sh`
> （单一来源 + JUnit 数量基线，而不是各 job 各写一套）；`tools-scripts` 增加 `bash -n` 全脚本语法门禁与
> `check-release-hygiene.sh`；`e2e` 的 4 条负向用例同时断言**退出码与拒绝原因关键字**（不再「任意非零退出即算拒绝」）。
> `SHA256SUMS.txt` 含 3 行（zip + 两个 exe，不含自身），Release 共 4 件资产。

---

## 9. 发布包结构

Windows ZIP 解压后的 `ExamAdmin-v<版本>/`（v1.13.4 起 ZIP 与解压目录统一带 `v`；Linux ZIP 的入口结构相同，程序改用 Linux 文件名且同样带 `v`）：

```text
ExamAdmin-v<版本>/
├── 开始这里.md              ← 第一步该看什么
├── 使用说明.md              ← 完整手册（即《教师使用手册》）
├── 风险接受记录.md          ← 随包分发的安全决策
├── docs/                   ← 使用说明里的链接指向这里
├── tools/bank_qc/          ← 题库自检工具（需 Python 3.10+，只用标准库）
├── ExamAdmin/
│   ├── ExamAdmin.exe
│   ├── exam-builder.exe
│   ├── stub-template.exe    ← 打包用的学生端模板，不发给学生
│   ├── 图片使用教程.md
│   ├── LICENSE / THIRD-PARTY-NOTICES.md / licenses/
│   └── _internal/
│       └── exam-server.exe  ← 网页考试服务端（PyInstaller 打进 _internal）
└── 示例题库/
    ├── README.md           ← 说明「仅演示、门禁会 FAIL」
    ├── 数学.json
    ├── 英语.json
    └── 图片题示例.json
```

- `docs/` 随 ZIP 分发，共 **12 份**（10 份产品文档 + `release-notes.md` + `代码审阅报告.md`），收录教师手册、学生端交互规格、题库规范、安全文档、发布说明及 [Arch Linux 指南](docs/arch-linux.md) 等文档；**仓库 `docs/` 下的每一份 `.md` 都会进包**，所以链接必须能在包里打开；
- **发布包根目录不含本 `README.md`**（它只面向仓库读者）；包内可见的入口是 `开始这里.md` 与 `使用说明.md`；
- `示例题库/` 是可**手动导入**的文件（包括图片题示例），不是新工程自动加载的内置示例。两者都仅供演练，**不满足出题口径**：对 `示例题库/` 跑 `verify_bank.py` 会得到 `FAIL`，这是预期结果；
- 内置默认示例是 `banks/demo/` 的 **3 库 14 题**；包内 `示例题库/` 是另一套 **3 库 11 题**（`exam_id` 不同），**不要同时导入**；
- zip 旁边附带 `SHA256SUMS.txt`（**3 行** = zip + 两个 exe，不含自身；Release 共 **4 件**资产）；`make-release-zip.sh` 构建时会自动检查包内**所有 `.md`** 的相对链接与未解决合并冲突标记，有死链/冲突标记直接失败（代码围栏数量不成对也会失败）。

---

## 10. 已知边界（能力边界，不是待办遗漏）

| 项 | 现状与原因 |
|---|---|
| 真机 30–50 台演练 | 脚本能力在（`drill-web.sh` 无人数上限，CI 只跑 12 人）；**真机规模需要现场组织**，历来由使用方在开考前自行演练 |
| 浏览器本地草稿（IndexedDB） | 未做：服务端是唯一权威副本，现在只靠 `keepalive` 补「关页前最后 0–600 ms」；断网期间未同步的那几题会丢 |
| 静态资源 keep-alive | 未做：每个资源单独建连（一次页面加载约 6–7 次 TLS 握手）。局域网 TLS 1.3 只需 1 RTT，收益与「改连接模型」的风险不匹配；第三方 vendored 资源（`codemirror` / `clike` / `python`）已允许缓存 1 小时。v1.13.4 起全局连接上限 512（`--max-conns`）、每 IP 并发默认 64（`--max-conns-per-ip`，可调）、请求头/单请求加总时限，缓解「单机占满连接」但没有消除首屏握手放大 |
| 地址通告依赖本机探测 | 默认取「默认路由网卡」地址；隔离网 / 无默认路由 / 虚拟网卡（Tailscale、VMware、WSL）优先时会探测失败或给出不可达地址——**必须**用「学生访问地址」或 `--advertise-host` 指定，见手册 7.8 |
| 考试内容防护不是安全边界 | 截图防护只对 **Windows 10 2004+ 桌面学生端**生效且可被教师关闭；**手机拍照不可防**；Linux 桌面无可靠防截屏；网页端截屏不可防、防复制/防打印可被 DevTools 绕过（网页端 v1.13.4 起防复制只拦题目区，登录地址/错误横幅/终态页可复制——这是排障需要，不是防护增强）；切屏只记录不判罚。详见 [安全边界](docs/安全边界与威胁模型.md) 第 16 节 |
| 桌面端可访问性边界 | 桌面端选项 v1.13.4 起支持键盘（Tab 聚焦 + 空格/回车选择、焦点环），但 eframe 未启用 `accesskit` 时**读屏播报不完整**；题号卡仍以鼠标点击为主。行动不便/读屏学生请优先网页模式（原生控件 + `aria`） |
| 问答长度两端口径不同 | 桌面端 5000 字符（v1.13.4 起计数 + 超限提示、不静默截断）；网页端只有服务端单题 1 MiB 上限，没有 5000 字符控件。差异已登记[学生端交互规格](docs/学生端交互规格.md) §5；同一答案在两端的结果可能不同，跨端验收时按规格执行 |
| 网页监考页旧浏览器 | 监考页确认框依赖 `<dialog>`；v1.13.4 起不支持的浏览器会降级 `window.confirm` 或明确提示。教师机浏览器版本受学校环境约束，建议新版 Chrome/Edge/Safari |
| 离线提交账本可被清除 | 「一机一次提交」的三处账本都在本机（用户目录 / 注册表 / 答题卡同目录隐藏文件）：本机管理员可以删、换机器/反编译也能绕。它只挡「交卷后随手删卡重考」，不是防重放的安全边界；强防重考请用网页模式或监考流程 |
| 重置必须在该学生账户下执行 | `--reset-submission` 清的用户目录账本与 `HKCU` 注册表账本**按当前登录账户隔离**：必须在**该学生机、该学生的 Windows 账户**下执行；用教师/管理员账户执行会「零删除」而学生仍被拦。见教师手册 8.7 |
| 旧版工具复核会丢 `focus_lost` | 答题卡 `focus_lost` 是 v1.13.0 新增的可选字段：**旧版 builder / 校验工具读取时看不到它，重存答题卡则会静默丢掉这次切屏次数**（卡仍能打开）。复核请用 v1.13+ 的 `exam-builder`，不要用旧客户端重存已交卷的卡，见教师手册 8.2 |
| 开考锁（开考码包裹）未实现 | 与 v1.12.0 的离线 `K_manifest` 开考时投放（B1，教师手册 6.7）在威胁模型上重叠，收益边际，**暂不实现**；防「开考前提前拿包」用 B1 或网页模式 |
| 外部证书精确到期日 | 未做：`rustls` 不暴露 `notAfter`，自检只报「是否过期」；要打印日期得引 X.509 解析依赖，不划算 |
| 逐题难度上下限过滤 | 刻意不做：难度区间只约束**平均值**，给教师留「难易搭配」空间 |
| P0 的 per-student / Header 签名 | **v9 未实现**；当前容器最高 v8 |

---

## 11. 文档索引

| 文档 | 读者 | 内容 |
|---|---|---|
| [教师使用手册](docs/教师使用手册.md) | 出题 / 考务老师 | 六步流程、按钮名、网页考试入口、报错对照、安全须知 |
| [学生端交互规格](docs/学生端交互规格.md) | 维护者 / 验收人 | 桌面与网页学生端状态机、文案表、已批准差异、一致性验收 |
| [题库JSON规范](docs/题库JSON规范.md) | 出题老师 / 系统对接 | 原生与 v2 两种格式、字段、`samples`、语言、判题材料、导入与打包行为 |
| [出题质检与难度口径](docs/出题质检与难度口径.md) | 出题 / 质检 | K/A/C 加权、阈值、题量分布、原子化、判题回放与工具用法 |
| [图片使用教程](docs/图片使用教程.md) | 出题老师 | 在题干里插图、尺寸限额、自检清单 |
| [安全边界与威胁模型](docs/安全边界与威胁模型.md) | 维护者 / 决策者 | 资产、对手分级、承诺与不承诺 |
| [风险接受记录](docs/风险接受记录.md) | 决策者 | R-01~R-06 的事实、理由、补偿、复审条件 |
| [时间令牌协议](docs/时间令牌协议.md) | 自建时间服务的学校 | 请求 / 响应 / 验签 / 最小服务端示例 |
| [架构与实施方案](docs/保密考试系统_架构与实施方案.md) | 维护者 / 接手人 | 设计取舍、里程碑、踩过的坑 |
| [代码审阅报告](docs/代码审阅报告.md) | 维护者 | 审阅轮次的问题索引、技术无解项、复跑方式（轮次以该报告为准） |
| [发布说明](docs/release-notes.md) | 教师 / 下载者 | 逐版本变更、已知限制、校验口径 |
| [Arch Linux 指南](docs/arch-linux.md) | Linux 教师 / 学生 / 维护者 | 原生构建、依赖、AppImage、Wayland/X11、XDG 路径与排错 |
| [题库质检 skill](.agents/skills/question-bank-qc/SKILL.md) | 出题 / 质检 | 双盲生产、门禁复核、修复复审流程 |
| [bank_qc 工具](tools/bank_qc/README.md) | 出题 / 质检 | 口径的唯一执行者；`verify_bank.py` / `score_bank.py` 用法与能力边界 |

---

## 12. 许可与致谢

本项目代码以 **Apache License 2.0** 发布（仓库根 `LICENSE`，发布包内为 `ExamAdmin/LICENSE`）。第三方组件许可见 `THIRD-PARTY-NOTICES.md`；发布包附 `licenses/` 下的**全部许可全文**（LGPL-3.0 / LGPL-2.1、GPL-3.0、ISC、OFL-1.1-Noto 与 AppImage runtime 相关许可；`buildtools/build_exe.py` 会强制要求它们随包，缺一个就打包失败。完整清单以 `ls licenses/` 为准，不要只看本文的举例）。

- 创始人 / 仓库作者：[AlbusRiddle](https://github.com/Albusriddle)
- 部分创意支持：[Stone](https://github.com/stone6060)
- 精神支持：[湖南大学 Robot 工作坊](https://github.com/RobotWorkShop-BigHeroX)
