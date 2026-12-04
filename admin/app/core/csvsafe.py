"""CSV 单元格安全化：防公式注入（CSV formula injection）。

导出的 CSV 会被教师用 Excel 直接双击打开。**学生作答原样写入**单元格，
若以 `=`、`+`、`-`、`@` 开头（例如 `=cmd|' /C calc'!A0`），Excel 会当成公式
执行/求值——学生可以借答题卡在阅卷老师的机器上触发公式，属于不可信输入
进入导出链的典型风险。

处置：这类文本统一加一个前置单引号 `'`（Excel 显示为文本，肉眼几乎无感），
数字类型不受影响（数字用 int/float 写入，不经过本函数）。
"""

from __future__ import annotations

from typing import Any

#: Excel/LibreOffice 会当作公式起点的字符（含制表/回车这类控制前缀）。
FORMULA_PREFIX = "=+-@\t\r"


def sanitize_cell(value: Any) -> Any:
    """把可能被 Excel 当作公式的字符串转义为纯文本；其它类型原样返回。"""
    if not isinstance(value, str):
        return value
    if value and value[0] in FORMULA_PREFIX:
        return "'" + value
    return value


def sanitize_row(row: list[Any]) -> list[Any]:
    """对整行逐单元格安全化。"""
    return [sanitize_cell(v) for v in row]
