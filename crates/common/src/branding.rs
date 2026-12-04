//! 品牌信息：仓库地址、许可证、致谢名单。
//!
//! 单一来源是仓库根的 `branding.json`，编译期用 `include_str!` 注入。
//! 管理端（Python）读同一个文件，两端文案不会漂移。

use std::sync::OnceLock;

/// 原始 JSON 文本（编译期注入）。
pub const BRANDING_JSON: &str = include_str!("../../../branding.json");

/// 单条致谢。
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct Credit {
    pub role: String,
    pub name: String,
    pub url: String,
}

/// 品牌信息。
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct Branding {
    pub product: String,
    pub abbr: String,
    pub repo_url: String,
    pub license: String,
    pub license_name: String,
    pub tagline: String,
    pub credits_title: String,
    pub credits: Vec<Credit>,
    pub star_hint: String,
    /// 交卷页「接下来这样交卡」三步指引（桌面端锁定页渲染，管理端可引用同一份）。
    ///
    /// `serde(default)`：旧版 `branding.json`（仓库外被拷走的那份）没有该字段时
    /// 也要能解析，否则升级后直接 panic 在 `branding()`。
    #[serde(default = "default_answer_submit_hint")]
    pub answer_submit_hint: String,
}

/// 旧 `branding.json` 没有 `answer_submit_hint` 时的兜底文案。
///
/// 必须与仓库根 `branding.json` 里的值保持一致：它只是"文件被替换成旧版"时的保险，
/// 正常发布包里读到的仍是 `branding.json`。
fn default_answer_submit_hint() -> String {
    "接下来这样交卡：①打开 QQ 群，看群中的答题卡提交链接；②点开链接，\
     在页面里上传这份 .eea 文件（在自动打开的文件夹或下方路径里）；\
     ③看到页面提示上传成功再离开考场（有疑问举手找监考老师）。\
     不要用 QQ 直接发文件；删除它会导致无法再次提交。"
        .to_string()
}

impl Branding {
    /// 形如 `保密考试系统（EES）`。
    pub fn display_name(&self) -> String {
        format!("{}（{}）", self.product, self.abbr)
    }
}

/// 取品牌信息。解析失败时 panic：这属于构建期错误，
/// `branding_parses` 测试与构建自检会先拦住。
pub fn branding() -> &'static Branding {
    static CACHE: OnceLock<Branding> = OnceLock::new();
    CACHE.get_or_init(|| serde_json::from_str(BRANDING_JSON).expect("branding.json 解析失败"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branding_parses() {
        let b = branding();
        assert!(!b.product.is_empty());
        assert!(!b.tagline.is_empty());
        assert!(!b.credits.is_empty(), "致谢名单不能为空");
        assert!(
            !b.answer_submit_hint.is_empty(),
            "交卡指引不能为空（旧版 branding.json 由 serde default 兜底）"
        );
        assert!(
            b.answer_submit_hint.contains("答题卡"),
            "交卡指引必须说明交的是答题卡：{}",
            b.answer_submit_hint
        );
        assert!(
            b.answer_submit_hint.contains("删除它会导致无法再次提交"),
            "交卡指引必须写清删除后果：{}",
            b.answer_submit_hint
        );
    }

    /// 兜底文案必须与 `branding.json` 一致：两者漂移时学生看到的内容会随
    /// 「branding.json 是本仓库的还是被换掉的旧版」而不同。
    #[test]
    fn answer_submit_hint_fallback_matches_json() {
        assert_eq!(
            default_answer_submit_hint(),
            branding().answer_submit_hint,
            "serde default 兜底文案与 branding.json 不一致"
        );
    }

    #[test]
    fn repo_url_is_the_expected_one() {
        assert_eq!(
            branding().repo_url,
            "https://github.com/Albusriddle/EncryptedExamSystem"
        );
    }

    /// 弹窗里声明的许可证必须与仓库 LICENSE 文件一致。
    #[test]
    fn license_matches_license_file() {
        let text = include_str!("../../../LICENSE");
        let declared = &branding().license_name;
        assert!(
            text.contains("Apache License") && declared.contains("Apache"),
            "branding 声明 {declared} 与 LICENSE 文件不符"
        );
    }

    #[test]
    fn credits_contain_required_people() {
        let names: Vec<&str> = branding().credits.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"AlbusRiddle"), "缺少创始人: {names:?}");
        assert!(names.contains(&"Stone"), "缺少 Stone: {names:?}");
        assert!(
            names.iter().any(|n| n.contains("Robot")),
            "缺少湖南大学 Robot 工作坊: {names:?}"
        );
        for c in &branding().credits {
            assert!(
                c.url.starts_with("https://github.com/"),
                "链接不合法: {}",
                c.url
            );
        }
    }

    #[test]
    fn star_hint_mentions_star() {
        assert!(branding().star_hint.contains("Star") || branding().star_hint.contains("star"));
    }
}
