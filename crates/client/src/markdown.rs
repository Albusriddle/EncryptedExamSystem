//! 题干里的 Markdown 子集解析。
//!
//! ## 支持的语法（与 `docs/题库JSON规范.md` 的"支持清单"一致）
//!
//! | 语法 | 例子 |
//! |---|---|
//! | 围栏代码块 | ` ```c … ``` ` |
//! | 行内代码 | `` `int x` `` |
//! | 加粗 | `**重点**` |
//! | 标题 | `# 一级` / `## 二级` / `### 三级` |
//! | 无序列表 | `- 项`（也认 `*` / `+`） |
//! | 有序列表 | `1. 项`（也认 `1)`） |
//! | 引用 | `> 文字` |
//! | 表格 | 竖线表格 + 分隔行 |
//! | 图片 | `![说明](data:image/png;base64,…)` |
//!
//! **不支持**：链接、斜体、删除线、嵌套列表、HTML。
//!
//! ## 两条硬规则
//!
//! 1. **未知/畸形语法一律按文本**，任何输入都不能 panic——
//!    一道坏题不能把整份试卷带崩。
//! 2. 未闭合的围栏、反引号、`**` 都当作普通字符。

/// 表格列对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// 行内片段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    Text(String),
    Code(String),
    Bold(String),
}

/// 块级元素。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Paragraph(Vec<Span>),
    Heading {
        level: u8,
        spans: Vec<Span>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Span>>,
    },
    Quote(Vec<Span>),
    Code {
        lang: String,
        lines: Vec<String>,
    },
    Table {
        header: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
        aligns: Vec<Align>,
    },
    /// 块级图片；`src` 只接受 data URI（离线自包含，链接一律不支持）。
    ///
    /// `key` 是 `src` 的 blake3 前 16 字节，**解析时算一次**并随缓存复用：
    /// 图片纹理缓存 / 失败缓存都用它做键。旧实现每帧对整条 data URI 重算 blake3
    /// （一道 1.5MB 图 ≈ 2MB base64），滚动时每帧几十 MB 的哈希（C-P2-3）。
    Image {
        alt: String,
        src: String,
        key: [u8; 16],
    },
}

// 测试用：真实解析（`parse`）被调用的次数，用于断言「两次渲染不重复解析」（C-P2-3）。
// 用 thread_local 而不是全局 static：cargo test 并行跑用例，全局计数会被
// 其它用例的解析污染，断言就变成时红时绿的假证据。
#[cfg(test)]
thread_local! {
    pub(crate) static PARSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// 解析缓存降级提示（单题题干超过字节预算、不缓存）是否待展示。
    /// 用 thread_local：GUI 渲染线程与测试线程互不影响；取值即清除，保证只说明一次。
    static CACHE_DEGRADED_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 解析缓存降级的一次性说明（P2）。
///
/// 单题题干超过缓存预算时仍会正确解析（只是不缓存），但滚动重绘会变卡；
/// 学生/监考看到一次明确说明才知道"卡"不是程序坏了。取走即清空。
pub fn take_cache_degraded_notice() -> Option<&'static str> {
    let pending = CACHE_DEGRADED_PENDING.with(|c| c.replace(false));
    pending.then_some(
        "⚠ 本题题干图片数据过大，超出解析缓存预算：内容仍会显示，但滚动/重绘可能变卡。\
         如影响作答请立即举手，由监考处理。",
    )
}

/// 解析缓存的总字节预算（P2）。
///
/// 图片题干的 data URI 本来就大：`docs/图片使用教程.md` 建议单张 ≤1.5MB，
/// base64 后约 2MB；20 张图的整卷约 40–60MB。旧预算 64MiB 在真实图片卷上会
/// 被单题/整卷挤爆，退回"每帧重新解析+复制整段 base64"。取其 4 倍（256MiB）：
/// 仍远小于图片纹理缓存（128MB）+ 字体（约 40MB）后的考场机可接受水位，
/// 同时给 20 张 1.5MB 图片留足余量。
///
/// 注意：预算按**输入字节**记账，实际驻留约为 2 倍（`Block::Image.src` 保留
/// 整条 URI 副本 + 段落拼接副本），见 [`parse_cached_with_budget`] 的注释。
pub(crate) const CACHE_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// 缓存条目类型：`(题干哈希, 解析结果, 占用的字节数)`。
type ParseCache = std::collections::VecDeque<(u64, std::rc::Rc<Vec<Block>>, usize)>;

