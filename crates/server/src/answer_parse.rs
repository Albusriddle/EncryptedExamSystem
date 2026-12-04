//! 网页端填空/改错答案的解析与格式校验。
//!
//! 背景（v1.13.3 检视 P1-3 / UX P1-2）：网页端把 `fill` / `fix` 都渲染成一个自由
//! 文本框，格式只写在**一输入就消失**的 placeholder 里；服务端按
//! `split_once([' ', '\t', ':'])` 解析，学生只写「改正后的代码」（不带行号）时，
//! 行号会被解析成 `"return"`，判分永远匹配不上——**静默 0 分**，学生和教师都看不出
//! 是格式问题。
//!
//! 这里的原则与处理：
//! 1. **不再静默**：解析不了就返回明确的 `Err`，由 `/api/answer` 回 400，页面显示
//!    「这一题保存不了（……请按题内格式说明改好后重试）」。绝不再把错误格式当成
//!    合法答案收下。
//! 2. **容忍常见输入习惯**：前后空白、全角冒号 `：`、全角数字 `３`、全角空格、
//!    以及「第 3 处：」这种人类写法。
//! 3. **无法推断的格式直接报错**：改错题的行号是判分键（管理端 `grading.py` 用
//!    `(line, answer)` 比对，行号必须与标准答案完全一致），而服务端**刻意不持有
//!    标准答案**——所以「只写改正后代码、不写行号」在有多行代码时根本无法可靠
//!    推断是哪一行。这种情况返回可操作错误，而不是猜一个行号（猜错同样是 0 分，
//!    还会伪装成「已保存」）。唯一的例外是代码只有一行时：行号必然是 1，可以省略。
//!
//! 与 `crates/common/src/answer_sheet.rs` 的 `encode_parts` / `encode_fixes` 保持
//! 同一存储格式（答题卡格式与判分口径不变）；A 代理若在 `common` 提供公共 helper，
//! 后续应把本模块的解析逻辑并入并删除这里的实现（见修复报告「需合并」项）。

use common::answer_sheet;
use common::model::QuestionBody;
use common::picker::PaperItem;

/// 把全角数字/冒号/空格归一成半角，减少中文输入法带来的格式失败。
fn normalize_wide(input: &str) -> String {
    input
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
            '：' => ':',
            '　' => ' ',
            '，' => ',',
            _ => c,
        })
        .collect()
}

/// 行号规范化：去掉前导 0（`03` → `3`）；非纯数字返回 `None`。
fn normalize_line_no(raw: &str) -> Option<String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let trimmed = raw.trim_start_matches('0');
    if trimmed.is_empty() {
        // "0" / "00"：行号从 1 开始，0 不是合法行号。
        return None;
    }
    Some(trimmed.to_string())
}

/// 改错题一行输入的解析结果。
struct FixLine {
    /// 行号；`None` = 学生没写（只有「代码只有一行」这种无歧义场景才会被补成 1）。
    line: Option<String>,
    answer: String,
}

/// 解析改错题的一行（容忍 `3 return x*x;` / `3:return x*x;` / `3：return x*x;` /
/// `第 3 处：return x*x;` / 全角数字）。
fn parse_fix_line(raw: &str) -> FixLine {
    let normalized = normalize_wide(raw);
    // 「第 3 处：」这种写法：把标记本身剥掉，留行号与答案。
    let trimmed = normalized.trim();
    let stripped = if let Some(rest) = trimmed.strip_prefix('第') {
        match rest.split_once('处') {
            Some((no, tail)) => {
                let no = no.trim();
                if no.bytes().all(|b| b.is_ascii_digit()) {
                    // 统一成「<行号> <答案>」再走通用解析。
                    Some(format!(
                        "{} {}",
                        no,
                        tail.trim_start_matches([':', ' ', '\t'])
                    ))
                } else {
                    None
                }
            }
            None => None,
        }
    } else {
        None
    };
    let work = stripped.as_deref().unwrap_or(trimmed);
    match work.split_once([' ', '\t', ':']) {
        Some((head, tail)) => {
            let head = head.trim();
            let answer = tail.trim();
            match normalize_line_no(head) {
                Some(line) => FixLine {
                    line: Some(line),
                    answer: answer.to_string(),
                },
                // 首段不是行号：说明学生把「改正后的代码」写在了行号位置。
                None => FixLine {
                    line: None,
                    answer: work.trim().to_string(),
                },
            }
        }
        None => FixLine {
            line: None,
            answer: work.trim().to_string(),
        },
    }
}

