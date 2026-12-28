//! bot 侧的 LLM 配置桥接。
//!
//! # 为什么不直接用 `wxlink_ai::llm::LlmConfig`
//!
//! bot 的配置项比 core 的客户端多一个 `enabled` 开关 ——
//! 这个开关是 bot 独有的关注点（"我这次启动要不要用 LLM"），
//! 不该污染 core 的客户端结构。
//!
//! 所以这里定义 bot 侧的配置结构，再转成 core 的。

use serde::{Deserialize, Serialize};

use wxlink_ai::llm::{Client, LlmConfig};
use wxlink_common::defaults;

/// bot 配置里的 `[llm]` 段。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmSettings {
    /// 是否启用。false 时其余字段也要合法（但不会被使用）。
    #[serde(default)]
    pub enabled: bool,

    /// 端点，如 `http://127.0.0.1:3000/v1`
    pub base_url: String,

    /// API key。支持 `\}VAR}` 从环境变量读。
    #[serde(default)]
    pub api_key: String,

    #[serde(default = "d_model")]
    pub model: String,

    /// 人设。
    pub system_prompt: String,

    #[serde(default = "d_max_tokens")]
    pub max_tokens: u32,

    #[serde(default = "d_temp")]
    pub temperature: f32,

    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,

    /// 上下文 token 上限。**写大了会被夹到 150000**。
    ///
    /// # 这是唯一的长度开关
    ///
    /// 原来是 `history_turns`（带几条）+ 无长度限制。那个组合的问题：
    /// 「条数」不是长度单位，1 条长消息能顶 50 条短消息。
    ///
    /// 现在**去掉条数限制**，只留长度限制 —— 它直接对应成本和延迟，
    /// 语义清晰、效果可预测。想省钱就调小它。
    #[serde(default = "d_context_tokens")]
    pub context_tokens: usize,

    /// 最近多少条消息**保原文**（更早的会在超预算时被压缩）。
    #[serde(default = "d_context_recent")]
    pub context_recent: usize,

    /// 遗留的 `history_turns`（按条数带历史）配置项，收下但忽略、不回写。
    ///
    /// 上下文长度现在统一由 `context_tokens` 控制，`history_turns` 不再生效；
    /// 但老配置文件里还有它，GUI 的 `toml_edit` 编辑器也会原样保留它。
    /// 本结构带 `deny_unknown_fields`，不显式声明这个字段会让整个 `[llm]` 解析失败，
    /// 进而让 engine 的 `load_allow()` 返回空 `Vec`，导致手动发送和审批全部被拒。
    /// 这里显式容忍它，同时用 `skip_serializing` 保证序列化时不把它写回配置。
    #[serde(default, rename = "history_turns", skip_serializing)]
    pub legacy_history_turns: Option<toml::Value>,

    /// 在默认活人设（或自定义 `system_prompt`）之后追加的补充人设/偏好指令。
    #[serde(default)]
    pub persona_extra: String,

    /// 单条回复最大字符数上限（超出按字符截断并加 `…`；默认 500）。
    #[serde(default = "d_max_reply_chars")]
    pub max_reply_chars: usize,

    /// 核采样 `top_p`（0~1，可选）：调小可减少同义词乱跳；`None` = 请求体不带该字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,

    /// 话题重复惩罚 `presence_penalty`（-2.0~2.0，可选）：适度正值减少翻来覆去说同一件事。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,

    /// 主模型失败时的备选模型列表（参考 AstrBot / LangBot 的多模型故障转移）。
    ///
    /// 在 TOML 里写成 `[[llm.fallback_models]]` 数组表。每个备选可以只写 `model`
    /// （继承主 `base_url` / `api_key` / `timeout_secs`），也可以写完整 `base_url` + `api_key`
    /// 跨厂商容灾。每个备选在运行期有**独立熔断与冷却**，主模型 429 不会连坐备用通道。
    #[serde(default)]
    pub fallback_models: Vec<FallbackModel>,

    /// 调用配额。不写 = 用默认值（**默认有上限**，不是不限）。
    ///
    /// # 为什么默认启用
    ///
    /// 用户往往在账单出来之后才想起来要限制，那时已经晚了。
    /// 想完全放开就配大数值，或 `enabled = false`。
    /// 输入未命中缓存单价（元/百万 tokens）；None = 内置参考价/默认价。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_input: Option<f64>,
    /// 缓存命中输入单价（元/百万 tokens）；None = 内置参考价或跟随输入单价。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_cache_hit: Option<f64>,
    /// 输出单价（元/百万 tokens）；None = 内置参考价/默认价。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_output: Option<f64>,
    /// 计费模式：`"metered"`（按量，默认）/ `"subscription"`（包月订阅模型，现金 token 账单记 0 防重复扣费，不做本地窗口额度估算）/ `"free"`（本地免费模型）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_mode: Option<String>,
    #[serde(default)]
    pub quota: wxlink_state::quota::QuotaConfig,
}