/// 解析缓存：题干每帧都要画，20 题每帧重新解析纯属浪费。
///
/// ## 为什么按**字节预算**而不是"超过 64KiB 不缓存"
///
/// 图片题干的 data URI 本来就是几十万字符（`docs/图片使用教程.md` 明确建议图片
/// 长边 1200px、单张 ≤1.5MB）。旧实现 `input.len() > 64KiB` 就直接 `parse`，
/// 一道图片题每帧都要重新解析并复制整段 base64，鼠标移动时整帧几十 MB 的复制
/// （C-P2-3）。现在按总字节预算淘汰：正常试卷（含 20 张图）能全部命中缓存。
///
/// 键用 blake3(题干) 的前 8 字节；单条超过预算的极长题干不缓存（防一条撑爆），
/// 并置位一次性的降级说明（[`take_cache_degraded_notice`]）。
pub fn parse_cached(input: &str) -> std::rc::Rc<Vec<Block>> {
    parse_cached_with_budget(input, CACHE_BUDGET_BYTES)
}

/// 带预算参数的解析缓存（预算可注入：测试用小预算覆盖"超限降级"分支，
/// 不必真的构造 256MiB 字符串）。
///
/// 记账口径：`bytes = input.len()` 是**输入**字节，不是实际驻留。解析结果
/// （`Rc<Vec<Block>>`）里 `Block::Image.src` 保留整条 data URI 副本、段落拼接
/// 也会复制，所以稳态内存约为记账值的 2 倍。预算按输入字节算而不是按估算
/// 驻留算：估算不可能准确，而按输入记账至少保证"题面越大越先被淘汰"，
/// 且同一份输入两次渲染的记账值稳定。256MiB 输入预算对应约 512MiB 驻留上限，
/// 与图片纹理缓存（128MB）+ 字体（~40MB）合计仍在 8GB 考场机的可接受范围。
fn parse_cached_with_budget(input: &str, budget: usize) -> std::rc::Rc<Vec<Block>> {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    thread_local! {
        /// (键, 块列表, 占用的字节数)
        static CACHE: RefCell<ParseCache> = const { RefCell::new(VecDeque::new()) };
    }
    const LIMIT: usize = 128;

    if input.len() > budget {
        CACHE_DEGRADED_PENDING.with(|c| c.set(true));
        return std::rc::Rc::new(parse(input));
    }

    let h = blake3::hash(input.as_bytes());
    let key = u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap_or_default());

    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .iter()
            .find(|(k, _, _)| *k == key)
            .map(|(_, blocks, _)| blocks.clone())
    }) {
        return hit;
    }
    let blocks = std::rc::Rc::new(parse(input));
    let bytes = input.len();
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c.push_back((key, blocks.clone(), bytes));
        let mut total: usize = c.iter().map(|(_, _, b)| *b).sum();
        while c.len() > LIMIT || total > budget {
            if let Some((_, _, freed)) = c.pop_front() {
                total = total.saturating_sub(freed);
            } else {
                break;
            }
        }
    });
    blocks
}