/// 改错题：把网页输入转换成答题卡里的 `[{"line","answer"}]` JSON。
///
/// `item` 必须带 `QuestionBody::Code`（改错题）；`blank_count` 是「预期改几处」，
/// 用来发现「学生多写了一行」这类格式错误（多写的行如果行号合法，判分时通常按
/// 错项处理；但更常见的原因是他把说明文字也粘进来了）。
fn normalize_fix(item: &PaperItem, value: &str) -> Result<String, String> {
    let (blank_count, code_len) = match &item.body {
        QuestionBody::Code { code, blank_count } => (*blank_count as usize, code.len()),
        _ => (0, 0),
    };
    let mut fixes: Vec<(String, String)> = Vec::new();
    let mut unnumbered: Vec<String> = Vec::new();
    for raw_line in value.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let parsed = parse_fix_line(line);
        match parsed.line {
            Some(no) => fixes.push((no, parsed.answer)),
            None => unnumbered.push(parsed.answer),
        }
    }
    // 无行号的输入：只有「代码只有一行」时无歧义（行号必然是 1）。
    // 其他情况没法可靠推断——标准答案不在服务端，猜错就是静默 0 分。
    for answer in unnumbered {
        if answer.is_empty() {
            continue;
        }
        if code_len <= 1 && blank_count <= 1 {
            fixes.push(("1".to_string(), answer));
        } else {
            return Err(
                "改错答案格式不对：每行应为「行号 改正后的代码」，例如「3 return x*x;」。\
                 本次未保存，请补上行号后重试。"
                    .to_string(),
            );
        }
    }
    if blank_count > 0 && fixes.len() > blank_count {
        return Err(format!(
            "改错答案写了 {} 处，超过本题的 {blank_count} 处。请只写要修改的每一行（一行一处）。",
            fixes.len()
        ));
    }
    if let Some((line, _)) = fixes.iter().find(|(line, _)| {
        normalize_line_no(line)
            .and_then(|n| n.parse::<usize>().ok())
            .is_none_or(|n| code_len == 0 || n == 0 || n > code_len)
    }) {
        return Err(format!(
            "改错答案的行号「{line}」不在本题代码范围内（第 1–{code_len} 行，空行也算一行）。\
             本次未保存，请核对后重试。"
        ));
    }
    let mut seen = std::collections::HashSet::new();
    if let Some((line, _)) = fixes.iter().find(|(line, _)| !seen.insert(line.clone())) {
        return Err(format!(
            "改错答案里第 {line} 行出现了两次。每行只写一处修改。"
        ));
    }
    if let Some((_, answer)) = fixes.iter().find(|(_, answer)| answer.is_empty()) {
        let _ = answer;
        return Err("改错答案缺少「改正后的代码」：每行应写成「行号 改正后的代码」。".to_string());
    }
    Ok(answer_sheet::encode_fixes(&fixes))
}

/// 填空：每行一个空，按顺序；容忍前后空白与全角空格。
///
/// `blank_count > 0` 时补齐/校验行数：补齐让「只填前两个空」与离线端判分口径一致
///（缺的算错），超过空数则明确报错（旧实现会把多出来的行也编码进答案，判分时
/// 长度对不上，学生看不出问题在哪）。
fn normalize_fill(item: &PaperItem, value: &str) -> Result<String, String> {
    let blank_count = match &item.body {
        QuestionBody::Template { blank_count, .. } => *blank_count as usize,
        _ => 0,
    };
    let mut parts: Vec<String> = value
        .lines()
        .map(|line| {
            normalize_wide(line.trim_end_matches('\r'))
                .trim()
                .to_string()
        })
        .collect();
    // 去掉末尾空行：学生输入框末尾的回车不算一个空。
    while parts.len() > 1 && parts.last().is_some_and(String::is_empty) {
        parts.pop();
    }
    if blank_count > 0 && parts.len() > blank_count {
        return Err(format!(
            "填空答案有 {} 行，本题只有 {blank_count} 个空。请每空一行、按 ①②③ 顺序填写。\
             本次未保存，请调整后重试。",
            parts.len()
        ));
    }
    if blank_count > 0 && parts.len() < blank_count {
        parts.resize(blank_count, String::new());
    }
    Ok(answer_sheet::encode_parts(&parts))
}

