//! 回复策略 —— 规则优先，规则不中再交给 LLM。
//!
//! # 为什么要"规则优先"
//!
//! 三件事只有规则能做，LLM 做不了：
//!
//! 1. **确定性**：`"ping" -> "pong"` 这种事不该花 2 秒和 token 去问模型
//! 2. **延迟**：规则 0 毫秒，LLM 约 1.5~2 秒
//! 3. **成本**：每条消息都调模型，账单会涨得很快
//!
//! 所以顺序是：**精确规则 -> 包含规则 ->（可选）LLM -> 兜底**。
//!
//! # LLM 失败怎么办
//!
//! **绝不因为模型调不通就不回。** 顺序降级：
//!
//! ```text
//! LLM 成功      -> 用模型回复
//! LLM 失败/超时 -> 用 fallback（如果配了）
//! 都没配        -> 不回（保持"没命中就沉默"的默认）
//! ```
//!
//! bot 是常驻服务，一次网络抖动不该让它沉默一整天。

use std::collections::HashMap;

use wxlink_ai::llm::{ChatMessage, Client};
use wxlink_state::quota::QuotaConfig;

use crate::config::{BotConfig, SessionConfig};
use crate::context::{ContextConfig, Prepared, Turn};
use crate::llm_bridge::LlmSettings;
use crate::rules::RuleSet;

/// 启用 LLM 时，包含规则只对这么长的消息生效。
///
/// 超过这个长度的消息一律交给 LLM —— 它更可能包含具体问题，
/// 而短消息（"在吗"、"好的"）用规则秒回更合适。
///
/// 12 这个数字的依据：常见寒暄/确认类消息基本都在 10 字以内，
/// 而"帮我看看xxx报错"这类带具体诉求的通常超过 15 字。
const SHORT_MESSAGE_CHARS: usize = 12;

/// 一次回复的来源，用于日志和统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplySource {
    /// 精确规则命中
    Exact,
    /// 包含规则命中
    Contains,
    /// 正则规则命中
    Regex,
    /// 会话内斜杠指令响应（本地生成，不过模型）
    Command,
    /// LLM 生成
    Llm,
    /// 兜底文本
    Fallback,
}

impl ReplySource {
    pub fn label(&self) -> &'static str {
        match self {
            ReplySource::Exact => "规则(精确)",
            ReplySource::Contains => "规则(包含)",
            ReplySource::Regex => "规则(正则)",
            ReplySource::Command => "指令",
            ReplySource::Llm => "LLM",
            ReplySource::Fallback => "兜底",
        }
    }

    /// 协议 / 持久化里的小写来源标识。
    ///
    /// 和 `label()` 分开：`label()` 给人看（中文），`code()` 给 GUI / decision
    /// 事件 / 草稿队列用。大小写不一致会让 GUI 的来源标签匹配全部落空且不报错。
    pub fn code(&self) -> &'static str {
        match self {
            ReplySource::Exact => "exact",
            ReplySource::Contains => "contains",
            ReplySource::Regex => "regex",
            ReplySource::Command => "command",
            ReplySource::Llm => "llm",
            ReplySource::Fallback => "fallback",
        }
    }
}

/// 一条回复。
#[derive(Debug, Clone)]
pub struct Decision {
    pub text: String,
    pub source: ReplySource,
    /// LLM 耗时（毫秒），规则命中时为 None
    pub llm_ms: Option<u64>,
}

/// 单个目标（全局基线或某个会话覆盖）编译后的回复配置。
///
/// # 为什么人设和 Client 必须绑在一起
///
/// 人设是作为 `system` 消息在构造 `Client` 时就定下的；
/// 只换 `persona` 字符串却继续用全局客户端，模型实际收到的还是全局人设。
/// 所以每个有覆盖的会话自己编译一份 Profile，客户端也按该会话的人设构建。
struct Profile {
    rules: RuleSet,
    llm: Option<Client>,
    fallback: Option<String>,
    /// 多条轮换兜底回复（非空时优先按顺序轮换）。
    fallbacks: Vec<String>,
    fallback_idx: std::sync::atomic::AtomicUsize,
    /// 单条回复最大字符数。
    max_reply_chars: usize,
    /// 是否用 LLM
    use_llm: bool,
    /// 人设原文（system 消息的正文，由 context 模块拼上场景说明）。
    persona: String,
    /// 上下文预算（token 上限、压缩策略）。
    context_cfg: ContextConfig,
    /// 调用配额配置
    quota: QuotaConfig,
}

