//! `--test-llm` 离线 LLM 链路测试（与 engine `BotTest` 同一管线）。
//!
//! 为什么不走旧的 `Responder::decide_with_context`：
//! 正式自动回复与 engine 沙盒都走 `SessionManager` / `build_preview` + `LlmRunner`（经 `ModelExecutor`），
//! 命名人设（`persona` + `[personas.<name>]`）、`[sessions]` 覆盖、心情状态块、规则优先级、
//! 配额预占 / 计费模式 / 熔断与主备故障转移只有在这条管线上才与真发一致。

use std::time::Duration;

use wxlink_ai::model::{CancelFlag, CompletionRequest};
use wxlink_assistant::context_builder::{ContextPlanStats, StateBlockInput};
use wxlink_assistant::reply_style::prepare_llm_segments;
use wxlink_assistant::session::build_preview;
use wxlink_message::MessageRow;

use crate::supervisor::ModelExecutor;
use crate::BotConfig;

#[derive(Debug, Clone, Default)]
pub struct LlmTestOptions {
    /// 会话目标（wxid / 群号 / 备注）。留空时是「只传 text 试人设」沙盒，按设计跳过 allow 白名单门禁。
    pub target: String,
    pub text: String,
    pub sender: Option<String>,
    pub is_group: Option<bool>,
    pub context_only: bool,
}

#[derive(Debug, Clone)]
pub struct LlmTestReport {
    pub target: String,
    pub is_group: bool,
    pub context_tokens: usize,
    pub context_budget: usize,
    pub context_percent: u32,
    pub history_total: usize,
    pub history_full: usize,
    pub history_compressed: usize,
    pub history_folded: usize,
    pub history_truncated: usize,
    pub compressed: bool,
    pub gate_would_trigger: bool,
    pub gate_blocked_by: Option<String>,
    pub gate_reason: Option<String>,
    pub system_prompt: String,
    pub messages_count: usize,
    pub reply: Option<String>,
    pub source: String,
    pub llm_ms: Option<u64>,
    pub model_error: Option<String>,
    pub notes: Vec<String>,
}

impl LlmTestReport {
    pub fn succeeded(&self) -> bool {
        self.reply.as_deref().is_some_and(|s| !s.trim().is_empty()) && self.model_error.is_none()
    }

    fn from_stats(
        target: &str,
        is_group: bool,
        stats: &ContextPlanStats,
        system_prompt: String,
        messages_count: usize,
        gate: &wxlink_assistant::session::PreviewGate,
    ) -> Self {
        Self {
            target: target.to_string(),
            is_group,
            context_tokens: stats.tokens,
            context_budget: stats.budget,
            context_percent: stats.percent(),
            history_total: stats.history_total,
            history_full: stats.history_full,
            history_compressed: stats.history_compressed,
            history_folded: stats.history_folded,
            history_truncated: stats.history_truncated,
            compressed: stats.compressed(),
            gate_would_trigger: gate.would_trigger,
            gate_blocked_by: gate.blocked_by.clone(),
            gate_reason: gate.reason.clone(),
            system_prompt,
            messages_count,
            reply: None,
            source: "none".to_string(),
            llm_ms: None,
            model_error: None,
            notes: Vec::new(),
        }
    }
}

/// 与 engine `static_fallback_for` 相同的非轮换兜底选择顺序（预览绝不推进 `fallback_idx` 轮换下标）。
fn static_fallback_for(cfg: &BotConfig, source_conversation: &str) -> Option<String> {
    fn clean_list(list: &[String]) -> Vec<String> {
        list.iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }
    let session_cfg = cfg.session(source_conversation);
    let single = session_cfg
        .and_then(|s| s.fallback.clone())
        .or_else(|| cfg.fallback.clone());
    let list: Vec<String> = match session_cfg {
        Some(s) => match &s.fallbacks {
            Some(l) => clean_list(l),
            None if s.fallback.is_some() => Vec::new(),
            None => clean_list(&cfg.fallbacks),
        },
        None => clean_list(&cfg.fallbacks),
    };
    list.into_iter()
        .next()
        .or_else(|| single.filter(|s| !s.trim().is_empty()))
}

