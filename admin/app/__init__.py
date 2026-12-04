"""保密考试系统 · 管理端核心包。

UI（PySide6）在 app/ui 下，是可选的；核心模型与校验必须能在无 GUI 环境下
独立测试，因此不在这里导入 PySide6。

## 版本号

**不要在这里写 `__version__` 常量**：`VERSION` 是唯一版本来源（AGENTS §6）。
旧实现留了一个 `__version__ = "0.1.0"` 的死常量，既不随发布更新、又和
`app.version.app_version()` 并存，属于"第四版本源"（历史审阅 P3-10）。
需要版本号时一律调用 `app.version.app_version()`。
"""