/// 单个备选模型条目（`[[llm.fallback_models]]`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FallbackModel {
    /// 模型名（必填，非空）。
    pub model: String,
    /// 可选接口地址；留空继承主 `llm.base_url`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// 可选 API Key；留空继承主 `llm.api_key`，支持 `${ENV}`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// 可选超时秒数；留空继承主 `llm.timeout_secs`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// 输入未命中缓存单价覆盖（元/百万 tokens）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_input: Option<f64>,
    /// 缓存命中输入单价覆盖（元/百万 tokens）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_cache_hit: Option<f64>,
    /// 输出单价覆盖（元/百万 tokens）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_output: Option<f64>,
    /// 计费模式：`"metered"`（默认按量）/ `"subscription"`（包月订阅，现金记 0）/ `"free"`（本地免费）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_mode: Option<String>,
}

/// 校验一组计费字段的公共规则（供主模型与备选模型共用）。
fn validate_billing_fields(
    prefix: &str,
    po: wxlink_state::pricing::PriceOverride,
    billing_mode: Option<&str>,
) -> Vec<String> {
    let mut out = po.validate(prefix);
    let bm = billing_mode
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("metered");
    if !matches!(bm, "metered" | "subscription" | "free") {
        out.push(format!("{prefix}.billing_mode 只能是 \"metered\"（按量）、\"subscription\"（包月订阅，现金记 0）或 \"free\"（本地免费），当前为 {bm:?}"));
    }
    out
}

pub fn effective_billing_mode(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim).unwrap_or("metered") {
        "subscription" => "subscription",
        "free" => "free",
        _ => "metered",
    }
}

impl LlmSettings {
    pub fn price_override(&self) -> wxlink_state::pricing::PriceOverride {
        wxlink_state::pricing::PriceOverride {
            input_per_million: self.price_input,
            cache_hit_per_million: self.price_cache_hit,
            output_per_million: self.price_output,
        }
    }
    pub fn billing_mode_str(&self) -> &'static str {
        effective_billing_mode(self.billing_mode.as_deref())
    }

    pub fn validate_sampling_and_fallbacks(&self) -> Vec<String> {
        let mut problems = Vec::new();
        problems.extend(validate_billing_fields(
            "llm",
            self.price_override(),
            self.billing_mode.as_deref(),
        ));
        if let Some(tp) = self.top_p {
            if !tp.is_finite() || !(0.0..=1.0).contains(&tp) {
                problems.push("llm.top_p 必须在 0.0~1.0 之间".to_string());
            }
        }
        if let Some(pp) = self.presence_penalty {
            if !pp.is_finite() || !(-2.0..=2.0).contains(&pp) {
                problems.push("llm.presence_penalty 必须在 -2.0~2.0 之间".to_string());
            }
        }
        for (i, fb) in self.fallback_models.iter().enumerate() {
            let pos = format!("llm.fallback_models[{}]", i + 1);
            if fb.model.trim().is_empty() {
                problems.push(format!("{pos}.model 不能为空"));
            }
            if let Some(url) = fb
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    problems.push(format!(
                        "{pos}.base_url 必须以 https:// 或 http:// 开头（当前：{url}）"
                    ));
                }
            }
            if let Some(k) = fb
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(var) = k.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
                    if std::env::var(var).is_err() {
                        problems.push(format!(
                            "{pos}.api_key 引用的环境变量 {var} 未设置 —— 请先 setx {var} \"...\" 或改填明文"
                        ));
                    }
                }
            }
            if fb.timeout_secs.is_some_and(|t| t == 0 || t > 600) {
                problems.push(format!("{pos}.timeout_secs 必须在 1~600 秒之间"));
            }
            problems.extend(validate_billing_fields(
                &pos,
                wxlink_state::pricing::PriceOverride {
                    input_per_million: fb.price_input,
                    cache_hit_per_million: fb.price_cache_hit,
                    output_per_million: fb.price_output,
                },
                fb.billing_mode.as_deref(),
            ));
        }
        problems
    }
}

fn d_model() -> String {
    defaults::DEFAULT_LLM_MODEL.to_string()
}
fn d_max_tokens() -> u32 {
    defaults::DEFAULT_LLM_MAX_TOKENS
}
fn d_temp() -> f32 {
    defaults::DEFAULT_LLM_TEMPERATURE
}
fn d_timeout() -> u64 {
    defaults::DEFAULT_LLM_TIMEOUT_SECS
}
fn d_context_tokens() -> usize {
    defaults::DEFAULT_CONTEXT_TOKENS
}
fn d_context_recent() -> usize {
    defaults::DEFAULT_CONTEXT_RECENT
}
fn d_max_reply_chars() -> usize {
    500
}