/// 回复策略。
///
/// 顶层配置编译成 `base`，`[sessions."<发送目标>"]` 各编译成一份覆盖。
/// 会话级状态（如兜底轮换下标）独立持有：一个会话轮换不该打乱另一个会话的节奏。
pub struct Responder {
    base: Profile,
    sessions: HashMap<String, Profile>,
    /// LLM 为什么没启用（None = 正常，或压根没配）。
    llm_disabled_reason: Option<String>,
}

impl Profile {
    /// 编译一份目标配置。
    ///
    /// `target = None` 是全局基线；`Some(t)` 叠加该会话的覆盖。
    /// `llm_settings` 是原始 `[llm]` 段 —— 即便 `enabled = false` 也参与
    /// 人设/上下文组装，配置编辑器和试算界面仍要看到人设长什么样。
    fn build(
        cfg: &BotConfig,
        target: Option<&str>,
        llm_settings: Option<&LlmSettings>,
        base_client: Option<&Client>,
        use_llm: bool,
    ) -> Self {
        let session = target.and_then(|t| cfg.session(t));
        let rules = match target {
            Some(t) => RuleSet::for_target(cfg, t),
            None => RuleSet::new(cfg),
        };
        let fallback = session
            .and_then(|s| s.fallback.clone())
            .or_else(|| cfg.fallback.clone());
        // 会话只写了 `fallback` 时不能继续沿用全局 `fallbacks`：
        // 轮换列表在 `pick_fallback` 里优先于单条兜底，会把会话兜底整条遮住。
        let fallbacks = match session {
            Some(s) => match &s.fallbacks {
                Some(list) => clean_fallbacks(list),
                None if s.fallback.is_some() => Vec::new(),
                None => clean_fallbacks(&cfg.fallbacks),
            },
            None => clean_fallbacks(&cfg.fallbacks),
        };

        let mut effective = llm_settings.map(|base| match session {
            Some(s) => session_llm_settings(base, s),
            None => base.clone(),
        });
        let mut llm = if use_llm { base_client.cloned() } else { None };
        if use_llm && session.is_some_and(session_overrides_persona) {
            if let (Some(eff), Some(base)) = (effective.as_ref(), llm_settings) {
                match crate::llm_bridge::build_client(eff) {
                    Ok(client) => llm = Some(client),
                    Err(e) => {
                        eprintln!(
                            "[LLM] 会话 {} 的人设覆盖构建客户端失败，该会话沿用全局人设: {e}",
                            target.unwrap_or("")
                        );
                        // 人设一起回退到全局：否则 system 预览与客户端实际人设不一致
                        effective = Some(base.clone());
                        llm = base_client.cloned();
                    }
                }
            }
        }

        let (persona, context_cfg, max_reply_chars, quota) = match &effective {
            Some(eff) => (
                crate::llm_bridge::compose_persona(eff),
                crate::llm_bridge::context_config(eff),
                eff.max_reply_chars,
                eff.quota.clone(),
            ),
            None => (
                String::new(),
                ContextConfig::default(),
                500,
                QuotaConfig::default(),
            ),
        };

        Self {
            rules,
            llm,
            fallback,
            fallbacks,
            fallback_idx: std::sync::atomic::AtomicUsize::new(0),
            max_reply_chars,
            use_llm,
            persona,
            context_cfg,
            quota,
        }
    }