/// 把题干解析成块列表。
pub fn parse(input: &str) -> Vec<Block> {
    #[cfg(test)]
    PARSE_CALLS.with(|c| c.set(c.get() + 1));
    let text = input.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();

    let mut blocks: Vec<Block> = Vec::new();
    let mut para: Vec<String> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            flush_para(&mut blocks, &mut para);
            i += 1;
            continue;
        }

        if trimmed.starts_with("```")
            && let Some((block, consumed)) = take_code(&lines, i)
        {
            flush_para(&mut blocks, &mut para);
            blocks.push(block);
            i += consumed;
            continue;
        }

        if trimmed.starts_with('|') && is_table_start(&lines, i) {
            flush_para(&mut blocks, &mut para);
            // 注意：take_table 返回的是"消耗了几行"，必须累加。
            // 曾经误写成 i = take_table(...)，表格不在第 0 行时 i 会原地踏步，
            // 解析器直接死循环（表现为打开试卷卡死、内存飙升）。
            i += take_table(&lines, i, &mut blocks);
            continue;
        }

        if let Some((alt, src, key)) = parse_image_line(trimmed) {
            flush_para(&mut blocks, &mut para);
            blocks.push(Block::Image { alt, src, key });
            i += 1;
            continue;
        }

        if let Some((level, rest)) = parse_heading(trimmed) {
            flush_para(&mut blocks, &mut para);
            blocks.push(Block::Heading {
                level,
                spans: parse_spans(rest),
            });
            i += 1;
            continue;
        }

        if trimmed.starts_with('>') {
            flush_para(&mut blocks, &mut para);
            let mut quoted: Vec<String> = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                quoted.push(
                    lines[i]
                        .trim()
                        .trim_start_matches('>')
                        .trim_start()
                        .to_string(),
                );
                i += 1;
            }
            blocks.push(Block::Quote(parse_spans(&quoted.join("\n"))));
            continue;
        }

        if let Some((ordered, start)) = list_marker(trimmed) {
            flush_para(&mut blocks, &mut para);
            let mut items: Vec<Vec<Span>> = Vec::new();
            while i < lines.len() {
                let t = lines[i].trim();
                if t.is_empty() {
                    break;
                }
                match list_marker(t) {
                    Some((o, _)) if o == ordered => {
                        items.push(parse_spans(strip_list_marker(t)));
                        i += 1;
                    }
                    _ if lines[i].starts_with("  ") && !items.is_empty() => {
                        // 续行也要走行内解析，否则续行里的 `code` / **加粗** 会原样显示
                        if let Some(last) = items.last_mut() {
                            last.push(Span::Text("\n".to_owned()));
                            last.extend(parse_spans(t));
                        }
                        i += 1;
                    }
                    _ => break,
                }
            }
            blocks.push(Block::List {
                ordered,
                start,
                items,
            });
            continue;
        }

        para.push(line.to_string());
        i += 1;
    }
    flush_para(&mut blocks, &mut para);
    blocks
}

fn flush_para(blocks: &mut Vec<Block>, para: &mut Vec<String>) {
    if para.is_empty() {
        return;
    }
    let joined = para.join("\n");
    para.clear();
    if !joined.trim().is_empty() {
        blocks.push(Block::Paragraph(parse_spans(&joined)));
    }
}

fn take_code(lines: &[&str], i: usize) -> Option<(Block, usize)> {
    let lang = lines[i].trim().trim_start_matches('`').trim().to_string();
    let mut j = i + 1;
    while j < lines.len() && !lines[j].trim().starts_with("```") {
        j += 1;
    }
    if j >= lines.len() {
        return None;
    }
    let block = Block::Code {
        lang,
        lines: lines[i + 1..j].iter().map(|s| s.to_string()).collect(),
    };
    Some((block, j + 1 - i))
}

fn is_table_start(lines: &[&str], i: usize) -> bool {
    let Some(sep) = lines.get(i + 1) else {
        return false;
    };
    let cells = split_row(sep);
    !cells.is_empty() && cells.iter().all(|c| is_sep_cell(c))
}

fn is_sep_cell(cell: &str) -> bool {
    let c = cell.trim();
    let c = c.strip_prefix(':').unwrap_or(c);
    let c = c.strip_suffix(':').unwrap_or(c);
    !c.is_empty() && c.chars().all(|ch| ch == '-')
}

fn take_table(lines: &[&str], i: usize, blocks: &mut Vec<Block>) -> usize {
    let header_cells = split_row(lines[i]);
    let aligns: Vec<Align> = split_row(lines[i + 1])
        .iter()
        .map(|c| {
            let c = c.trim();
            match (c.starts_with(':'), c.ends_with(':')) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            }
        })
        .collect();

    let ncols = header_cells.len();
    let header: Vec<Vec<Span>> = header_cells.iter().map(|c| parse_spans(c.trim())).collect();
    let mut rows: Vec<Vec<Vec<Span>>> = Vec::new();
    let mut j = i + 2;
    while j < lines.len() {
        let t = lines[j].trim();
        if t.is_empty() || !t.starts_with('|') {
            break;
        }
        let mut cells: Vec<Vec<Span>> = split_row(lines[j])
            .iter()
            .map(|c| parse_spans(c.trim()))
            .collect();
        cells.resize(ncols, Vec::new());
        cells.truncate(ncols);
        rows.push(cells);
        j += 1;
    }
    blocks.push(Block::Table {
        header,
        rows,
        aligns: (0..ncols)
            .map(|k| aligns.get(k).copied().unwrap_or(Align::Left))
            .collect(),
    });
    j - i
}