const CUSTOM_PROMPT_WECHAT_GUARD: &str = "\n\n【微信消息输出硬约束】\n\
- 这是实时微信纯文本聊天：严禁使用任何 `（动作）`/`*旁白*` 描写，严禁使用 `||` 或 `｜｜` 拆气泡，也不要使用 Markdown 标题/表格/无序列表。\n\
- 回复开头绝不要加 `我：` 或你自己的名字前缀。";

/// 组合最终发送给模型的完整人设文本（内置活人版 / 自定义 system_prompt + persona_extra）。
pub fn compose_persona(s: &LlmSettings) -> String {
    let custom = !s.system_prompt.trim().is_empty();
    let mut base = if custom {
        let mut p = s.system_prompt.trim().to_string();
        if !p.contains("微信消息输出硬约束") {
            p.push_str(CUSTOM_PROMPT_WECHAT_GUARD);
        }
        p
    } else {
        crate::persona::LIVE.to_string()
    };

    let extra = s.persona_extra.trim();
    if !extra.is_empty() {
        base.push_str("\n\n## 补充人设与对话要求\n");
        base.push_str(extra);
    }
    base
}

/// 按 `[llm]` 配置构造带统一配额/重试/熔断包装的模型执行器 `LlmRunner`（不发任何网络请求）。
///
/// 主回复与心情判断共用这一个 `LlmRunner`，保证所有真实模型调用都计入同一套配额与冷却状态。
fn build_runner_billing(
    model_name: &str,
    po: wxlink_state::pricing::PriceOverride,
    billing_mode: &str,
) -> crate::llm_runner::RunnerBilling {
    let mode = match billing_mode {
        "free" => crate::llm_runner::RunnerBillingMode::Free,
        "subscription" => crate::llm_runner::RunnerBillingMode::Subscription,
        _ => crate::llm_runner::RunnerBillingMode::Metered,
    };
    crate::llm_runner::RunnerBilling {
        model_name: model_name.trim().to_string(),
        price: wxlink_state::pricing::resolve_price(model_name, po),
        mode,
    }
}

pub fn build_llm_runner(
    s: &LlmSettings,
) -> Result<std::sync::Arc<crate::llm_runner::LlmRunner>, String> {
    let client = Client::new_model_client(&s.base_url, &s.api_key, &s.model, s.timeout_secs)?;
    let problems = s.validate_sampling_and_fallbacks();
    if !problems.is_empty() {
        return Err(problems.join("；"));
    }
    let billing = build_runner_billing(&s.model, s.price_override(), s.billing_mode_str());
    Ok(std::sync::Arc::new(
        crate::llm_runner::LlmRunner::new(std::sync::Arc::new(client), s.quota.clone())
            .with_billing(billing),
    ))
}

/// 按主 `[llm]` 配置继承端点/密钥/配额，构建单个备选模型的独立 `LlmRunner`。
pub fn build_fallback_runner(
    base: &LlmSettings,
    fb: &FallbackModel,
) -> Result<std::sync::Arc<crate::llm_runner::LlmRunner>, String> {
    let base_url = fb
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&base.base_url);
    let api_key = fb
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&base.api_key);
    let timeout_secs = fb.timeout_secs.unwrap_or(base.timeout_secs).max(1);
    let client = Client::new_model_client(base_url, api_key, fb.model.trim(), timeout_secs)?;
    let mode_str = fb
        .billing_mode
        .as_deref()
        .map(str::trim)
        .unwrap_or("metered");
    let mode_resolved = match mode_str {
        "subscription" => "subscription",
        "free" => "free",
        _ => "metered",
    };
    let billing = build_runner_billing(
        fb.model.trim(),
        wxlink_state::pricing::PriceOverride {
            input_per_million: fb.price_input,
            cache_hit_per_million: fb.price_cache_hit,
            output_per_million: fb.price_output,
        },
        mode_resolved,
    );
    Ok(std::sync::Arc::new(
        crate::llm_runner::LlmRunner::new(std::sync::Arc::new(client), base.quota.clone())
            .with_billing(billing),
    ))
}
/// 转成 core 的客户端配置并构造客户端。
pub fn build_client(s: &LlmSettings) -> Result<Client, String> {
    let system_prompt = compose_persona(s);
    let cfg = LlmConfig {
        base_url: s.base_url.clone(),
        api_key: s.api_key.clone(),
        model: s.model.clone(),
        system_prompt,
        max_tokens: s.max_tokens,
        temperature: s.temperature,
        timeout_secs: s.timeout_secs,
    };
    Client::new(cfg)
}

