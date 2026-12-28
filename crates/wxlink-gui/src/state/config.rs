//! 配置编辑器状态（表单 / 原文双视图共用状态机）。

use crate::dto::ConfigData;
use crate::view::config::{model, FormSection};

/// 配置乐观并发冲突时给用户看的固定说明。
///
/// 放在这里统一管理，保证状态层、界面提示与测试对同一事件说的是同一句话；
/// 出现冲突时绝不能清 `dirty` 或覆盖 `text`，否则用户没保存的字会被静默丢掉。
pub const CONFIG_CONFLICT_MESSAGE: &str = "配置已被其它窗口或程序修改，未覆盖你的修改：为保护未保存编辑，本次保存已取消。请点击「重新加载」加载最新配置后再编辑（你的修改可先复制备份）";

/// 配置面板的两个标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigTab {
    /// 表单：字段是控件，类型由控件保证。
    Form,
    /// 原文：直接编辑 TOML。
    Raw,
}

/// 「模型目录」拉取结果与忙碌状态。
#[derive(Debug, Clone, Default)]
pub struct ModelsQueryState {
    pub busy: bool,
    pub error: Option<String>,
    pub models: Vec<serde_json::Value>,
}

/// 「查询账户余额」结果与忙碌状态。
#[derive(Debug, Clone, Default)]
pub struct BalanceQueryState {
    pub busy: bool,
    pub text: Option<String>,
}

/// 把后端 `bot_models` 的 balance 结果 JSON 转成用户一眼能读懂的中文摘要。
pub fn format_balance_response(data: &serde_json::Value) -> String {
    let mut lines = Vec::new();
    if let Some(avail) = data.get("is_available").and_then(|v| v.as_bool()) {
        if !avail {
            lines.push("注意：服务商返回 is_available=false（账户余额可能已不足）".to_string());
        }
    }
    if let Some(arr) = data.get("balances").and_then(|v| v.as_array()) {
        for b in arr {
            let cur = b.get("currency").and_then(|v| v.as_str()).unwrap_or("CNY");
            let total = b
                .get("total_balance")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let granted = b
                .get("granted_balance")
                .and_then(|v| v.as_str())
                .unwrap_or("0");
            let topped = b
                .get("topped_up_balance")
                .and_then(|v| v.as_str())
                .unwrap_or("0");
            lines.push(format!(
                "可用总余额：{total} {cur}（赠送 {granted} + 充值 {topped}）"
            ));
        }
    }
    if lines.is_empty() {
        "接口已连通，但未返回余额明细字段（该平台返回格式可能与标准 /user/balance 不同）"
            .to_string()
    } else {
        lines.join("\n")
    }
}

#[derive(Debug, Clone)]
pub struct ConfigState {
    pub open: bool,
    pub tab: ConfigTab,
    pub show_api_key: bool,
    pub loading: bool,
    pub saving: bool,
    pub validating: bool,
    pub path: String,
    pub text: String,
    pub form: model::ConfigForm,
    /// 表单二级分区选中状态。放在 `ConfigState` 而不是 `ConfigForm`，
    /// 这样从「原文」切回「表单」重新 `from_toml` 时不会把用户正在看的分区重置掉。
    pub form_section: FormSection,
    /// 「微信本体增强」分类内部选中的子页签（本体增强绘制 / 防撤回通道1 / 通道2 / 留档记录）。
    pub wechat_enhance_sub: crate::state::recall_settings::WeChatEnhanceSub,
    /// 左栏分类筛选关键词（纯界面筛选状态，不写入配置 TOML）。
    pub sidebar_filter: String,
    pub valid: bool,
    pub problems: Vec<String>,
    pub server_error: Option<String>,
    pub parse_error: Option<String>,
    pub apply_error: Option<String>,
    pub dirty: bool,
    pub last_edit_at: Option<std::time::Instant>,
    pub last_validated_text: String,
    /// 最近一次从服务端确认过的已保存 `allow`；None 表示还没读到配置。
    ///
    /// 不能用 `form.allow` 充当白名单徽标依据：用户还没保存的表单改动不会让引擎放行，
    /// 反过来外部改完配置没重拉时，旧表单又会误报「不在白名单」。
    pub saved_allow: Option<Vec<String>>,
    /// 最近一次读取/写入服务端配置时对应的文件修改时间，用于只读地检测外部改配置。
    pub saved_mtime: Option<std::time::SystemTime>,
    /// 最近一次 `config_get`（或保存成功响应）返回的配置内容版本串，保存时作 `base_rev`。
    pub rev: Option<String>,
    /// 严格 bot 启动校验结果：Some(false) 时温和提醒「格式可保存但 bot 暂不能启动」。
    pub bot_valid: Option<bool>,
    pub bot_problems: Vec<String>,
    /// `Some` 表示上一次保存遇到并发冲突（磁盘已被别人改过，本地未覆盖），展示醒目冲突条。
    pub conflict: Option<String>,
    pub models_query: ModelsQueryState,
    pub balance_query: BalanceQueryState,
}

