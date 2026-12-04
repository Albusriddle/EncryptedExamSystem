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
    /// 交卷页「按监考要求提交答题卡」三步指引（桌面端锁定页渲染，管理端可引用同一份）。
    ///
    /// **必须是中性文案**：不能把「打开 QQ 群」写成交卡的唯一/必经路径——高风险考试
    /// 常要求现场收卡（见教师手册），把 QQ 群写成流程会让页面与现场要求冲突。
    /// 现在第①步是「如监考提供了群里的答题卡提交链接」的条件句，第③步兜住现场交卡；
    /// 群链接之外只保留「不要用 QQ 直接发文件」这一条否定式提醒。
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
    "交卷后请按监考要求提交答题卡：①如监考提供了群里的答题卡提交链接，请打开链接，\
     在页面里上传这份 .eea 文件（在自动打开的文件夹或下方路径里）；\
     ②看到页面提示上传成功再离开考场（有疑问举手找监考老师）；\
     ③如监考要求现场交卡，请按监考要求把这份 .eea 交给监考老师。\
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

    /// P1-6：交卡指引必须是**中性且兼容两种收卡流程**的文案。
    ///
    /// 旧文案把「打开 QQ 群看提交链接」写成三步里的第一步（必经路径），与
    /// 「高风险考试现场收卡」的教师手册口径冲突：学生照页面做会去找并不存在的群链接。
    /// 这里钉住三件事：
    /// 1. 先给出「按监考要求提交答题卡」的总口径（不预设渠道）；
    /// 2. 群链接是条件句（「如监考提供了…」），并且有现场交卡的兜底步骤；
    /// 3. 不再出现「打开 QQ 群」这种把 QQ 群当唯一入口的表述。
    #[test]
    fn answer_submit_hint_is_neutral_for_both_collection_flows() {
        let hint = &branding().answer_submit_hint;
        assert!(
            hint.starts_with("交卷后请按监考要求提交答题卡"),
            "交卡指引必须先给「按监考要求提交」的总口径（不预设渠道）：{hint}"
        );
        assert!(
            hint.contains("如监考提供了群里的答题卡提交链接"),
            "群内提交链接必须是条件句，不能写成必经步骤：{hint}"
        );
        assert!(
            hint.contains("如监考要求现场交卡") && hint.contains("交给监考老师"),
            "必须给出「现场交卡」流程的兜底指引（高风险考试常用）：{hint}"
        );
        // 「不要用 QQ 直接发文件」是否定式提醒（两种流程都成立），可以保留；
        // 但「打开 QQ 群」是把 QQ 群当唯一入口，必须消失。
        assert!(
            !hint.contains("打开 QQ 群"),
            "交卡指引不得再把「打开 QQ 群」写成必经步骤：{hint}"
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
