//! 代码简答题编辑器：语法高亮 + 行号。
//!
//! 只影响显示：`TextEdit` 的底层字符串、答题卡 JSON、加密格式都不变。
//! 语言来自题目的 `code_language`；未知/缺省按纯文本处理。

use std::sync::{Mutex, OnceLock};

use eframe::egui;
use eframe::egui::text::LayoutJob;
use eframe::egui::{Color32, FontId, TextFormat, TextStyle};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

/// 单题代码答案上限（**UTF-8 字节**），与 `gui::code_value` 保持一致。
///
/// 保存侧是唯一权威：真正拒绝答案的是 `gui::code_value`（按 UTF-8 字节）。
/// 编辑器只保留一个**更宽松的字符上限**（4 倍字节上限）做防呆：按字符算的
/// `char_limit(CODE_MAX_BYTES)` 会误伤中文（一字 3 字节，1 MiB 字符≈3 MiB 字节，
/// 能输入却保存不了），完全不设又会让学生在误粘贴几十 MB 时先卡住界面。
pub const CODE_MAX_BYTES: usize = 1024 * 1024;
/// 超过此大小不做语法分析，只显示等宽文本，避免每帧解析 1 MiB。
const HIGHLIGHT_MAX_BYTES: usize = 256 * 1024;
/// 单行渲染宽度上限，避免极端长行创建超大 Galley。
const MAX_EDIT_WIDTH: f32 = 4096.0;

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn themes() -> &'static ThemeSet {
    static SET: OnceLock<ThemeSet> = OnceLock::new();
    SET.get_or_init(ThemeSet::load_defaults)
}

fn theme(ui: &egui::Ui) -> &'static Theme {
    let set = themes();
    let name = if ui.visuals().dark_mode {
        "base16-ocean.dark"
    } else {
        "InspiredGitHub"
    };
    set.themes
        .get(name)
        .or_else(|| set.themes.values().next())
        .expect("syntect 默认主题不应为空")
}

struct CacheEntry {
    key: u64,
    galley: std::sync::Arc<egui::Galley>,
}

/// 小型 LRU：一份试卷可能有多道 code 题，单条缓存会互相冲刷。
const CACHE_MAX: usize = 8;
static CACHE: Mutex<Vec<CacheEntry>> = Mutex::new(Vec::new());

fn cache_key(text: &str, language: Option<&str>, width: f32, dark: bool) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(text.as_bytes());
    h.update(language.unwrap_or("").as_bytes());
    h.update(&width.to_bits().to_le_bytes());
    h.update(&[u8::from(dark)]);
    u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap())
}

fn line_count(text: &str) -> usize {
    text.lines().count().max(1) + usize::from(text.ends_with('\n'))
}

fn monospace(ui: &egui::Ui) -> FontId {
    TextStyle::Monospace.resolve(ui.style())
}

fn text_format(ui: &egui::Ui, color: Color32) -> TextFormat {
    TextFormat::simple(monospace(ui), color)
}

fn plain_job(ui: &egui::Ui, text: &str) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.append(text, 0.0, text_format(ui, ui.visuals().text_color()));
    job
}

/// 生成语法高亮后的 LayoutJob；`text` 内容不会改变。
/// 从题干第一个 fenced code block 的语言标记推断代码语言。
pub fn infer_language(stem: &str) -> Option<&'static str> {
    for line in stem.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("```") else {
            continue;
        };
        let token = rest.trim().to_ascii_lowercase();
        return match token.as_str() {
            "python" | "py" => Some("python"),
            "c" => Some("c"),
            "cpp" | "c++" | "cxx" => Some("cpp"),
            "java" => Some("java"),
            "rust" | "rs" => Some("rust"),
            "javascript" | "js" => Some("javascript"),
            "typescript" | "ts" => Some("typescript"),
            "go" | "golang" => Some("go"),
            "sql" => Some("sql"),
            "bash" | "sh" | "shell" => Some("bash"),
            _ => None,
        };
    }
    None
}