impl Default for ConfigState {
    fn default() -> Self {
        Self {
            open: false,
            tab: ConfigTab::Form,
            show_api_key: false,
            loading: false,
            saving: false,
            validating: false,
            path: String::new(),
            text: String::new(),
            form: model::ConfigForm::default(),
            form_section: FormSection::Basic,
            wechat_enhance_sub: crate::state::recall_settings::WeChatEnhanceSub::default(),
            sidebar_filter: String::new(),
            valid: false,
            problems: Vec::new(),
            server_error: None,
            parse_error: None,
            apply_error: None,
            dirty: false,
            last_edit_at: None,
            last_validated_text: String::new(),
            saved_allow: None,
            saved_mtime: None,
            rev: None,
            bot_valid: None,
            bot_problems: Vec::new(),
            conflict: None,
            models_query: ModelsQueryState::default(),
            balance_query: BalanceQueryState::default(),
        }
    }
}

impl ConfigState {
    /// 打开面板并标记是否需要向 engine 拉取配置。
    pub fn open_panel(&mut self) -> bool {
        self.open = true;
        if self.text.is_empty() {
            self.loading = true;
            true
        } else {
            false
        }
    }

    /// 吸收一次 `config_get` 的返回结果（保留最后一份可用表单以免清空面板）。
    pub fn absorb(&mut self, d: &ConfigData) {
        self.path = d.path.clone();
        self.text = d.text.clone();
        self.valid = d.valid;
        self.problems = d.problems.clone();
        self.server_error = None;
        self.parse_error = None;
        self.apply_error = None;
        self.conflict = None;
        self.rev = d.rev.clone().filter(|r| !r.trim().is_empty());
        self.bot_valid = d.bot_valid;
        self.bot_problems = d.bot_problems.clone();
        self.dirty = false;
        self.last_validated_text = d.text.clone();
        self.saved_allow = Some(if d.valid {
            d.allow.clone()
        } else {
            model::from_toml(&d.text)
                .map(|f| f.allow)
                .unwrap_or_default()
        });
        match model::from_toml(&d.text) {
            Ok(f) => self.form = f,
            Err(e) => self.parse_error = Some(e),
        }
        self.record_disk_mtime();
    }

    /// 记一次编辑。
    pub fn mark_edited(&mut self) {
        self.dirty = true;
        self.last_edit_at = Some(std::time::Instant::now());
    }

    /// 记录当前磁盘上的配置文件 mtime（内部本地文件元数据读取，不接触引擎或微信）。
    pub fn record_disk_mtime(&mut self) {
        self.saved_mtime = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
    }

    /// 当前文本是否需要再校验一次。
    pub fn needs_validate(&self) -> bool {
        self.text != self.last_validated_text
    }

    /// 能否点击保存：有改动 + engine 校验通过 + 本地解析/回写均无错。
    pub fn can_save(&self) -> bool {
        self.dirty
            && self.valid
            && self.parse_error.is_none()
            && self.apply_error.is_none()
            && !self.needs_validate()
            && !self.loading
            && !self.saving
            && !self.validating
    }
}

#[cfg(test)]
mod balance_format_tests {
    use super::format_balance_response;

    #[test]
    fn format_balance_handles_normal_unavailable_and_empty() {
        let ok = serde_json::json!({
            "is_available": true,
            "balances": [{"currency": "CNY", "total_balance": "48.50", "granted_balance": "10.00", "topped_up_balance": "38.50"}]
        });
        let s = format_balance_response(&ok);
        assert!(s.contains("48.50 CNY") && s.contains("38.50"), "{s}");
        assert!(!s.contains("is_available=false"));

        let bad = serde_json::json!({"is_available": false, "balances": []});
        let s2 = format_balance_response(&bad);
        assert!(s2.contains("is_available=false"), "{s2}");
    }
}