/// 按未转义的 `|` 切分；`\|` 还原成 `|`。
fn split_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cur.push('|');
            }
            '|' => out.push(std::mem::take(&mut cur)),
            _ => cur.push(ch),
        }
    }
    out.push(cur);
    out
}

fn parse_heading(line: &str) -> Option<(u8, &str)> {
    let level = line.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = line[level..].strip_prefix(' ')?;
    Some((level as u8, rest.trim()))
}

fn list_marker(line: &str) -> Option<(bool, u64)> {
    for m in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(m)
            && !rest.trim().is_empty()
        {
            return Some((false, 1));
        }
    }
    let digits: String = line.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let rest = &line[digits.len()..];
    let rest = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))?;
    let rest = rest.strip_prefix(' ')?;
    if rest.trim().is_empty() {
        return None;
    }
    Some((true, digits.parse().unwrap_or(1)))
}

fn strip_list_marker(line: &str) -> &str {
    for m in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(m) {
            return rest;
        }
    }
    let digits: String = line.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = &line[digits.len()..];
    let rest = rest
        .strip_prefix('.')
        .or_else(|| rest.strip_prefix(')'))
        .unwrap_or(rest);
    rest.strip_prefix(' ').unwrap_or(rest)
}

/// `![alt](data:image/png;base64,…)`；链接（http/file）不当图片。
///
/// 同时算好纹理缓存用的 16 字节键：解析结果会被 `parse_cached` 复用，
/// 因此整条 base64 的 blake3 每道题只算一次（C-P2-3）。
fn parse_image_line(line: &str) -> Option<(String, String, [u8; 16])> {
    let rest = line.strip_prefix("![")?;
    let close = rest.find("](")?;
    let alt = &rest[..close];
    let after = &rest[close + 2..];
    let end = after.rfind(')')?;
    let src = &after[..end];
    if !src.starts_with("data:image/") {
        return None;
    }
    let h = blake3::hash(src.as_bytes());
    let mut key = [0u8; 16];
    key.copy_from_slice(&h.as_bytes()[..16]);
    Some((alt.to_string(), src.to_string(), key))
}