/// 执行一次 `--test-llm` 预览/调用。
///
/// - 纯函数式上下文与门禁（`build_preview`）不修改任何会话或心情状态；
/// - `history_rows` 与 `state` 由调用方只读准备，本函数绝不访问微信、不写心情账本、不发微信；
/// - `executor` 生产传 `SwappableModelExecutor`（内部走共享计费/配额/熔断/重试的 `LlmRunner`）。
pub fn run_llm_test(
    config: &BotConfig,
    opts: &LlmTestOptions,
    history_rows: &[MessageRow],
    state: Option<StateBlockInput>,
    now_unix: i64,
    executor: &dyn ModelExecutor,
) -> LlmTestReport {
    let text_trim = opts.text.trim();
    let target_trim = opts.target.trim();
    let lookup_target = if target_trim.is_empty() {
        "preview"
    } else {
        target_trim
    };
    let is_group = opts
        .is_group
        .unwrap_or_else(|| target_trim.ends_with("@chatroom"));

    let bundle = build_preview(
        config,
        target_trim,
        opts.sender
            .as_deref()
            .map(str::trim)
            .filter(|s| wxlink_message::is_wechat_username(s)),
        opts.sender
            .as_deref()
            .map(str::trim)
            .filter(|s| !wxlink_message::is_opaque_id_label(s)),
        text_trim,
        is_group,
        history_rows,
        state,
        now_unix,
    );
    let mut report = LlmTestReport::from_stats(
        lookup_target,
        is_group,
        &bundle.plan.stats,
        bundle.plan.system_prompt.clone(),
        bundle.plan.messages.len(),
        &bundle.gate,
    );

    if text_trim.is_empty() {
        report.model_error = Some("测试消息 text 不能为空".to_string());
        return report;
    }

    if opts.context_only {
        report.source = "context_only".to_string();
        report.notes.push(
            "context_only 模式：只组装上下文与门禁判定，未调用模型、未消耗配额、未修改心情"
                .to_string(),
        );
        if let Some((rule_text, code)) = &bundle.rule_hit {
            report.notes.push(format!(
                "当前输入若走真实回复会命中本地规则（来源 {code}，回复预览：{rule_text}）"
            ));
        }
        return report;
    }

    // 与真实状态机和 engine BotTest 一致：本地规则优先于 LLM，命中规则不调模型、不耗配额。
    if let Some((rule_reply, code)) = bundle.rule_hit {
        report.reply = Some(rule_reply);
        report.source = code.to_string();
        report
            .notes
            .push("命中本地规则直接回复，未调用模型（与线上一致）".to_string());
        return report;
    }

    let static_fallback = static_fallback_for(config, lookup_target);
    let llm_enabled = config.llm.as_ref().is_some_and(|l| l.enabled);
    if !llm_enabled {
        if let Some(fb) = static_fallback {
            report.reply = Some(fb);
            report.source = "fallback".to_string();
            report.notes.push(
                "LLM 未启用（enabled=false 或未配置 [llm]），按真实链路回退静态兜底".to_string(),
            );
        } else {
            report.model_error = Some("LLM 未启用且未命中规则或静态兜底".to_string());
        }
        return report;
    }

    let l = config.llm.as_ref().expect("llm_enabled 已确认 Some");
    let request = CompletionRequest {
        model: l.model.clone(),
        messages: bundle.plan.messages,
        max_tokens: l.max_tokens,
        temperature: Some(l.temperature),
        stream: true,
        json_mode: false,
        include_usage: true,
        strip_images_on_reject: config.multimodal.vision_fallback_text_only,
        tools: Vec::new(),
        tool_choice: None,
        strip_tools_on_reject: false,
        top_p: l.top_p,
        presence_penalty: l.presence_penalty,
        timeout_total: Duration::from_secs(l.timeout_secs.clamp(1, 45)),
    };

    match executor.execute_chat(request, CancelFlag::new()) {
        Ok(resp) => {
            report.llm_ms = Some(resp.elapsed_ms);
            let (cleaned, _segments) =
                prepare_llm_segments(&resp.text, l.max_reply_chars, &config.segmented_reply);
            if !cleaned.trim().is_empty() {
                report.reply = Some(cleaned);
                report.source = "llm".to_string();
            } else {
                report.model_error = Some("模型返回为空或清洗后为空".to_string());
                if let Some(fb) = static_fallback {
                    report.reply = Some(fb);
                    report.source = "fallback".to_string();
                    report
                        .notes
                        .push("模型输出为空，已回退静态兜底".to_string());
                }
            }
        }
        Err(f) => {
            report.model_error = Some(format!("{}: {}", f.kind, f.message));
            if let Some(fb) = static_fallback {
                report
                    .notes
                    .push(format!("模型调用失败，已回退静态兜底（{fb}）"));
                report.reply = Some(fb);
                report.source = "fallback".to_string();
            }
        }
    }
    report
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestLlmArgs {
    pub text: String,
    pub target: String,
    pub sender: Option<String>,
    pub is_group: Option<bool>,
    pub context_only: bool,
}

impl Default for TestLlmArgs {
    fn default() -> Self {
        Self {
            text: "你好呀".to_string(),
            target: String::new(),
            sender: None,
            is_group: None,
            context_only: false,
        }
    }
}

/// 解析 `--test-llm` 参数。兼容旧位置文本 `wxlink-bot --test-llm "你好"`，也支持显式选项，
/// 避免 `--test-llm --target wxid_x` 把 `"--target"` 误当成测试文本。
pub fn parse_test_llm_args(args: &[String]) -> Result<TestLlmArgs, String> {
    let mut out = TestLlmArgs::default();
    let mut text_set = false;
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--config" | "--data-dir" | "--target" | "--sender" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| format!("参数 {a} 缺少取值"))?;
                if v.starts_with("--") {
                    return Err(format!("参数 {a} 缺少取值（后面是选项 {v}）"));
                }
                match a {
                    "--target" => out.target = v.clone(),
                    "--sender" => out.sender = Some(v.clone()),
                    _ => {}
                }
                i += 2;
            }
            "--test-llm" => {
                if let Some(next) = args.get(i + 1) {
                    if !next.starts_with("--") {
                        out.text = next.clone();
                        text_set = true;
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
            "--context-only" => {
                out.context_only = true;
                i += 1;
            }
            "--group" => {
                out.is_group = Some(true);
                i += 1;
            }
            "--no-group" => {
                out.is_group = Some(false);
                i += 1;
            }
            "--live" | "--use-runtime" => {
                i += 1;
            }
            other if other.starts_with("--") => {
                return Err(format!("未知选项 {other}（--help 查看用法）"));
            }
            other => {
                if !text_set {
                    out.text = other.to_string();
                    text_set = true;
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use wxlink_ai::model::{CompletionResponse, TokenUsage};
    use wxlink_assistant::config::PersonaPreset;
    use wxlink_assistant::LlmSettings;

    fn base_llm() -> LlmSettings {
        LlmSettings {
            enabled: true,
            base_url: "http://127.0.0.1:9/v1".to_string(),
            api_key: "fake-key".to_string(),
            model: "probe-model".to_string(),
            system_prompt: String::new(),
            max_tokens: 256,
            temperature: 0.3,
            timeout_secs: 10,
            context_tokens: 4000,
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

    #[test]
    fn named_persona_reaches_system_prompt_and_llm_runner_request() {
        let mut cfg = BotConfig {
            llm: Some(base_llm()),
            persona: Some("测试猫娘".to_string()),
            ..Default::default()
        };
        cfg.personas.insert(
            "测试猫娘".to_string(),
            PersonaPreset {
                system_prompt: "你是名叫团团的开源测试角色，句尾带喵。".to_string(),
                persona_extra: "喜欢红茶".to_string(),
            },
        );
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let cap = Arc::clone(&captured);
        let exec = move |req: CompletionRequest, _cancel: CancelFlag| {
            let mut guard = cap.lock().unwrap();
            for m in &req.messages {
                guard.push(m.content.clone());
            }
            assert_eq!(req.model, "probe-model");
            Ok(CompletionResponse {
                text: "<think>用户在打招呼</think>你好呀喵".to_string(),
                finish_reason: Some("stop".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage::default()),
                elapsed_ms: 37,
                chunks: 3,
            })
        };
        let rep = run_llm_test(
            &cfg,
            &LlmTestOptions {
                text: "你好".to_string(),
                ..Default::default()
            },
            &[],
            None,
            1_700_000_000,
            &exec,
        );
        assert!(rep.succeeded(), "应成功: {rep:?}");
        assert_eq!(rep.reply.as_deref(), Some("你好呀喵"));
        assert_eq!(rep.source, "llm");
        assert_eq!(rep.llm_ms, Some(37));
        assert!(rep.system_prompt.contains("你是名叫团团的开源测试角色"));
        let msgs = captured.lock().unwrap();
        assert!(!msgs.is_empty());
        assert!(msgs[0].contains("你是名叫团团的开源测试角色"));
        assert!(msgs.iter().any(|m| m.contains("你好")));
    }

    #[test]
    fn rule_hit_and_context_only_never_call_model() {
        let mut cfg = BotConfig {
            llm: Some(base_llm()),
            ..Default::default()
        };
        cfg.keywords.insert("ping".to_string(), "pong".to_string());
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let exec = move |_req: CompletionRequest, _cancel: CancelFlag| {
            c.fetch_add(1, Ordering::SeqCst);
            Err(wxlink_assistant::session::SessionFailure::new(
                "network",
                "不应被调用",
            ))
        };
        let rule_rep = run_llm_test(
            &cfg,
            &LlmTestOptions {
                text: "ping".to_string(),
                ..Default::default()
            },
            &[],
            None,
            1_700_000_000,
            &exec,
        );
        assert_eq!(rule_rep.source, "exact");
        assert_eq!(rule_rep.reply.as_deref(), Some("pong"));
        assert!(rule_rep.succeeded());

        let ctx_rep = run_llm_test(
            &cfg,
            &LlmTestOptions {
                text: "普通聊天不触发规则".to_string(),
                context_only: true,
                ..Default::default()
            },
            &[],
            None,
            1_700_000_000,
            &exec,
        );
        assert_eq!(ctx_rep.source, "context_only");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn model_failure_uses_static_fallback_and_records_error() {
        let mut cfg = BotConfig {
            llm: Some(base_llm()),
            fallback: Some("稍等我一下".to_string()),
            ..Default::default()
        };
        cfg.fallbacks = vec!["稍等我一下".to_string()];
        let exec = |_req: CompletionRequest, _cancel: CancelFlag| {
            Err(wxlink_assistant::session::SessionFailure::new(
                "timeout",
                "模拟上游超时",
            ))
        };
        let rep = run_llm_test(
            &cfg,
            &LlmTestOptions {
                text: "在吗".to_string(),
                ..Default::default()
            },
            &[],
            None,
            1_700_000_000,
            &exec,
        );
        assert!(!rep.succeeded(), "模型失败即使回退兜底也不算模型链路成功");
        assert_eq!(rep.reply.as_deref(), Some("稍等我一下"));
        assert_eq!(rep.source, "fallback");
        assert!(rep.model_error.as_deref().unwrap().contains("模拟上游超时"));
    }

    #[test]
    fn parse_test_llm_args_never_eats_flag_as_text_and_supports_options() {
        let a = |v: &str| v.to_string();
        let default_args = vec![a("wxlink-bot"), a("--test-llm"), a("--config"), a("c.toml")];
        let p = parse_test_llm_args(&default_args).unwrap();
        assert_eq!(p.text, "你好呀");
        assert!(p.target.is_empty());

        let legacy = vec![a("wxlink-bot"), a("--test-llm"), a("晚上好")];
        assert_eq!(parse_test_llm_args(&legacy).unwrap().text, "晚上好");

        let full = vec![
            a("wxlink-bot"),
            a("--test-llm"),
            a("--target"),
            a("wxid_x"),
            a("--sender"),
            a("张三"),
            a("--context-only"),
        ];
        let f = parse_test_llm_args(&full).unwrap();
        assert_eq!(f.text, "你好呀");
        assert_eq!(f.target, "wxid_x");
        assert_eq!(f.sender.as_deref(), Some("张三"));
        assert!(f.context_only);

        assert!(parse_test_llm_args(&[a("wxlink-bot"), a("--test-llm"), a("--target")]).is_err());
        assert!(parse_test_llm_args(&[a("wxlink-bot"), a("--test-llm"), a("--bogus")]).is_err());
    }
}