/// 按题型把网页输入转换成答题卡存储格式。返回 `Err` 表示**格式错误，拒绝保存**。
pub(crate) fn normalize(item: &PaperItem, value: &str) -> Result<String, String> {
    match item.qtype.as_str() {
        "fill" => normalize_fill(item, value),
        "fix" => normalize_fix(item, value),
        _ => Ok(value.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::model::Question;

    fn paper_item(qtype: &str, body: QuestionBody) -> PaperItem {
        let question = Question {
            id: "q1".into(),
            qtype: qtype.into(),
            stem: "题干".into(),
            options: Vec::new(),
            body,
            code_language: None,
            code_languages: Vec::new(),
            samples: Vec::new(),
            kp: None,
            difficulty: Some(1),
            answer: None,
            judge: None,
            score: 2,
        };
        // 走真实的 `Question -> PaperItem` 转换路径（确保测的是生产数据形状）。
        PaperItem::from(&question)
    }

    fn fill_item(blank_count: u8) -> PaperItem {
        paper_item(
            "fill",
            QuestionBody::Template {
                template: "____①____".into(),
                blank_count,
            },
        )
    }

    fn fix_item(code: &[&str], blank_count: u8) -> PaperItem {
        paper_item(
            "fix",
            QuestionBody::Code {
                code: code.iter().map(|s| (*s).to_string()).collect(),
                blank_count,
            },
        )
    }

    #[test]
    fn fill_accepts_plain_lines_and_pads_missing_blanks() {
        let item = fill_item(3);
        let encoded = normalize(&item, "a\n b \n").expect("应接受");
        assert_eq!(answer_sheet::decode_parts(&encoded), ["a", "b", ""]);
    }

    #[test]
    fn fill_rejects_more_lines_than_blanks() {
        let item = fill_item(2);
        let err = normalize(&item, "a\nb\nc").expect_err("多一行应拒绝");
        assert!(err.contains("2 个空"), "错误要指出空数：{err}");
    }

    #[test]
    fn fill_normalizes_fullwidth_digits() {
        let item = fill_item(1);
        let encoded = normalize(&item, "１２３").expect("应接受全角数字");
        assert_eq!(answer_sheet::decode_parts(&encoded), ["123"]);
    }

    #[test]
    fn fix_accepts_space_colon_fullwidth_and_marker_forms() {
        let item = fix_item(&["int f() {", "  return x+x;", "}"], 1);
        for input in [
            "2 return x*x;",
            "2:return x*x;",
            "2：return x*x;",
            " 2 \t return x*x; ",
            "第 2 处：return x*x;",
            "０２  return x*x;",
        ] {
            let encoded =
                normalize(&item, input).unwrap_or_else(|e| panic!("{input:?} 应接受：{e}"));
            assert_eq!(
                answer_sheet::decode_fixes(&encoded),
                [("2".to_string(), "return x*x;".to_string())],
                "输入 {input:?}"
            );
        }
    }

    #[test]
    fn fix_without_line_number_is_rejected_with_actionable_message() {
        let item = fix_item(&["a", "b", "c"], 1);
        let err = normalize(&item, "return x*x;").expect_err("带多行代码时必须拒绝");
        assert!(
            err.contains("行号") && err.contains("未保存"),
            "错误要说明格式与后果：{err}"
        );
    }

    #[test]
    fn fix_single_line_code_can_omit_line_number() {
        let item = fix_item(&["return x+x;"], 1);
        let encoded = normalize(&item, "return x*x;").expect("单行代码时行号可省略");
        assert_eq!(
            answer_sheet::decode_fixes(&encoded),
            [("1".to_string(), "return x*x;".to_string())]
        );
    }

    #[test]
    fn fix_rejects_out_of_range_line_and_duplicates() {
        let item = fix_item(&["a", "b", "c"], 2);
        let out = normalize(&item, "9 return 1;").expect_err("超出代码行数应拒绝");
        assert!(out.contains("第 1–3 行"), "错误要给出范围：{out}");
        let dup = normalize(&item, "2 a\n2 b").expect_err("同一行写两处应拒绝");
        assert!(dup.contains("两次"), "错误要指出重复：{dup}");
    }

    #[test]
    fn fix_rejects_more_fixes_than_declared() {
        let item = fix_item(&["a", "b", "c"], 1);
        let err = normalize(&item, "1 A\n2 B").expect_err("超过声明处数应拒绝");
        assert!(err.contains("1 处"), "错误要指出处数：{err}");
    }

    #[test]
    fn other_types_pass_through_unchanged() {
        let item = paper_item("essay", QuestionBody::Text);
        assert_eq!(normalize(&item, "  原样  ").unwrap(), "  原样  ");
    }
}