/// 按**代码内容**猜测语言（只在学生点“自动识别语言”时调用）。
///
/// 顺序：题干围栏 → 内容特征。识别不出返回 `None`，绝不猜。
pub fn detect_language(stem: &str, code: &str) -> Option<&'static str> {
    // 按钮语义是“按代码内容识别”，所以内容优先；题干围栏只作最后兜底。
    let lower = code.to_ascii_lowercase();
    let has = |needle: &str| lower.contains(needle);
    if has("#include <iostream>") || has("std::") || has("using namespace std") {
        return Some("cpp");
    }
    if has("#include <stdio.h>") || has("int main(") || has("printf(") || has("scanf(") {
        return Some("c");
    }
    if has("public static void")
        || has("system.out.println")
        || has("import java.")
        || has("public class ")
        || has("private class ")
    {
        return Some("java");
    }
    if has("fn main") || has("let mut ") || has("impl ") || has("println!(") {
        return Some("rust");
    }
    if has("package main") || has("func main(") || has("fmt.println") {
        return Some("go");
    }
    if has("interface ") && (has(": string") || has(": number")) {
        return Some("typescript");
    }
    if has("function ") || has("console.log(") || has("=>") || has("const ") {
        return Some("javascript");
    }
    if has("#!/bin/bash") || has("#!/bin/sh") || has("echo $") {
        return Some("bash");
    }
    if lower.trim_start().starts_with("select ") || has("select ") && has(" from ") {
        return Some("sql");
    }
    // Python 的块以冒号结尾（class A: / def f():），Java 用大括号。
    for line in lower.lines() {
        let t = line.trim();
        if (t.starts_with("class ") || t.starts_with("def ")) && t.ends_with(':') {
            return Some("python");
        }
    }
    if has("def ") || has("import ") || has("print(") || has("if __name__") || has("self.") {
        return Some("python");
    }
    // 内容认不出时，退回题干围栏。
    infer_language(stem)
}

fn highlighted_job(ui: &egui::Ui, text: &str, language: Option<&str>) -> LayoutJob {
    if text.len() > HIGHLIGHT_MAX_BYTES {
        return plain_job(ui, text);
    }
    let Some(language) = language else {
        return plain_job(ui, text);
    };
    let syntaxes = syntaxes();
    let Some(syntax) = syntaxes.find_syntax_by_token(language) else {
        return plain_job(ui, text);
    };
    let mut highlighter = HighlightLines::new(syntax, theme(ui));
    let mut job = LayoutJob::default();
    let font = monospace(ui);
    for line in LinesWithEndings::from(text) {
        let Ok(ranges) = highlighter.highlight_line(line, syntaxes) else {
            return plain_job(ui, text);
        };
        for (style, piece) in ranges {
            let color =
                Color32::from_rgb(style.foreground.r, style.foreground.g, style.foreground.b);
            let mut fmt = TextFormat::simple(font.clone(), color);
            fmt.italics = style.font_style.contains(FontStyle::ITALIC);
            fmt.underline = if style.font_style.contains(FontStyle::UNDERLINE) {
                egui::Stroke::new(1.0_f32, color)
            } else {
                egui::Stroke::NONE
            };
            job.append(piece, 0.0, fmt);
        }
    }
    job
}

/// 代码编辑器的渲染结果。
pub struct CodeEditorOutcome {
    pub response: egui::Response,
    /// 学生本帧**显式**改了语言时返回新值（用于写入答题卡）。
    pub chosen_language: Option<String>,
}

/// 读取“自动识别语言”的提示。
///
/// egui 的 `get_temp`/`insert_temp` 按 `TypeId` 存取值：这里必须**存取同一类型**
/// （`String`），否则读回永远是 `None`，提示只显示一帧——v1.3.0 的真实 bug。
fn load_hint(ui: &egui::Ui, id: egui::Id) -> Option<String> {
    ui.data(|d| d.get_temp::<String>(id))
        .filter(|s| !s.is_empty())
}

fn save_hint(ui: &egui::Ui, id: egui::Id, hint: Option<&str>) {
    ui.data_mut(|d| d.insert_temp(id, hint.unwrap_or("").to_string()));
}

/// 决定本次显示用哪种语言。
///
/// 优先级：学生已选（且在允许范围内）→ 老师允许的第一个 → 题干围栏 → 无。
/// **内容启发式不在此自动触发**，只有学生点“自动识别语言”才会用。
fn effective_language(allowed: &[String], stored: Option<&str>, stem: &str) -> Option<String> {
    if let Some(s) = stored
        && (allowed.is_empty() || allowed.iter().any(|a| a == s))
    {
        return Some(s.to_string());
    }
    if let Some(first) = allowed.first() {
        return Some(first.clone());
    }
    infer_language(stem).map(str::to_string)
}