/// 把 bot 配置里的上下文参数转成 context 模块的预算配置。
pub fn context_config(s: &LlmSettings) -> crate::context::ContextConfig {
    let identity_name = if s.system_prompt.trim().is_empty() {
        crate::persona::NAME.to_string()
    } else {
        String::new()
    };
    crate::context::ContextConfig {
        max_tokens: s.context_tokens,
        recent_full: s.context_recent,
        identity_name,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_client_from_settings() {
        let s = LlmSettings {
            enabled: true,
            base_url: "http://127.0.0.1:3000/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            system_prompt: "你是阿宁".into(),
            max_tokens: 100,
            temperature: 0.7,
            timeout_secs: 20,
            context_tokens: 150_000,
            context_recent: 8,
            legacy_history_turns: None,
            persona_extra: String::new(),
            max_reply_chars: 500,
            top_p: None,
            presence_penalty: None,
            fallback_models: Vec::new(),
            price_input: None,
            price_cache_hit: None,
            price_output: None,
            billing_mode: None,
            quota: Default::default(),
        };
        assert!(build_client(&s).is_ok());
    }

    #[test]
    fn supports_https_and_rejects_unknown_scheme() {
        let mut s = LlmSettings {
            enabled: true,
            base_url: "https://x/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            system_prompt: "p".into(),
            max_tokens: 1,
            temperature: 0.0,
            timeout_secs: 1,
            context_tokens: 150_000,
            context_recent: 8,
            legacy_history_turns: None,
            persona_extra: String::new(),
            max_reply_chars: 500,
            top_p: None,
            presence_penalty: None,
            fallback_models: Vec::new(),
            price_input: None,
            price_cache_hit: None,
            price_output: None,
            billing_mode: None,
            quota: Default::default(),
        };
        assert!(build_client(&s).is_ok());

        s.base_url = "ftp://x/v1".into();
        let e = build_client(&s).unwrap_err();
        assert!(e.contains("https://"), "{e}");
    }
    #[test]
    fn quota_defaults_are_enabled() {
        // 不写 [llm.quota] 时也必须有上限。
        // 「默认不限」对这个功能是错的：用户往往在账单出来后才想起来限制。
        let s: LlmSettings = toml::from_str(
            r#"
base_url = "http://x/v1"
system_prompt = "p"
"#,
        )
        .expect("最小配置应当可解析");
        assert!(s.quota.enabled, "默认必须启用配额");
        assert!(s.quota.hour_limit() > 0);
        assert!(s.quota.day_limit() > 0);
        assert!(s.quota.cost_limit() > 0.0);
    }

    #[test]
    fn quota_can_be_configured() {
        let s: LlmSettings = toml::from_str(
            r#"
base_url = "http://x/v1"
system_prompt = "p"
[quota]
enabled = true
calls_per_hour = 5
calls_per_day = 20
daily_cost = 1.5
"#,
        )
        .expect("带 quota 段的配置应当可解析");
        assert_eq!(s.quota.hour_limit(), 5);
        assert_eq!(s.quota.day_limit(), 20);
        assert_eq!(s.quota.cost_limit(), 1.5);
    }

    #[test]
    fn quota_can_be_disabled() {
        let s: LlmSettings = toml::from_str(
            r#"
base_url = "http://x/v1"
system_prompt = "p"
[quota]
enabled = false
"#,
        )
        .expect("应当可解析");
        assert!(!s.quota.enabled);
    }

    #[test]
    fn legacy_history_turns_is_tolerated_and_skipped_on_serialize() {
        let s: LlmSettings = toml::from_str(
            r#"
base_url = "http://x/v1"
system_prompt = "p"
history_turns = 6
"#,
        )
        .expect("带遗留 history_turns 的 [llm] 必须能解析");
        assert_eq!(
            s.legacy_history_turns.as_ref().and_then(|v| v.as_integer()),
            Some(6)
        );

        let out = toml::to_string(&s).expect("LlmSettings 必须能序列化");
        assert!(
            !out.contains("history_turns"),
            "skip_serializing 必须生效，不能把遗留键写回: {out}"
        );

        // 其它拼错/未知字段仍须被 deny_unknown_fields 拒绝，不能因兼容旧键而放松。
        let err = toml::from_str::<LlmSettings>(
            "base_url = \"http://x/v1\"\nsystem_prompt = \"p\"\nhistory_truns = 6\n",
        );
        assert!(err.is_err(), "拼错的 history_truns 必须仍然报错");
    }
}