    /// 构造带当前本地时间戳的上下文配置。
    fn context_config_now(&self) -> ContextConfig {
        let mut cfg = self.context_cfg.clone();
        if cfg.now_unix.is_none() {
            cfg.now_unix = Some(crate::context::unix_now());
        }
        cfg
    }

    fn match_rule(&self, trimmed: &str) -> Option<Decision> {
        if let Some(r) = self.rules.match_exact(trimmed) {
            return Some(Decision {
                text: r.to_string(),
                source: ReplySource::Exact,
                llm_ms: None,
            });
        }
        let contains_ok = if self.use_llm {
            trimmed.chars().count() <= SHORT_MESSAGE_CHARS
        } else {
            true
        };
        if contains_ok {
            if let Some(r) = self.rules.match_contains(trimmed) {
                return Some(Decision {
                    text: r.to_string(),
                    source: ReplySource::Contains,
                    llm_ms: None,
                });
            }
        }
        None
    }

    fn pick_fallback(&self) -> Option<Decision> {
        if !self.fallbacks.is_empty() {
            let i = self
                .fallback_idx
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let chosen = &self.fallbacks[i % self.fallbacks.len()];
            return Some(Decision {
                text: chosen.clone(),
                source: ReplySource::Fallback,
                llm_ms: None,
            });
        }
        self.fallback.as_ref().map(|f| Decision {
            text: f.clone(),
            source: ReplySource::Fallback,
            llm_ms: None,
        })
    }

    /// 决定怎么回复（**简单入口**，不做上下文压缩）。
    ///
    /// 正式路径请用 `decide_with_context`；这个入口保留给 `--test-llm`
    /// 联调和已有调用方的向后兼容。
    fn decide(&self, user_text: &str, history: &[ChatMessage]) -> Option<Decision> {
        let trimmed = user_text.trim();

        if let Some(d) = self.match_rule(trimmed) {
            return Some(d);
        }

        // 3) LLM
        if let Some(client) = &self.llm {
            match wxlink_state::quota::check(&self.quota) {
                Ok(()) => match client.reply(history, trimmed) {
                    Ok(reply) => {
                        let chars_in: usize = trimmed.chars().count()
                            + history
                                .iter()
                                .map(|m| m.content.chars().count())
                                .sum::<usize>();
                        wxlink_state::quota::consume(
                            &self.quota,
                            chars_in,
                            reply.text.chars().count(),
                        );
                        return Some(Decision {
                            text: wxlink_ai::llm::clean_reply_with_limit(
                                &reply.text,
                                self.max_reply_chars,
                            ),
                            source: ReplySource::Llm,
                            llm_ms: Some(reply.elapsed_ms),
                        });
                    }
                    Err(e) => {
                        println!("  [LLM] 调用失败，降级处理: {e}");
                    }
                },
                Err(exceeded) => {
                    println!("  [LLM] 配额已满，本次跳过模型：{exceeded}");
                }
            }
        }

        // 4) 兜底（支持多条轮换）
        self.pick_fallback()
    }

    fn decide_with_context(&self, current: &Turn, ctx: &Prepared) -> Option<Decision> {
        let text = ctx.current_text.trim();
        let _ = current; // 原文以 ctx.current_text 为准

        if let Some(d) = self.match_rule(text) {
            return Some(d);
        }

        if let Some(client) = &self.llm {
            match wxlink_state::quota::check(&self.quota) {
                Ok(()) => {
                    match client.complete_with_limit(ctx.messages.clone(), self.max_reply_chars) {
                        Ok(reply) => {
                            let chars_in: usize =
                                ctx.messages.iter().map(|m| m.content.chars().count()).sum();
                            wxlink_state::quota::consume(
                                &self.quota,
                                chars_in,
                                reply.text.chars().count(),
                            );
                            return Some(Decision {
                                text: reply.text,
                                source: ReplySource::Llm,
                                llm_ms: Some(reply.elapsed_ms),
                            });
                        }
                        Err(e) => {
                            println!("  [LLM] 调用失败，降级处理: {e}");
                        }
                    }
                }
                Err(exceeded) => {
                    println!("  [LLM] 配额已满，本次跳过模型：{exceeded}");
                }
            }
        }

        self.pick_fallback()
    }
}