/// 渲染代码编辑器：语言选择 + 行号 + 语法高亮。
///
/// - `allowed`：老师允许的语言；1 个只读、多个可选、空表示未限制；
/// - `stored`：学生此前显式选择并保存在答题卡里的语言；
/// - 内容启发式只在“自动识别语言”按钮被点击时运行。
#[allow(clippy::too_many_arguments)]
pub fn render_code_editor(
    ui: &mut egui::Ui,
    text: &mut String,
    editable: bool,
    idx: usize,
    allowed: &[String],
    stored: Option<&str>,
    stem: &str,
) -> CodeEditorOutcome {
    let mut chosen_language: Option<String> = None;
    let hint_id = egui::Id::new(("code_lang_hint", idx));
    let mut hint: Option<String> = load_hint(ui, hint_id);
    let current = effective_language(allowed, stored, stem);

    // ---- 语言选择行 ----
    ui.horizontal_wrapped(|ui| {
        ui.label("语言：");
        if allowed.len() == 1 || !editable {
            // 只允许一种，或已交卷/回看：只读灰色显示，不给选择机会。
            let text = current
                .as_deref()
                .map(display_name)
                .unwrap_or_else(|| "未选择".to_string());
            ui.add_enabled(false, egui::Label::new(egui::RichText::new(text).weak()));
        } else {
            let current_label = current
                .as_deref()
                .map(display_name)
                .unwrap_or_else(|| "请选择".to_string());
            let mut next: Option<String> = None;
            egui::ComboBox::from_id_salt(("code_lang", idx))
                .selected_text(current_label)
                .width(150.0)
                .show_ui(ui, |ui| {
                    let options: Vec<&str> = if allowed.is_empty() {
                        crate::code_editor::ALL_LANGUAGES.to_vec()
                    } else {
                        allowed.iter().map(String::as_str).collect()
                    };
                    for lang in options {
                        let selected = current.as_deref() == Some(lang);
                        if ui.selectable_label(selected, display_name(lang)).clicked() {
                            next = Some(lang.to_string());
                        }
                    }
                });
            if let Some(lang) = next {
                chosen_language = Some(lang);
                hint = None;
            }
        }

        // 自动识别：单语言题没有意义；只读状态下也不允许改。
        if allowed.len() != 1 && editable {
            if ui.button("自动识别语言").clicked() {
                if text.trim().is_empty() {
                    hint = Some("请先粘贴代码，再自动识别。".to_string());
                } else if let Some(lang) = detect_language(stem, text) {
                    if allowed.is_empty() || allowed.iter().any(|a| a == lang) {
                        chosen_language = Some(lang.to_string());
                        hint = Some(format!("已识别为 {}", display_name(lang)));
                    } else {
                        let names: Vec<String> = allowed.iter().map(|a| display_name(a)).collect();
                        hint = Some(format!(
                            "识别为 {}，但本题只允许 {}",
                            display_name(lang),
                            names.join(" / ")
                        ));
                    }
                } else {
                    hint = Some("未能识别语言，请手动选择。".to_string());
                }
            }
        } else if allowed.len() == 1 {
            hint = None;
        }

        if allowed.is_empty() {
            ui.label(
                egui::RichText::new("本题老师出题时未限制语言，请以考场老师通知为准。")
                    .size(12.0)
                    .color(ui.visuals().warn_fg_color),
            );
        }
    });

    if let Some(msg) = &hint {
        ui.label(
            egui::RichText::new(msg)
                .size(12.0)
                .color(ui.visuals().weak_text_color()),
        );
    }
    save_hint(ui, hint_id, hint.as_deref());

    let language = effective_language(allowed, stored, stem);
    let language = language.as_deref();

    let lines = line_count(text);
    let line_numbers = (1..=lines)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let gutter_color = ui.visuals().weak_text_color();

    let font = monospace(ui);
    let char_w = ui.fonts(|f| f.glyph_width(&font, ' '));
    let max_chars = text.lines().map(|l| l.chars().count()).max().unwrap_or(1);
    let edit_width = ((max_chars as f32 + 2.0) * char_w).clamp(240.0, MAX_EDIT_WIDTH);

    let mut response = None;
    ui.horizontal_top(|ui| {
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(line_numbers)
                .monospace()
                .color(gutter_color)
                .size(font.size),
        );
        ui.add_space(4.0);
        egui::ScrollArea::horizontal()
            .id_salt(("code_scroll", idx))
            .show(ui, |ui| {
                let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
                    let dark = ui.visuals().dark_mode;
                    let key = cache_key(text, language, wrap_width, dark);
                    if let Ok(mut cache) = CACHE.lock()
                        && let Some(pos) = cache.iter().position(|e| e.key == key)
                    {
                        let entry = cache.remove(pos);
                        let galley = entry.galley.clone();
                        cache.push(entry);
                        return galley;
                    }
                    let mut job = highlighted_job(ui, text, language);
                    job.wrap.max_width = wrap_width;
                    let galley = ui.fonts(|f| f.layout_job(job));
                    if let Ok(mut cache) = CACHE.lock() {
                        if cache.len() >= CACHE_MAX {
                            cache.remove(0);
                        }
                        cache.push(CacheEntry {
                            key,
                            galley: galley.clone(),
                        });
                    }
                    galley
                };
                response = Some(
                    ui.add_enabled(
                        editable,
                        egui::TextEdit::multiline(text)
                            .id(egui::Id::new(("answer_editor", idx)))
                            .code_editor()
                            // 防呆上限（不是权威口径）：权威判定在保存时按 UTF-8 字节。
                            // 取 4 倍是为了「中文也不会被提前截断」，同时挡住误粘贴几十 MB。
                            .char_limit(CODE_MAX_BYTES.saturating_mul(4))
                            .desired_rows(lines)
                            .desired_width(edit_width)
                            .layouter(&mut layouter)
                            .hint_text(format!(
                                "请粘贴完整代码，保留缩进；本题由老师人工评阅（上限 {} KiB，按字节计）",
                                CODE_MAX_BYTES / 1024
                            )),
                    ),
                );
            });
    });

    // 旧实现在这里 `expect("代码编辑器必须渲染一次")`：当前 egui 一定执行
    // ScrollArea 闭包，所以不可达；但它是**渲染线程上唯一一个输入无关的 panic 路径**，
    // egui 升级/布局提前返回就会让考场里的程序崩溃（P3）。兜底分配一个空 Response，
    // 绝不 panic（这个 Response 只被调用方用于 `changed()`，占位不会误报修改）。
    let response =
        response.unwrap_or_else(|| ui.allocate_response(egui::Vec2::ZERO, egui::Sense::hover()));

    CodeEditorOutcome {
        response,
        chosen_language,
    }
}