/// 解析行内 `code` 与 **加粗**；其余按文本。
pub fn parse_spans(text: &str) -> Vec<Span> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<Span> = Vec::new();
    let mut buf = String::new();
    let mut i = 0usize;

    while i < chars.len() {
        if chars[i] == '`'
            && let Some(end) = find_char(&chars, i + 1, '`')
        {
            if !buf.is_empty() {
                out.push(Span::Text(std::mem::take(&mut buf)));
            }
            out.push(Span::Code(chars[i + 1..end].iter().collect()));
            i = end + 1;
            continue;
        }
        if chars[i] == '*'
            && i + 1 < chars.len()
            && chars[i + 1] == '*'
            && let Some(end) = find_double_star(&chars, i + 2)
        {
            if !buf.is_empty() {
                out.push(Span::Text(std::mem::take(&mut buf)));
            }
            out.push(Span::Bold(chars[i + 2..end].iter().collect()));
            i = end + 2;
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    if !buf.is_empty() {
        out.push(Span::Text(buf));
    }
    if out.is_empty() {
        out.push(Span::Text(String::new()));
    }
    out
}

fn find_char(chars: &[char], from: usize, target: char) -> Option<usize> {
    (from..chars.len()).find(|&k| chars[k] == target)
}

fn find_double_star(chars: &[char], from: usize) -> Option<usize> {
    let mut k = from;
    while k + 1 < chars.len() {
        // 加粗**不跨行**：输出示例里单独一行 `**` 不能被下一行的 `***` 当成结束标记，
        // 否则星号三角形之类的示例会被吃掉（v1.9.0 之前的真实 bug）。
        if chars[k] == '\n' {
            return None;
        }
        if chars[k] == '*' && chars[k + 1] == '*' {
            return Some(k);
        }
        k += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text() {
        assert_eq!(
            parse("下列说法正确的是（ ）。"),
            vec![Block::Paragraph(vec![Span::Text(
                "下列说法正确的是（ ）。".into()
            )])]
        );
    }

    #[test]
    fn fenced_code_with_language() {
        let blocks = parse("有下列程序：\n```c\nint x = 1;\n```\n下列说法正确的是（ ）。");
        assert_eq!(blocks.len(), 3);
        assert!(matches!(&blocks[0], Block::Paragraph(_)));
        assert_eq!(
            blocks[1],
            Block::Code {
                lang: "c".into(),
                lines: vec!["int x = 1;".into()]
            }
        );
    }

    #[test]
    fn unclosed_fence_is_text() {
        let blocks = parse("题干\n```c\nint x = 1;");
        assert_eq!(blocks.len(), 1, "未闭合必须整体当文本");
        assert!(matches!(&blocks[0], Block::Paragraph(_)));
    }

    #[test]
    fn inline_code_and_bold() {
        let spans = parse_spans("这是 `int x` 与 **重点**。");
        assert_eq!(
            spans,
            vec![
                Span::Text("这是 ".into()),
                Span::Code("int x".into()),
                Span::Text(" 与 ".into()),
                Span::Bold("重点".into()),
                Span::Text("。".into()),
            ]
        );
    }

    #[test]
    fn bold_does_not_span_lines() {
        // 题面里的星号示例：三行都必须原样保留，不能产生 Bold。
        let spans = parse_spans("输出：\n*\n**\n***");
        assert!(
            !spans.iter().any(|s| matches!(s, Span::Bold(_))),
            "跨行的 ** 被误判成加粗：{spans:?}"
        );
        let text: String = spans
            .iter()
            .map(|s| match s {
                Span::Text(t) => t.clone(),
                Span::Code(t) => t.clone(),
                Span::Bold(t) => t.clone(),
            })
            .collect();
        assert!(text.contains("**"), "星号被吃掉：{text:?}");
        assert!(text.contains("***"), "星号被吃掉：{text:?}");
    }

    #[test]
    fn unmatched_markers_stay_text() {
        assert_eq!(parse_spans("a ` b"), vec![Span::Text("a ` b".into())]);
        assert_eq!(parse_spans("a ** b"), vec![Span::Text("a ** b".into())]);
    }

    #[test]
    fn code_wins_over_bold_inside() {
        assert_eq!(parse_spans("`**x**`"), vec![Span::Code("**x**".into())]);
    }

    #[test]
    fn headings() {
        assert!(matches!(
            &parse("## 小节")[0],
            Block::Heading { level: 2, .. }
        ));
        assert!(matches!(&parse("#标题")[0], Block::Paragraph(_)));
    }

    #[test]
    fn unordered_and_ordered_lists() {
        let b = parse("- 甲\n- 乙");
        match &b[0] {
            Block::List { ordered, items, .. } => {
                assert!(!ordered);
                assert_eq!(items.len(), 2);
            }
            other => panic!("应为列表：{other:?}"),
        }
        let b = parse("1. 甲\n2. 乙");
        match &b[0] {
            Block::List {
                ordered,
                start,
                items,
            } => {
                assert!(ordered);
                assert_eq!(*start, 1);
                assert_eq!(items.len(), 2);
            }
            other => panic!("应为有序列表：{other:?}"),
        }
    }

    #[test]
    fn quote_block() {
        let b = parse("> 注意：\n> 只答一个");
        assert!(matches!(&b[0], Block::Quote(_)));
    }

    #[test]
    fn table_with_alignment() {
        let b = parse("| 变量 | 类型 | 说明 |\n|:--|:--:|--:|\n| x | int | 计数 |");
        match &b[0] {
            Block::Table {
                header,
                rows,
                aligns,
            } => {
                assert_eq!(header.len(), 3);
                assert_eq!(rows.len(), 1);
                assert_eq!(aligns, &vec![Align::Left, Align::Center, Align::Right]);
            }
            other => panic!("应为表格：{other:?}"),
        }
    }

    #[test]
    fn table_without_separator_is_text() {
        let b = parse("| 这不是表格\n| 只是文本");
        assert!(matches!(&b[0], Block::Paragraph(_)));
    }

    #[test]
    fn table_ragged_rows_are_padded_or_truncated() {
        let b = parse("| a | b |\n|---|---|\n| 1 |\n| 1 | 2 | 3 |");
        match &b[0] {
            Block::Table { rows, .. } => {
                assert_eq!(rows[0].len(), 2, "缺列要补");
                assert_eq!(rows[1].len(), 2, "多列要截断");
            }
            other => panic!("应为表格：{other:?}"),
        }
    }

    #[test]
    fn table_escaped_pipe() {
        let b = parse("| a | b |\n|---|---|\n| x \\| y | 2 |");
        match &b[0] {
            Block::Table { rows, .. } => {
                let cell = format!("{:?}", rows[0][0]);
                assert!(cell.contains("x | y"), "转义的竖线要还原：{cell}");
            }
            other => panic!("应为表格：{other:?}"),
        }
    }

    #[test]
    fn image_block() {
        let b = parse("![示意图](data:image/png;base64,AAAA)");
        match &b[0] {
            Block::Image { alt, src, key } => {
                assert_eq!(alt, "示意图");
                assert!(src.starts_with("data:image/png"));
                assert_ne!(*key, [0u8; 16], "图片块必须带纹理缓存键（解析时算一次）");
            }
            other => panic!("应为图片：{other:?}"),
        }
    }

    #[test]
    fn http_link_is_not_an_image() {
        let b = parse("![x](https://example.com/a.png)");
        assert!(matches!(&b[0], Block::Paragraph(_)), "链接不支持，按文本");
    }

    #[test]
    fn crlf_is_normalised() {
        let b = parse("题干\r\n```\r\nfoo();\r\n```\r\n后续");
        assert_eq!(b.len(), 3);
    }

    #[test]
    fn empty_input() {
        assert!(parse("").is_empty());
        assert!(parse("   \n\n").is_empty());
    }
}

#[cfg(test)]
mod parse_edge_tests {
    use super::*;

    #[test]
    fn cached_parse_reuses_result() {
        let a = parse_cached("- 甲\n\n| 列 |\n|---|\n| 1 |");
        let b = parse_cached("- 甲\n\n| 列 |\n|---|\n| 1 |");
        assert!(std::rc::Rc::ptr_eq(&a, &b), "同样输入必须命中缓存");
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn list_then_table() {
        let b = parse("- 甲\n- 乙\n\n| 列1 | 列2 |\n|:--|--:|\n| a | b |");
        assert_eq!(b.len(), 2, "应为 列表 + 表格：{b:?}");
        assert!(matches!(b[0], Block::List { .. }));
        assert!(matches!(b[1], Block::Table { .. }));
    }

    /// C-P2-3：**图片题干 ≥64KiB 也必须缓存**——真实图片卷就是这种大小，
    /// 旧实现按 64KiB 硬阈值直接不缓存，每帧都重新解析 + 复制整段 base64。
    ///
    /// 用解析计数 helper 断言：两次 `parse_cached` 只能真实解析 1 次。
    #[test]
    fn large_image_stem_is_cached_and_parsed_once() {
        // 构造 >64KiB 的合法 data URI（内容不需要是真 PNG，解析器只认前缀）。
        let payload = "A".repeat(80 * 1024);
        let stem = format!("题干说明\n![示意图](data:image/png;base64,{payload})");
        assert!(stem.len() > 64 * 1024);

        let before = PARSE_CALLS.with(|c| c.get());
        let a = parse_cached(&stem);
        let b = parse_cached(&stem);
        let calls = PARSE_CALLS.with(|c| c.get()) - before;
        assert_eq!(
            calls, 1,
            "同样的大题干只能真实解析一次（第二次必须命中缓存）"
        );
        assert!(
            std::rc::Rc::ptr_eq(&a, &b),
            "大题干也必须命中同一个缓存条目"
        );
        assert!(
            matches!(&a[1], Block::Image { key, .. } if *key != [0u8; 16]),
            "图片块要带缓存键，渲染时不必再对整条 URI 做 blake3"
        );
    }

    /// P2：预算必须够真实图片卷（20 张 × 1.5MB 原图 ≈ 40–60MB base64）。
    /// 这里守住常量本身，防止以后又按单题 64KiB/整卷 64MiB 的老口径改回去。
    #[test]
    fn cache_budget_holds_a_realistic_image_paper() {
        assert_eq!(
            CACHE_BUDGET_BYTES,
            256 * 1024 * 1024,
            "解析缓存预算必须是 256MiB（或按可用内存自适应的更新口径），不能退回 64MiB"
        );
    }

    /// P2：真实的 2MB 级图片题干（单张 1.5MB 原图的 base64 量级）连续两次渲染
    /// 只能真实解析一次——预算放大后必须仍然命中缓存。
    #[test]
    fn realistic_image_stem_is_parsed_once() {
        let payload = "A".repeat(2 * 1024 * 1024);
        let stem = format!("题干说明\n![示意图](data:image/png;base64,{payload})");
        assert!(stem.len() > 2 * 1024 * 1024, "用例必须是真正的 MB 级题干");

        let before = PARSE_CALLS.with(|c| c.get());
        let a = parse_cached(&stem);
        let b = parse_cached(&stem);
        let calls = PARSE_CALLS.with(|c| c.get()) - before;
        assert_eq!(calls, 1, "MB 级题干两次渲染只能真实解析一次（P2 预算）");
        assert!(
            std::rc::Rc::ptr_eq(&a, &b),
            "MB 级题干也必须命中同一缓存条目"
        );
    }

    /// P2：超过预算的题干不缓存，但**必须**给出一次性降级说明（不能静默变卡）。
    ///
    /// 用小预算注入覆盖分支，避免真的构造 256MiB 字符串。
    #[test]
    fn over_budget_stem_degrades_with_notice_once() {
        // 先清掉可能残留的一次性标记（同一测试线程内）。
        let _ = take_cache_degraded_notice();
        let stem = format!("题干\n![图](data:image/png;base64,{})", "A".repeat(4096));
        let before = PARSE_CALLS.with(|c| c.get());
        let a = parse_cached_with_budget(&stem, 1024);
        let b = parse_cached_with_budget(&stem, 1024);
        let calls = PARSE_CALLS.with(|c| c.get()) - before;
        assert_eq!(calls, 2, "超预算的题干不缓存：两次都必须真实解析");
        assert!(
            !std::rc::Rc::ptr_eq(&a, &b),
            "不缓存时每次返回新的 Rc（不共享）"
        );

        let notice = take_cache_degraded_notice().expect("超预算必须给一次降级说明");
        assert!(notice.contains("缓存预算"), "说明要讲清原因：{notice}");
        assert!(
            take_cache_degraded_notice().is_none(),
            "降级说明只给一次（取走即清空）"
        );
    }

    /// P2：预算内的题干不会误触发降级说明。
    #[test]
    fn in_budget_stem_does_not_degrade() {
        let _ = take_cache_degraded_notice();
        let stem = format!("题干\n![图](data:image/png;base64,{})", "A".repeat(128));
        let _ = parse_cached_with_budget(&stem, 1024 * 1024);
        assert!(
            take_cache_degraded_notice().is_none(),
            "预算内的题干不能报降级"
        );
    }
}

#[cfg(test)]
mod continuation_tests {
    use super::*;

    #[test]
    fn list_continuation_parses_inline_formatting() {
        let blocks = parse("- 第一行\n  **重点** 与 `code`");
        match &blocks[0] {
            Block::List { items, .. } => {
                let spans = &items[0];
                assert!(
                    spans
                        .iter()
                        .any(|s| matches!(s, Span::Bold(t) if t == "重点")),
                    "续行里的加粗要被解析：{spans:?}"
                );
                assert!(
                    spans
                        .iter()
                        .any(|s| matches!(s, Span::Code(t) if t == "code")),
                    "续行里的行内代码要被解析：{spans:?}"
                );
            }
            other => panic!("应为列表：{other:?}"),
        }
    }
}