/// 会话覆盖后的人设设置。
///
/// `system_prompt` 写了就整段替换（空串 = 用内置活人设，可把全局的
/// 自定义人设改回内置）；`persona_extra` 非空时追加在全局补充要求之后。
fn session_llm_settings(base: &LlmSettings, session: &SessionConfig) -> LlmSettings {
    let mut eff = base.clone();
    if let Some(prompt) = &session.system_prompt {
        eff.system_prompt = prompt.clone();
    }
    if let Some(extra) = &session.persona_extra {
        let extra = extra.trim();
        if !extra.is_empty() {
            let base_extra = eff.persona_extra.trim();
            eff.persona_extra = if base_extra.is_empty() {
                extra.to_string()
            } else {
                format!("{base_extra}\n{extra}")
            };
        }
    }
    eff
}

fn session_overrides_persona(s: &SessionConfig) -> bool {
    s.system_prompt.is_some()
        || s.persona_extra
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty())
}

fn clean_fallbacks(list: &[String]) -> Vec<String> {
    list.iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

impl Responder {
    /// 从配置构建。
    ///
    /// LLM 配置无效时**不报错**，只是不启用 LLM 并打印原因 ——
    /// 让 bot 仍能以纯规则模式运行，而不是起不来。
    pub fn new(cfg: &BotConfig) -> Self {
        let mut llm_disabled_reason: Option<String> = None;
        let (llm_settings, base_client, use_llm) = match &cfg.llm {
            None => (None, None, false),
            Some(c) if !c.enabled => (Some(c), None, false),
            Some(c) => match crate::llm_bridge::build_client(c) {
                Ok(client) => (Some(c), Some(client), true),
                Err(e) => {
                    eprintln!("[LLM] 未启用: {e}");
                    eprintln!("[LLM] bot 将以纯规则模式运行，所有未命中规则的消息走兜底");
                    llm_disabled_reason = Some(e);
                    (Some(c), None, false)
                }
            },
        };

        let base = Profile::build(cfg, None, llm_settings, base_client.as_ref(), use_llm);
        let sessions = cfg
            .sessions
            .keys()
            .map(|target| {
                (
                    target.clone(),
                    Profile::build(
                        cfg,
                        Some(target.as_str()),
                        llm_settings,
                        base_client.as_ref(),
                        use_llm,
                    ),
                )
            })
            .collect();

        Self {
            base,
            sessions,
            llm_disabled_reason,
        }
    }

    fn profile(&self, target: &str) -> &Profile {
        self.sessions.get(target).unwrap_or(&self.base)
    }

    /// 全局人设原文（没配会话覆盖时也用于兼容旧调用）。
    pub fn persona(&self) -> &str {
        &self.base.persona
    }

    /// 指定发送目标最终生效的人设原文（会话覆盖优先）。
    pub fn persona_for(&self, target: &str) -> &str {
        &self.profile(target).persona
    }

    /// 全局上下文预算配置（静态快照）。
    pub fn context_config(&self) -> &ContextConfig {
        &self.base.context_cfg
    }

    /// 指定发送目标生效的上下文预算配置。
    pub fn context_config_for(&self, target: &str) -> &ContextConfig {
        &self.profile(target).context_cfg
    }

    /// 全局上下文配置（带当前本地时间戳）。
    pub fn context_config_now(&self) -> ContextConfig {
        self.base.context_config_now()
    }

    /// 指定发送目标生效的上下文配置（带当前本地时间戳）。
    pub fn context_config_now_for(&self, target: &str) -> ContextConfig {
        self.profile(target).context_config_now()
    }

    /// 指定发送目标生效的规则集（会话合并覆盖后）。
    pub fn rules_for(&self, target: &str) -> &RuleSet {
        &self.profile(target).rules
    }

    /// LLM 是否启用。
    pub fn llm_enabled(&self) -> bool {
        self.base.use_llm
    }

    /// 拿全局客户端去做「心情判断」这类额外调用。
    ///
    /// # 为什么暴露底层 Client
    ///
    /// 主回复走 `decide_with_context`（有配额检查、有降级）。
    /// 心情判断是**附属**调用：失败可以静默跳过，也不该占用回复配额 ——
    /// 否则聊 5 句就把配额用完了。
    pub fn judge_client(&self) -> Option<&Client> {
        self.base.llm.as_ref()
    }

    /// 指定目标对应的客户端（会话自定义人设时是独立客户端）。
    pub fn judge_client_for(&self, target: &str) -> Option<&Client> {
        self.profile(target).llm.as_ref()
    }

    /// LLM 为什么没启用（None = 没配 LLM，或 LLM 正常工作）。
    ///
    /// 界面用它显示「配置说开着但实际没生效」的原因。
    pub fn llm_disabled_reason(&self) -> Option<&str> {
        self.llm_disabled_reason.as_deref()
    }

    /// LLM 配额配置。
    pub fn quota_config(&self) -> &QuotaConfig {
        &self.base.quota
    }

    /// 指定目标生效的 LLM 配额配置。
    pub fn quota_config_for(&self, target: &str) -> &QuotaConfig {
        &self.profile(target).quota
    }

    /// 决定怎么回复（**简单入口**，不做上下文压缩）。
    ///
    /// `history` 是这个会话之前的对话（按时间正序，不含本轮），
    /// 已经按 role 分好、且不带发言人名字。
    ///
    /// # 正式路径请用 decide_with_context
    ///
    /// 这个入口只服务两种场景：
    /// - `--test-llm` 联调（不碰微信，没有发言人信息）
    /// - 已有调用方的向后兼容
    ///
    /// 它保留 [Client::reply] 的老行为：只按条数截取。
    pub fn decide(&self, user_text: &str, history: &[ChatMessage]) -> Option<Decision> {
        self.base.decide(user_text, history)
    }

    /// 按发送目标决定回复（简单入口，不压缩上下文）。
    pub fn decide_for(
        &self,
        target: &str,
        user_text: &str,
        history: &[ChatMessage],
    ) -> Option<Decision> {
        self.profile(target).decide(user_text, history)
    }

    /// 全局基线路径的上下文决策。
    pub fn decide_with_context(&self, current: &Turn, ctx: &Prepared) -> Option<Decision> {
        self.base.decide_with_context(current, ctx)
    }

    /// 指定发送目标的上下文决策（使用该会话的规则/兜底/配额/客户端）。
    pub fn decide_with_context_for(
        &self,
        target: &str,
        current: &Turn,
        ctx: &Prepared,
    ) -> Option<Decision> {
        self.profile(target).decide_with_context(current, ctx)
    }
}

/// 判断这份配置能否成功启用 LLM（不真正建客户端，只验证）。
///
/// # 为什么需要
///
/// 横幅要在启动时告诉用户"LLM 到底接上没有"。
/// 直接调 `Responder::new` 会重复打印错误信息，所以单独做一个静默判断。
pub fn llm_enabled_of(cfg: &crate::BotConfig) -> bool {
    match &cfg.llm {
        None => false,
        Some(l) if !l.enabled => false,
        Some(l) => crate::llm_bridge::build_client(l).is_ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn cfg_with_rules() -> BotConfig {
        BotConfig {
            targets: vec!["x".into()],
            allow: vec!["x".into()],
            keywords: {
                let mut m = BTreeMap::new();
                m.insert("ping".to_string(), "pong".to_string());
                m
            },
            contains: {
                let mut m = BTreeMap::new();
                m.insert("帮我".to_string(), "好的".to_string());
                m
            },
            fallback: Some("兜底".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn exact_rule_wins_over_everything() {
        let r = Responder::new(&cfg_with_rules());
        let d = r.decide("ping", &[]).unwrap();
        assert_eq!(d.text, "pong");
        assert_eq!(d.source, ReplySource::Exact);
        assert!(d.llm_ms.is_none(), "规则命中不该有 LLM 耗时");
    }

    #[test]
    fn contains_rule_used_when_no_exact() {
        let r = Responder::new(&cfg_with_rules());
        let d = r.decide("你能帮我吗", &[]).unwrap();
        assert_eq!(d.text, "好的");
        assert_eq!(d.source, ReplySource::Contains);
    }

    #[test]
    fn fallback_when_no_llm() {
        let r = Responder::new(&cfg_with_rules());
        let d = r.decide("随便说点什么", &[]).unwrap();
        assert_eq!(d.text, "兜底");
        assert_eq!(d.source, ReplySource::Fallback);
    }

    #[test]
    fn no_fallback_means_silent() {
        let mut c = cfg_with_rules();
        c.fallback = None;
        let r = Responder::new(&c);
        assert!(r.decide("随便说说", &[]).is_none());
    }

    #[test]
    fn llm_disabled_by_default() {
        let r = Responder::new(&cfg_with_rules());
        assert!(!r.llm_enabled());
    }

    /// 造一份 LLM 配置（默认 system_prompt 为空 = 用内置人设）。
    fn llm_settings() -> crate::llm_bridge::LlmSettings {
        crate::llm_bridge::LlmSettings {
            enabled: true,
            base_url: "http://127.0.0.1:3000/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            system_prompt: String::new(),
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
        }
    }

    /// 用内置人设时，清洗旧名字是开着的。
    #[test]
    fn builtin_persona_enables_identity_scrubbing() {
        let mut c = cfg_with_rules();
        c.llm = Some(llm_settings());
        let r = Responder::new(&c);
        assert_eq!(
            r.context_config().identity_name,
            crate::persona::NAME,
            "内置人设下要能认出当前名字"
        );
    }

    /// 用户自己写人设时，清洗必须关掉。
    ///
    /// # 为什么
    ///
    /// 用户写的人设里可能完全没有「大肥鱼」这个名字。如果照样把
    /// 历史里的「我是小鲸鱼」改成「我是大肥鱼」，模型会读到一个
    /// 人设里不存在的名字，比不改还糟。
    #[test]
    fn custom_persona_disables_identity_scrubbing() {
        let mut c = cfg_with_rules();
        let mut s = llm_settings();
        s.system_prompt = "你是我的私人助理小Q".into();
        c.llm = Some(s);
        let r = Responder::new(&c);
        assert!(
            r.context_config().identity_name.is_empty(),
            "自定义人设下不知道名字，不能乱改历史"
        );
    }

    /// 没有 LLM 时，包含规则对任意长度都生效（保持原行为）。
    #[test]
    fn contains_matches_long_text_without_llm() {
        let r = Responder::new(&cfg_with_rules());
        let long = "帮我看看这个报错怎么办：error: cannot find value in scope";
        let d = r.decide(long, &[]).unwrap();
        assert_eq!(d.source, ReplySource::Contains, "无 LLM 时应保持原行为");
    }

    /// 新入口：发言人名字必须进到消息内容里。
    #[test]
    fn decide_with_context_prefixes_speaker() {
        let mut c = cfg_with_rules();
        c.llm = None;
        c.fallback = Some("兜底".into());
        let r = Responder::new(&c);

        let ctx = crate::context::prepare(
            "人设",
            true,
            &[
                crate::context::Turn::new("张伟", false, "今天开会吗"),
                crate::context::Turn::new("李娜", false, "开"),
            ],
            &crate::context::Turn::new("王五", false, "我也去"),
            &crate::context::ContextConfig::default(),
        );
        let joined: String = ctx.messages.iter().map(|m| m.content.clone()).collect();
        assert!(joined.contains("张伟：今天开会吗"), "{joined}");
        assert!(joined.contains("王五：我也去"), "{joined}");

        let d = r
            .decide_with_context(&crate::context::Turn::new("王五", false, "我也去"), &ctx)
            .expect("有兜底就该有回复");
        assert_eq!(d.source, ReplySource::Fallback);
    }

    /// 规则匹配必须用**原文** —— 进上下文的可能被截断了。
    #[test]
    fn rules_match_raw_text_not_truncated() {
        let mut c = cfg_with_rules();
        c.llm = None;
        let r = Responder::new(&c);

        // 这条消息很短，不会被截断；关键是 current_text 要保原文
        let long = format!("{}帮我", "前缀".repeat(3000));
        let ctx = crate::context::prepare(
            "人设",
            false,
            &[],
            &crate::context::Turn::new("对方", false, &long),
            &crate::context::ContextConfig::default(),
        );
        // 上下文里被截断了
        let in_ctx: String = ctx.messages.iter().map(|m| m.content.clone()).collect();
        assert!(
            in_ctx.chars().count() < long.chars().count(),
            "上下文应被截断"
        );
        // 但 current_text 是原文，规则仍然能匹配上
        assert_eq!(ctx.current_text, long.trim());
        let d = r
            .decide_with_context(&crate::context::Turn::new("对方", false, &long), &ctx)
            .expect("没 LLM 时包含规则对任意长度生效");
        assert_eq!(
            d.source,
            ReplySource::Contains,
            "规则要用原文匹配，不能用被截断的上下文"
        );
    }

    #[test]
    fn fallbacks_rotate_across_calls() {
        let mut c = cfg_with_rules();
        c.fallback = None;
        c.fallbacks = vec!["第一条兜底".into(), "第二条兜底".into()];
        let r = Responder::new(&c);
        assert_eq!(r.decide("随机A", &[]).unwrap().text, "第一条兜底");
        assert_eq!(r.decide("随机B", &[]).unwrap().text, "第二条兜底");
        assert_eq!(r.decide("随机C", &[]).unwrap().text, "第一条兜底");
    }

    #[test]
    fn persona_extra_and_custom_guard_compose_cleanly() {
        let mut c = cfg_with_rules();
        let mut s = llm_settings();
        s.persona_extra = "周末尽量懒散一点".into();
        c.llm = Some(s.clone());
        let r_live = Responder::new(&c);
        assert!(r_live.persona().contains(crate::persona::NAME));
        assert!(r_live.persona().contains("周末尽量懒散一点"));

        s.system_prompt = "你是冷静沉稳的资深架构师小陈".into();
        c.llm = Some(s);
        let r_custom = Responder::new(&c);
        assert!(r_custom.persona().contains("小陈"));
        assert!(r_custom.persona().contains("微信消息输出硬约束"));
        assert!(r_custom.persona().contains("周末尽量懒散一点"));
    }

    /// 会话规则/兜底/轮换各管各的：会话覆盖不改全局，轮换下标也不互相打乱。
    #[test]
    fn session_rules_fallbacks_and_rotation_are_isolated() {
        let mut c = cfg_with_rules();
        c.fallback = Some("全局兜底".into());
        c.fallbacks = vec!["全局甲".into(), "全局乙".into()];
        c.sessions.insert(
            "wxid_a".into(),
            crate::config::SessionConfig {
                keywords: [("ping".to_string(), "pong-a".to_string())]
                    .into_iter()
                    .collect(),
                fallback: Some("会话兜底".into()),
                fallbacks: Some(vec!["会话甲".into(), "会话乙".into()]),
                ..Default::default()
            },
        );
        c.sessions.insert(
            "wxid_c".into(),
            crate::config::SessionConfig {
                fallback: Some("仅会话兜底".into()),
                ..Default::default()
            },
        );
        let r = Responder::new(&c);

        let d = r.decide_for("wxid_a", "ping", &[]).unwrap();
        assert_eq!(d.text, "pong-a", "会话关键词同键覆盖全局");
        assert_eq!(d.source, ReplySource::Exact);

        assert_eq!(r.decide_for("wxid_a", "随便", &[]).unwrap().text, "会话甲");
        assert_eq!(r.decide_for("wxid_a", "随便", &[]).unwrap().text, "会话乙");
        assert_eq!(r.decide_for("wxid_a", "随便", &[]).unwrap().text, "会话甲");

        assert_eq!(r.decide_for("wxid_b", "随便", &[]).unwrap().text, "全局甲");
        assert_eq!(r.decide_for("wxid_b", "随便", &[]).unwrap().text, "全局乙");
        assert_eq!(r.decide_for("wxid_b", "ping", &[]).unwrap().text, "pong");
        assert_eq!(
            r.decide_for("wxid_b", "你能帮我吗", &[]).unwrap().text,
            "好的"
        );

        assert_eq!(
            r.decide_for("wxid_c", "随便", &[]).unwrap().text,
            "仅会话兜底"
        );

        assert_eq!(
            r.decide_for("wxid_a", "你能帮我吗", &[]).unwrap().text,
            "好的",
            "会话没写 contains 时仍继承全局包含规则"
        );
    }

    /// 会话人设：system_prompt 整段覆盖，persona_extra 追加在全局之后；
    /// 只配了 persona_extra 时保留全局 system_prompt；空串可切回内置活人设。
    #[test]
    fn session_persona_overrides_and_appends_extra() {
        let mut c = cfg_with_rules();
        let mut s = llm_settings();
        s.system_prompt = "你是全局的助理".into();
        s.persona_extra = "全局补充：简洁".into();
        c.llm = Some(s);
        c.sessions.insert(
            "wxid_vip".into(),
            crate::config::SessionConfig {
                system_prompt: Some("你是VIP专属顾问老周".into()),
                persona_extra: Some("对VIP要更耐心".into()),
                ..Default::default()
            },
        );
        c.sessions.insert(
            "wxid_extra".into(),
            crate::config::SessionConfig {
                persona_extra: Some("只追加这句".into()),
                ..Default::default()
            },
        );
        c.sessions.insert(
            "wxid_default".into(),
            crate::config::SessionConfig {
                system_prompt: Some(String::new()),
                ..Default::default()
            },
        );
        let r = Responder::new(&c);

        let vip = r.persona_for("wxid_vip");
        assert!(vip.contains("VIP专属顾问老周"), "{vip}");
        assert!(
            vip.contains("全局补充：简洁"),
            "全局 persona_extra 应保留: {vip}"
        );
        assert!(
            vip.contains("对VIP要更耐心"),
            "会话 persona_extra 应追加: {vip}"
        );
        assert!(
            vip.contains("微信消息输出硬约束"),
            "自定义人设要带微信输出护栏: {vip}"
        );
        assert!(
            !vip.contains("你是全局的助理"),
            "会话 system_prompt 应当整段覆盖全局: {vip}"
        );

        let extra = r.persona_for("wxid_extra");
        assert!(
            extra.contains("你是全局的助理"),
            "没写 system_prompt 要继承全局: {extra}"
        );
        assert!(extra.contains("全局补充：简洁"), "{extra}");
        assert!(extra.contains("只追加这句"), "{extra}");

        let default = r.persona_for("wxid_default");
        assert!(
            default.contains(crate::persona::NAME),
            "空 system_prompt 应切回内置活人设: {default}"
        );
        assert!(!default.contains("你是全局的助理"), "{default}");

        assert!(
            r.persona().contains("你是全局的助理"),
            "全局基线不能被会话覆盖污染"
        );
        assert!(r.persona_for("wxid_unknown").contains("你是全局的助理"));

        // 上下文身份清洗要跟着生效的人设走
        assert_eq!(
            r.context_config_for("wxid_default").identity_name,
            crate::persona::NAME,
            "切回内置人设后应能识别旧名字"
        );
        assert!(
            r.context_config_for("wxid_vip").identity_name.is_empty(),
            "自定义人设下不能乱改历史里的名字"
        );
        assert!(r.context_config_for("wxid_extra").identity_name.is_empty());
        assert!(r
            .context_config_for("wxid_unknown")
            .identity_name
            .is_empty());
    }
}