/// 全部受支持语言的展示顺序（老师未限制时使用）。
///
/// **直接引用 `common::model::CODE_LANGUAGES`**：这里曾经是同一份 11 种语言的拷贝，
/// common 增删语言时客户端会静默不同步（渲染/可选清单与答题卡校验的
/// `set_chosen_language` 白名单分叉，学生选了新语言却保存失败）。
pub const ALL_LANGUAGES: &[&str] = &common::model::CODE_LANGUAGES;

/// 语言内部名 → 界面显示名。
pub fn display_name(lang: &str) -> String {
    match lang {
        "python" => "Python".into(),
        "c" => "C".into(),
        "cpp" => "C++".into(),
        "java" => "Java".into(),
        "rust" => "Rust".into(),
        "javascript" => "JavaScript".into(),
        "typescript" => "TypeScript".into(),
        "go" => "Go".into(),
        "sql" => "SQL".into(),
        "bash" => "Bash".into(),
        "text" => "纯文本".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_ui(f: impl FnOnce(&mut egui::Ui)) {
        let mut f = Some(f);
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(f) = f.take() {
                    f(ui);
                }
            });
        });
    }

    #[test]
    fn line_count_includes_trailing_blank_line() {
        assert_eq!(line_count(""), 1);
        assert_eq!(line_count("a"), 1);
        assert_eq!(line_count("a\nb"), 2);
        assert_eq!(line_count("a\n"), 2);
    }

    #[test]
    fn highlight_preserves_every_character() {
        let code = "def f(x):\n\treturn \"a\\\\tb\"  # 中文\n";
        run_ui(|ui| {
            let job = highlighted_job(ui, code, Some("python"));
            assert_eq!(job.text, code);
        });
    }

    #[test]
    fn infer_language_from_fenced_stem() {
        assert_eq!(infer_language("```python\nprint(1)\n```"), Some("python"));
        assert_eq!(infer_language("```cpp\nint x;\n```"), Some("cpp"));
        assert_eq!(infer_language("no fence"), None);
    }

    #[test]
    fn detect_language_from_content() {
        assert_eq!(
            detect_language("样例输出", "#include <stdio.h>\nint main(void){}\n"),
            Some("c")
        );
        assert_eq!(
            detect_language("样例输出", "#include <iostream>\nstd::cout << 1;"),
            Some("cpp")
        );
        assert_eq!(
            detect_language("样例输出", "def f(x):\n    return x\n"),
            Some("python")
        );
        assert_eq!(detect_language("样例输出", "完全看不懂的一段话"), None);
    }

    #[test]
    fn effective_language_priority() {
        let allowed = vec!["c".to_string(), "cpp".to_string()];
        // 学生已选且在允许范围内 → 用学生的
        assert_eq!(
            effective_language(&allowed, Some("cpp"), "").as_deref(),
            Some("cpp")
        );
        // 学生选择越权 → 回退老师第一个允许项
        assert_eq!(
            effective_language(&allowed, Some("python"), "").as_deref(),
            Some("c")
        );
        // 没选 → 老师第一个允许项
        assert_eq!(effective_language(&allowed, None, "").as_deref(), Some("c"));
        // 允许为空 → 用题干围栏
        assert_eq!(
            effective_language(&[], None, "```python\nx\n```").as_deref(),
            Some("python")
        );
    }

    #[test]
    fn hint_survives_across_frames() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("hint-probe");
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 200.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                save_hint(ui, id, Some("已识别为 C"));
            });
        });
        let mut read = None;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                read = load_hint(ui, id);
            });
        });
        assert_eq!(
            read.as_deref(),
            Some("已识别为 C"),
            "提示必须能跨帧读回（v1.3.0 曾因存取类型不一致只显示一帧）"
        );
    }

    #[test]
    fn detect_language_prefers_code_over_stem_fence() {
        // 题干写着 python，但代码明显是 C：按“代码内容”应识别为 C。
        let stem = "```python\n样例\n```";
        assert_eq!(
            detect_language(stem, "#include <stdio.h>\nint main(void){}"),
            Some("c")
        );
        // 内容认不出时才退回围栏。
        assert_eq!(detect_language(stem, "看不懂"), Some("python"));
    }

    #[test]
    fn java_class_is_not_python() {
        assert_eq!(detect_language("", "public class A { }"), Some("java"));
        assert_eq!(detect_language("", "class A:\n    pass"), Some("python"));
    }

    #[test]
    fn unknown_language_falls_back_to_plain_text() {
        let code = "some code\n";
        run_ui(|ui| {
            let job = highlighted_job(ui, code, Some("not-a-language"));
            assert_eq!(job.text, code);
        });
    }

    /// C-P3-10：客户端的可选语言清单必须直接引用 common 的唯一来源。
    ///
    /// 旧实现是同一份 11 种语言的拷贝：common 增删语言后客户端静默不同步，
    /// 学生选了新语言却可能通不过答题卡的 `set_chosen_language` 白名单。
    #[test]
    fn language_list_comes_from_common() {
        assert_eq!(
            ALL_LANGUAGES,
            &common::model::CODE_LANGUAGES[..],
            "客户端语言清单必须与 common::model::CODE_LANGUAGES 完全一致"
        );
        // 每个语言都要有显示名（不能出现内部名直接裸露）。
        for lang in ALL_LANGUAGES {
            assert!(
                !display_name(lang).is_empty() && display_name(lang) != *lang,
                "语言 {lang} 缺少界面显示名"
            );
        }
    }

    /// P3：渲染末尾曾经 `expect("代码编辑器必须渲染一次")`，是生产 panic 路径。
    /// 三种边界输入（未限制语言 / 只读 / 超过高亮上限的超长文本）都必须安全渲染。
    #[test]
    fn renders_safely_for_edge_inputs() {
        // 1) 空允许语言 + 无题干围栏：显示"未选择"，不 panic。
        let mut text = String::new();
        let mut response_ok = false;
        run_ui(|ui| {
            let outcome = render_code_editor(ui, &mut text, true, 1, &[], None, "题干没有围栏");
            let _ = outcome.response;
            response_ok = outcome.chosen_language.is_none();
        });
        assert!(response_ok, "渲染必须安全返回（不能 panic）");

        // 2) 只读（已交卷/回看）：仍然渲染，不改内容。
        let code = "def f():\n    return 1\n".to_string();
        let mut text = code.clone();
        run_ui(|ui| {
            let outcome =
                render_code_editor(ui, &mut text, false, 2, &["python".to_string()], None, "");
            assert!(outcome.chosen_language.is_none());
        });
        assert_eq!(text, code, "只读渲染不能改动文本");

        // 3) 超过 HIGHLIGHT_MAX_BYTES（走"不高亮、只等宽文本"分支）：不 panic。
        let long = "x".repeat(80) + "\n";
        let mut text = long.repeat((HIGHLIGHT_MAX_BYTES / long.len()) + 64);
        assert!(
            text.len() > HIGHLIGHT_MAX_BYTES,
            "用例必须超过高亮上限：{}",
            text.len()
        );
        run_ui(|ui| {
            let outcome = render_code_editor(ui, &mut text, true, 3, &[], None, "");
            assert!(outcome.chosen_language.is_none());
        });
    }
}
